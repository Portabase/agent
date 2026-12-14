use super::{execute, switch_lsn};
use crate::core::context::Context;
use crate::domain::postgres::cluster::pitr::checks::preflight;
use crate::domain::postgres::cluster::pitr::position::{format_lsn, lineage};
use crate::domain::postgres::cluster::pitr::spool::{complete_segments, total_bytes};
use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot, SlotState};
use crate::domain::postgres::connection::{self, select_pg_path};
use crate::services::api::ApiClient;
use crate::services::api::models::agent::log_stream::{
    LogCursor, LogStreamReport, LogStreamState,
};
use crate::services::api::models::agent::status::{DatabaseStatus, DatabaseStorage};
use crate::services::config::{DatabaseConfig, DatabasesConfig};
use crate::services::log_stream::stream::run;
use crate::services::log_stream::{LogStreamService, ShipLimits};
use crate::settings::CONFIG;
use crate::tests::domain::cluster::start_physical_cluster_at;
use crate::tests::init_tracing_for_test;
use crate::utils::edge_key::EdgeKey;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use testcontainers_modules::postgres::Postgres;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const MIB: u64 = 1024 * 1024;
const SEGMENT_SIZE: u64 = 16 * MIB;
const SHIP_SECONDS: u64 = 10;

#[derive(Default)]
struct Ledger {
    cursor: Option<(u64, String, Value, Value)>,
    declares: Vec<Value>,
    accepted: Vec<Value>,
    conflicts: usize,
    hold_finish: bool,
    reject_all: bool,
    declare_delay: Duration,
}

fn position_of(body: &Value, field: &str) -> u64 {
    body[field].as_str().unwrap().parse().unwrap()
}

fn cursor_json(cursor: &Option<(u64, String, Value, Value)>) -> Value {
    cursor.as_ref().map_or(Value::Null, |(position, lineage, covered_until, tail_hash)| {
        json!({"position": position.to_string(), "lineage": lineage, "coveredUntil": covered_until, "tailHash": tail_hash})
    })
}

impl Ledger {
    fn declare(&mut self, body: Value) -> ResponseTemplate {
        let start = position_of(&body, "startPosition");
        let acceptable = match &self.cursor {
            None => true,
            Some((cursor, lineage, _, _)) => {
                body["lineage"] != lineage.as_str()
                    || start == *cursor
                    || (start > *cursor && body["gap"] == true)
            }
        };
        if !acceptable || self.reject_all {
            self.conflicts += 1;
            return ResponseTemplate::new(409)
                .set_delay(self.declare_delay)
                .set_body_json(json!({"cursor": cursor_json(&self.cursor)}));
        }
        self.declares.push(body);
        let archive_id = self.declares.len().to_string();
        ResponseTemplate::new(200)
            .set_delay(self.declare_delay)
            .set_body_json(json!({
                "archiveId": archive_id,
                "copies": [{"storageChannelId": "storage-1", "copyId": format!("copy-{archive_id}")}]
            }))
    }

    fn finish(&mut self, archive_id: &str, body: Value) -> ResponseTemplate {
        if self.hold_finish {
            return ResponseTemplate::new(503).set_delay(Duration::from_secs(300));
        }
        let declare = self.declares[archive_id.parse::<usize>().unwrap() - 1].clone();
        let accepted = body["status"] == "success";
        if accepted {
            self.cursor = Some((
                position_of(&declare, "endPosition"),
                declare["lineage"].as_str().unwrap().to_string(),
                declare["coveredUntil"].clone(),
                declare["tailHash"].clone(),
            ));
            self.accepted.push(declare);
        }
        ResponseTemplate::new(200)
            .set_body_json(json!({"accepted": accepted, "cursor": cursor_json(&self.cursor)}))
    }
}

struct LedgerResponder(Arc<Mutex<Ledger>>);

impl Respond for LedgerResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let mut ledger = self.0.lock().unwrap();
        let parts: Vec<&str> = request.url.path().split('/').collect();
        match parts.as_slice() {
            [_, "agent", _, "log-archive"] => ledger.declare(body),
            [_, "agent", _, "log-archive", archive_id] => ledger.finish(archive_id, body),
            _ => ResponseTemplate::new(200).set_body_json(json!({})),
        }
    }
}

struct Source {
    container: ContainerAsync<Postgres>,
    cfg: DatabaseConfig,
    ledger: Arc<Mutex<Ledger>>,
    ctx: Arc<Context>,
    _server: MockServer,
}

impl Source {
    fn declares(&self) -> Vec<Value> {
        self.ledger.lock().unwrap().declares.clone()
    }

    fn accepted(&self) -> Vec<Value> {
        self.ledger.lock().unwrap().accepted.clone()
    }

    fn cursor(&self) -> Option<LogCursor> {
        self.ledger.lock().unwrap().cursor.as_ref().map(
            |(position, lineage, covered_until, tail_hash)| LogCursor {
                position: position.to_string(),
                lineage: lineage.clone(),
                covered_until: serde_json::from_value(covered_until.clone()).unwrap(),
                tail_hash: serde_json::from_value(tail_hash.clone()).unwrap(),
            },
        )
    }

    async fn slot(&self, name: &str) -> Option<SlotState> {
        let client = connection::connect(&self.cfg).await.unwrap();
        slots::state(&client, name).await.unwrap()
    }

    async fn durable_restart(&self) -> Option<u64> {
        self.slot(&durable_slot(&self.cfg.generated_id))
            .await
            .and_then(|slot| slot.restart_lsn)
    }

    async fn receiving(&self) -> bool {
        self.slot(&work_slot(&self.cfg.generated_id))
            .await
            .is_some_and(|slot| slot.active)
    }

    async fn current_lsn(&self) -> u64 {
        let client = connection::connect(&self.cfg).await.unwrap();
        let text: String = client
            .query_one("SELECT pg_current_wal_lsn()::text", &[])
            .await
            .unwrap()
            .get(0);
        crate::domain::postgres::cluster::pitr::position::parse_lsn(&text).unwrap()
    }

    fn archived_through(&self, lsn: u64) -> bool {
        self.ledger
            .lock()
            .unwrap()
            .cursor
            .as_ref()
            .is_some_and(|(position, _, _, _)| *position >= lsn)
    }

    async fn write(&self, rows: u32) {
        execute(
            &self.cfg,
            &format!(
                "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, {rows})"
            ),
        )
        .await;
    }
}

async fn source() -> Source {
    source_on(None).await
}

async fn source_on(host_port: Option<u16>) -> Source {
    init_tracing_for_test();
    let (container, mut cfg) = start_physical_cluster_at(
        "18",
        true,
        &[("max_slot_wal_keep_size", "10GB"), ("autovacuum", "off")],
        host_port,
    )
    .await;
    cfg.generated_id = uuid::Uuid::new_v4().to_string();
    cfg.options = HashMap::from([
        ("method".to_string(), json!("physical")),
        ("pitr".to_string(), json!(true)),
        ("log_ship_seconds".to_string(), json!(SHIP_SECONDS)),
    ]);
    execute(&cfg, "CREATE TABLE marks (id serial PRIMARY KEY, payload text)").await;

    let server = MockServer::start().await;
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    Mock::given(path_regex("^/agent/agent-1/log-archive"))
        .respond_with(LedgerResponder(ledger.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/tus/files"))
        .respond_with(ResponseTemplate::new(201).insert_header(
            "Location",
            format!("{}/tus/files/upload", server.uri()).as_str(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/tus/files/upload"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let ctx = Arc::new(Context {
        edge_key: EdgeKey {
            server_url: server.uri(),
            agent_id: "agent-1".to_string(),
            master_key_b64: String::new(),
        },
        api: ApiClient::new(server.uri()),
        backup_keys: Default::default(),
    });
    Source { container, cfg, ledger, ctx, _server: server }
}

fn storage() -> DatabaseStorage {
    serde_json::from_value(json!({"id": "storage-1", "provider": "local", "config": {}})).unwrap()
}

fn status(cfg: &DatabaseConfig, action: &str) -> DatabaseStatus {
    serde_json::from_value(json!({
        "dbms": "postgresql-cluster",
        "generatedId": cfg.generated_id,
        "storages": [{"id": "storage-1", "provider": "local", "config": {}}],
        "encrypt": false,
        "data": {
            "backup": {"action": false, "cron": null},
            "restore": {"action": false},
            "logStream": {"action": action, "cursor": null}
        }
    }))
    .unwrap()
}

fn spool_of(cfg: &DatabaseConfig) -> PathBuf {
    PathBuf::from(&CONFIG.data_path)
        .join("log-spool")
        .join(&cfg.generated_id)
}

struct Running {
    handle: JoinHandle<()>,
    cancel: CancellationToken,
    report: Arc<Mutex<LogStreamReport>>,
    states: Arc<Mutex<Vec<(LogStreamState, bool)>>>,
}

impl Running {
    fn report(&self) -> LogStreamReport {
        self.report.lock().unwrap().clone()
    }

    fn reached(&self, state: LogStreamState) -> bool {
        self.states.lock().unwrap().iter().any(|(seen, _)| *seen == state)
    }

    fn reported_an_error(&self) -> bool {
        self.states.lock().unwrap().iter().any(|(_, failing)| *failing)
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.handle.await.unwrap();
    }
}

fn start(
    source: &Source,
    cfg: &DatabaseConfig,
    cursor: Option<LogCursor>,
    limits: ShipLimits,
) -> Running {
    let report = Arc::new(Mutex::new(LogStreamReport {
        state: LogStreamState::Starting,
        position: None,
        lineage: None,
        error: None,
        gap: None,
        health: None,
    }));
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(run(
        source.ctx.clone(),
        cfg.clone(),
        cursor,
        vec![storage()],
        false,
        limits,
        report.clone(),
        cancel.clone(),
    ));
    let states = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn({
        let report = report.clone();
        let states = states.clone();
        let cancel = cancel.clone();
        async move {
            while !cancel.is_cancelled() {
                let state = {
                    let report = report.lock().unwrap();
                    (report.state, report.error.is_some())
                };
                {
                    let mut seen = states.lock().unwrap();
                    if seen.last() != Some(&state) {
                        seen.push(state);
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    });
    Running { handle, cancel, report, states }
}

async fn eventually(what: &str, seconds: u64, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn assert_contiguous(archives: &[Value]) {
    for pair in archives.windows(2) {
        assert_eq!(pair[1]["startPosition"], pair[0]["endPosition"], "{archives:#?}");
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn stream_ships_contiguous_archives() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    let writing_until = Instant::now() + Duration::from_secs(3 * SHIP_SECONDS);
    while Instant::now() < writing_until {
        source.write(100).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    eventually("two accepted archives", 60, async || source.accepted().len() >= 2).await;
    eventually("the durable slot at the last accepted end", 30, async || {
        let cursor = source.ledger.lock().unwrap().cursor.clone().map(|(position, _, _, _)| position);
        source.durable_restart().await == cursor
    })
    .await;
    running.stop().await;

    let declares = source.declares();
    assert!(declares.len() >= 2);
    assert_contiguous(&declares);
    assert!(declares.iter().all(|archive| !archive["lastCommitAt"].is_null()), "{declares:#?}");
    assert!(declares.iter().all(|archive| archive["gap"] == false));
    assert!(
        declares
            .iter()
            .all(|archive| archive["tailHash"].as_str().is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })),
        "{declares:#?}"
    );
    assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
}

#[tokio::test]
async fn idle_source_ships_nothing() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    tokio::time::sleep(Duration::from_secs(3 * SHIP_SECONDS + 2)).await;
    assert_eq!(source.declares().len(), 1, "{:#?}", source.declares());
    assert_eq!(running.report().state, LogStreamState::Streaming);
    running.stop().await;
}

#[tokio::test]
async fn idle_source_reports_up_to_date_health() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    eventually("an up-to-date health", 3 * SHIP_SECONDS + 30, async || {
        running
            .report()
            .health
            .is_some_and(|health| !health.pending_commits)
    })
    .await;
    let health = running.report().health.unwrap();
    running.stop().await;
    let slot = health.slot.expect("the durable slot is reported");
    assert_eq!(slot.wal_status.as_deref(), Some("reserved"));
    let (safe, limit) = (slot.safe_wal_size.unwrap(), slot.keep_limit.unwrap());
    assert_eq!(limit, 10 * 1024 * 1024 * 1024);
    assert!(
        0 < safe && safe <= limit + 16 * 1024 * 1024,
        "{safe} of {limit}"
    );
    let age = Utc::now() - health.checked_at;
    assert!(
        age < chrono::Duration::seconds(3 * SHIP_SECONDS as i64 + 5),
        "{age}"
    );
}

#[tokio::test]
async fn writing_source_reports_pending_commits() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    let writing_until = Instant::now() + Duration::from_secs(4 * SHIP_SECONDS);
    let mut pending_seen = false;
    while Instant::now() < writing_until && !pending_seen {
        source.write(100).await;
        pending_seen = running
            .report()
            .health
            .is_some_and(|health| health.pending_commits);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    running.stop().await;
    assert!(
        pending_seen,
        "no tick reported unarchived commits while writing"
    );
}

#[tokio::test]
async fn restart_mid_tick_keeps_contiguity() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;

    source.ledger.lock().unwrap().hold_finish = true;
    source.write(100).await;
    eventually("a second declare", 60, async || source.declares().len() == 2).await;
    running.stop().await;
    source.ledger.lock().unwrap().hold_finish = false;

    let cursor = source.cursor();
    let running = start(&source, &source.cfg, cursor, ShipLimits::default());
    source.write(100).await;
    eventually("a second accepted archive", 60, async || source.accepted().len() == 2).await;
    let report = running.report();
    running.stop().await;

    let accepted = source.accepted();
    assert_contiguous(&accepted);
    assert_eq!(accepted[1]["gap"], false);
    assert!(report.gap.is_none(), "{report:?}");
    assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
}

async fn put_durable_slot_back(cfg: &DatabaseConfig) -> tokio_postgres::Client {
    let client = connection::connect(cfg).await.unwrap();
    let work = work_slot(&cfg.generated_id);
    eventually("the work slot released", 30, async || {
        !slots::state(&client, &work)
            .await
            .unwrap()
            .is_some_and(|slot| slot.active)
    })
    .await;
    slots::drop_if_exists(&client, &work).await.unwrap();
    slots::drop_if_exists(&client, &durable_slot(&cfg.generated_id))
        .await
        .unwrap();
    slots::create_durable(&client, &durable_slot(&cfg.generated_id))
        .await
        .unwrap();
    client
}

async fn durable_restart_on(client: &tokio_postgres::Client, cfg: &DatabaseConfig) -> u64 {
    slots::state(client, &durable_slot(&cfg.generated_id))
        .await
        .unwrap()
        .and_then(|slot| slot.restart_lsn)
        .unwrap()
}

fn spooled_tail(cfg: &DatabaseConfig, end: u64) -> Option<PathBuf> {
    complete_segments(&spool_of(cfg), SEGMENT_SIZE)
        .unwrap_or_default()
        .into_iter()
        .find(|segment| segment.timeline == 1 && segment.start + SEGMENT_SIZE == end)
        .map(|segment| segment.path)
}

#[tokio::test]
async fn crash_before_advance_rechecks_tail_and_resumes() {
    let source = source().await;
    let first = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    first.stop().await;
    let cursor = source.cursor().unwrap();
    let accepted_end: u64 = cursor.position.parse().unwrap();
    assert!(cursor.tail_hash.is_some(), "{cursor:?}");

    let client = put_durable_slot_back(&source.cfg).await;
    assert!(durable_restart_on(&client, &source.cfg).await < accepted_end);
    source.write(100).await;

    let running = start(&source, &source.cfg, Some(cursor), ShipLimits::default());
    eventually("the receiver", 30, async || source.receiving().await).await;
    assert!(durable_restart_on(&client, &source.cfg).await < accepted_end);
    eventually("the tail re-received", 30, async || {
        spooled_tail(&source.cfg, accepted_end).is_some()
    })
    .await;

    eventually("an archive after the cursor", 60, async || {
        source.accepted().len() == 2
    })
    .await;
    let shipped_end = position_of(&source.accepted()[1], "endPosition");
    eventually("the durable slot at the new cursor", 30, async || {
        durable_restart_on(&client, &source.cfg).await == shipped_end
    })
    .await;
    let broke = running.reached(LogStreamState::Broken);
    running.stop().await;
    let accepted = source.accepted();
    assert_eq!(position_of(&accepted[1], "startPosition"), accepted_end);
    assert_eq!(accepted[1]["gap"], false);
    assert_eq!(source.declares().len(), 2);
    assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
    assert!(!broke);
}

fn copy_data_directory(cfg: &DatabaseConfig, target: &std::path::Path) {
    let copied = std::process::Command::new(select_pg_path("18").join("pg_basebackup"))
        .args(["-w", "-X", "stream", "-c", "fast", "-D"])
        .arg(target)
        .args([
            "-h",
            &cfg.host,
            "-p",
            &cfg.port.to_string(),
            "-U",
            &cfg.username,
        ])
        .env("PGPASSWORD", &cfg.password)
        .output()
        .unwrap();
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
}

async fn restore_copy(
    cfg: &DatabaseConfig,
    copy: &std::path::Path,
) -> (ContainerAsync<GenericImage>, DatabaseConfig) {
    let container = GenericImage::new("postgres", "18")
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("PGDATA", "/srv/restored")
        .with_copy_to("/srv/restored", copy.to_path_buf())
        .with_cmd([
            "-c",
            "fsync=off",
            "-c",
            "summarize_wal=on",
            "-c",
            "max_slot_wal_keep_size=10GB",
            "-c",
            "autovacuum=off",
        ])
        .start()
        .await
        .unwrap();
    let restored = DatabaseConfig {
        host: container.get_host().await.unwrap().to_string(),
        port: container.get_host_port_ipv4(5432).await.unwrap(),
        ..cfg.clone()
    };
    (container, restored)
}

#[tokio::test]
async fn rolled_back_source_with_slot_behind_is_refused() {
    rolled_back_source_is_refused(true).await;
}

#[tokio::test]
async fn rolled_back_source_without_its_slot_is_refused() {
    rolled_back_source_is_refused(false).await;
}

async fn rolled_back_source_is_refused(slot_restored: bool) {
    let source = source().await;
    let copy = tempfile::TempDir::new().unwrap();
    copy_data_directory(&source.cfg, copy.path());

    let first = start(&source, &source.cfg, None, ShipLimits::default());
    for archives in 1..=2 {
        source.write(100).await;
        eventually("an archive", 60, async || {
            source.accepted().len() == archives
        })
        .await;
    }
    first.stop().await;
    let cursor = source.cursor().unwrap();
    let archived: u64 = cursor.position.parse().unwrap();
    assert!(cursor.tail_hash.is_some(), "{cursor:?}");
    let declared = source.declares().len();

    let (_restored, restored_cfg) = restore_copy(&source.cfg, copy.path()).await;
    let client = if slot_restored {
        let client = put_durable_slot_back(&restored_cfg).await;
        assert!(durable_restart_on(&client, &restored_cfg).await < archived);
        client
    } else {
        connection::connect(&restored_cfg).await.unwrap()
    };
    let mut written = 0;
    while written <= archived {
        execute(
            &restored_cfg,
            "INSERT INTO marks (payload) SELECT repeat('y', 1000) FROM generate_series(1, 5000)",
        )
        .await;
        let text: String = client
            .query_one("SELECT pg_current_wal_lsn()::text", &[])
            .await
            .unwrap()
            .get(0);
        written = crate::domain::postgres::cluster::pitr::position::parse_lsn(&text).unwrap();
    }

    let running = start(
        &source,
        &restored_cfg,
        Some(cursor.clone()),
        ShipLimits::default(),
    );
    eventually("a broken stream", 60, async || {
        running.report().state == LogStreamState::Broken
    })
    .await;
    tokio::time::sleep(Duration::from_secs(SHIP_SECONDS + 2)).await;
    let report = running.report();
    running.stop().await;

    assert_eq!(
        report.error.as_deref(),
        Some(
            format!(
                "The server's WAL before {} differs from the archived WAL: the source was restored or rolled back. Turn point-in-time recovery off and on again, then take a new full backup.",
                format_lsn(archived)
            )
            .as_str()
        )
    );
    assert_eq!(report.state, LogStreamState::Broken);
    assert_eq!(
        source.declares().len(),
        declared,
        "{:#?}",
        source.declares()
    );
    let tail =
        spooled_tail(&restored_cfg, archived).expect("the re-received tail left in the spool");
    let tail_hash = hex::encode(Sha256::digest(std::fs::read(tail).unwrap()));
    assert_ne!(Some(tail_hash), cursor.tail_hash);
    assert!(durable_restart_on(&client, &restored_cfg).await < archived);
    assert!(
        !slots::state(&client, &work_slot(&restored_cfg.generated_id))
            .await
            .unwrap()
            .is_some_and(|slot| slot.active)
    );
}

#[tokio::test]
async fn lost_slot_reports_gap() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    running.stop().await;
    let old_cursor = source.cursor().unwrap();

    eventually("the work slot released", 30, async || !source.receiving().await).await;
    let client = connection::connect(&source.cfg).await.unwrap();
    slots::drop_if_exists(&client, &work_slot(&source.cfg.generated_id)).await.unwrap();
    slots::drop_if_exists(&client, &durable_slot(&source.cfg.generated_id)).await.unwrap();
    source.write(100).await;
    switch_lsn(&client).await;
    source.write(100).await;
    client.batch_execute("CHECKPOINT").await.unwrap();

    let running = start(&source, &source.cfg, Some(old_cursor.clone()), ShipLimits::default());
    eventually("a reported gap", 30, async || running.report().gap.is_some()).await;
    let gap = running.report().gap.unwrap();
    assert_eq!(gap.from, old_cursor.position);
    assert!(gap.to.parse::<u64>().unwrap() > old_cursor.position.parse::<u64>().unwrap());

    source.write(100).await;
    eventually("an archive after the gap", 60, async || source.accepted().len() == 2).await;
    running.stop().await;
    let accepted = source.accepted();
    assert_eq!(accepted[1]["gap"], true);
    assert!(position_of(&accepted[1], "startPosition") > position_of(&accepted[0], "endPosition"));
}

#[tokio::test]
async fn server_restart_resumes_without_gap() {
    let source = source_on(Some(free_port())).await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;

    source.container.stop_with_timeout(Some(10)).await.unwrap();
    source.container.start().await.unwrap();
    eventually("the server back", 60, async || connection::connect(&source.cfg).await.is_ok()).await;
    for _ in 0..5 {
        source.write(100).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let written = source.current_lsn().await;
    eventually("the writes after the restart archived", 120, async || {
        source.archived_through(written)
    })
    .await;
    let broke = running.reached(LogStreamState::Broken);
    running.stop().await;

    let declares = source.declares();
    let accepted = source.accepted();
    assert_contiguous(&accepted);
    assert!(declares.iter().all(|archive| archive["gap"] == false), "{declares:#?}");
    assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
    assert!(!broke);
}

#[tokio::test]
async fn burst_ships_before_interval_and_pauses_above_limit() {
    let source = source().await;
    let mut cfg = source.cfg.clone();
    cfg.options.insert("log_ship_seconds".to_string(), json!(60));
    source.ledger.lock().unwrap().declare_delay = Duration::from_secs(3);
    let limits = ShipLimits { ship_bytes: 32 * MIB, pause_bytes: 64 * MIB };
    let started = Instant::now();
    let running = start(&source, &cfg, None, limits);
    eventually("the receiver", 30, async || source.receiving().await).await;

    let bulk = tokio::spawn({
        let cfg = cfg.clone();
        async move {
            for _ in 0..10 {
                execute(
                    &cfg,
                    "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 20000)",
                )
                .await;
            }
        }
    });

    let spool = spool_of(&cfg);
    let mut first_declare_after = None;
    let mut paused_above_limit = false;
    while (first_declare_after.is_none() || !paused_above_limit || !bulk.is_finished())
        && started.elapsed() < Duration::from_secs(120)
    {
        let complete = complete_segments(&spool, SEGMENT_SIZE)
            .map(|segments| total_bytes(&segments))
            .unwrap_or(0);
        if complete > limits.pause_bytes && !source.receiving().await {
            paused_above_limit = true;
        }
        if first_declare_after.is_none() && !source.declares().is_empty() {
            first_declare_after = Some(started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bulk.await.unwrap();
    let first_declare_after = first_declare_after.expect("no declare");
    assert!(first_declare_after < Duration::from_secs(60), "{first_declare_after:?}");
    assert!(paused_above_limit);
    eventually("the receiver resumed", 120, async || source.receiving().await).await;
    running.stop().await;
    assert_contiguous(&source.accepted());
}

#[tokio::test]
async fn broken_on_preflight_failure() {
    let source = source().await;
    execute(
        &source.cfg,
        "CREATE ROLE limited LOGIN REPLICATION NOSUPERUSER PASSWORD 'changeme'",
    )
    .await;
    let limited = DatabaseConfig { username: "limited".to_string(), ..source.cfg.clone() };
    let running = start(&source, &limited, None, ShipLimits::default());
    eventually("a broken stream", 30, async || running.report().state == LogStreamState::Broken).await;
    let report = running.report();
    running.stop().await;
    assert!(
        report.error.as_deref().unwrap_or_default().contains("GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited;"),
        "{report:?}"
    );
    assert!(source.slot(&durable_slot(&source.cfg.generated_id)).await.is_none());
    assert!(source.slot(&work_slot(&source.cfg.generated_id)).await.is_none());
}

#[tokio::test]
async fn drop_action_removes_both_slots() {
    let source = source().await;
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;
    assert!(spool_of(&source.cfg).is_dir());

    let generated_id = source.cfg.generated_id.clone();
    let unreachable = DatabaseConfig { port: free_port(), ..source.cfg.clone() };
    service.reconcile(
        &[status(&unreachable, "drop")],
        &DatabasesConfig { databases: vec![unreachable.clone()] },
    );
    eventually("the failed drop reported", 30, async || {
        service.reports()[&generated_id].error.is_some()
    })
    .await;
    assert_ne!(service.reports()[&generated_id].state, LogStreamState::Stopped);
    assert!(source.slot(&durable_slot(&generated_id)).await.is_some());

    service.reconcile(&[status(&source.cfg, "drop")], &configs);
    eventually("both slots and the spool gone", 30, async || {
        source.slot(&durable_slot(&generated_id)).await.is_none()
            && source.slot(&work_slot(&generated_id)).await.is_none()
            && !spool_of(&source.cfg).exists()
            && service.reports()[&generated_id].state == LogStreamState::Stopped
    })
    .await;
    assert!(service.reports()[&generated_id].error.is_none());
}

#[tokio::test]
async fn failed_drop_keeps_its_connection_settings_for_retries() {
    let source = source().await;
    let generated_id = source.cfg.generated_id.clone();
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;

    let proxied_port = free_port();
    let proxied = DatabaseConfig {
        host: "127.0.0.1".to_string(),
        port: proxied_port,
        ..source.cfg.clone()
    };
    let no_config = DatabasesConfig { databases: vec![] };
    service.reconcile(
        &[status(&proxied, "drop")],
        &DatabasesConfig { databases: vec![proxied.clone()] },
    );
    eventually("the first drop failed", 30, async || {
        service.reports()[&generated_id].error.is_some()
    })
    .await;
    let first_error = service.reports()[&generated_id].error.clone().unwrap();

    service.reconcile(&[status(&proxied, "drop")], &no_config);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let retried = service.reports()[&generated_id].clone();
    assert!(!retried.error.as_deref().unwrap().contains("no connection settings"), "{retried:?}");
    assert_ne!(retried.state, LogStreamState::Stopped);
    assert!(source.slot(&durable_slot(&generated_id)).await.is_some(), "{first_error}");

    let forwarded = tokio::net::TcpListener::bind(("127.0.0.1", proxied_port)).await.unwrap();
    let upstream = (source.cfg.host.clone(), source.cfg.port);
    let forwarder = tokio::spawn(async move {
        loop {
            let (mut inbound, _) = forwarded.accept().await.unwrap();
            let upstream = upstream.clone();
            tokio::spawn(async move {
                if let Ok(mut outbound) = tokio::net::TcpStream::connect(upstream).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });
    service.reconcile(&[status(&proxied, "drop")], &no_config);
    eventually("both slots dropped through the captured settings", 60, async || {
        source.slot(&durable_slot(&generated_id)).await.is_none()
            && source.slot(&work_slot(&generated_id)).await.is_none()
            && service.reports()[&generated_id].state == LogStreamState::Stopped
    })
    .await;
    forwarder.abort();
}

#[tokio::test]
async fn second_stream_on_same_source_reports_broken() {
    let source = source().await;
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut first = LogStreamService::new(source.ctx.clone());
    first.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the first receiver", 30, async || source.receiving().await).await;

    let mut second = LogStreamService::new(source.ctx.clone());
    let second_started = Instant::now();
    second.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the second stream failing", 30, async || {
        second.reports()[&source.cfg.generated_id].error.is_some()
    })
    .await;
    let report = second.reports()[&source.cfg.generated_id].clone();
    assert!(report.error.as_deref().unwrap_or_default().contains("active"), "{report:?}");
    assert_ne!(report.state, LogStreamState::Broken, "{report:?}");
    eventually("the second stream broken", 90, async || {
        second.reports()[&source.cfg.generated_id].state == LogStreamState::Broken
    })
    .await;
    assert!(second_started.elapsed() > Duration::from_secs(3 * SHIP_SECONDS));

    source.write(100).await;
    eventually("the first stream shipping", 60, async || source.accepted().len() == 1).await;
    assert_eq!(first.reports()[&source.cfg.generated_id].state, LogStreamState::Streaming);
}

#[tokio::test]
async fn cursor_ahead_of_server_is_refused() {
    let source = source().await;
    let facts = preflight(&source.cfg).await.unwrap();
    let lineage = lineage(facts.system_identifier, facts.timeline);
    let ahead = (source.current_lsn().await.div_ceil(SEGMENT_SIZE) + 4) * SEGMENT_SIZE;
    source.ledger.lock().unwrap().cursor = Some((ahead, lineage.clone(), Value::Null, Value::Null));
    let spool = spool_of(&source.cfg);
    std::fs::create_dir_all(&spool).unwrap();
    let spooled = spool.join(format!("{:08X}0000000000000001", facts.timeline));
    std::fs::write(&spooled, b"wal").unwrap();

    let running = start(
        &source,
        &source.cfg,
        Some(LogCursor { position: ahead.to_string(), lineage, covered_until: None, tail_hash: None }),
        ShipLimits::default(),
    );
    source.write(100).await;
    eventually("a broken stream", 30, async || running.report().state == LogStreamState::Broken).await;
    tokio::time::sleep(Duration::from_secs(SHIP_SECONDS + 2)).await;
    let report = running.report();
    running.stop().await;

    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("The server's WAL ("), "{error}");
    assert!(
        error.ends_with(&format!(
            ") is behind the archived position ({}): the source was restored or rolled back. Turn point-in-time recovery off and on again, then take a new full backup.",
            format_lsn(ahead)
        )),
        "{error}"
    );
    assert_eq!(report.state, LogStreamState::Broken);
    assert!(source.declares().is_empty(), "{:#?}", source.declares());
    assert!(spooled.is_file());
    assert!(!source.receiving().await);
}

#[tokio::test]
async fn fresh_start_over_lost_slot_recreates_it() {
    let source = source().await;
    let durable = durable_slot(&source.cfg.generated_id);
    let client = connection::connect(&source.cfg).await.unwrap();
    client
        .execute("SELECT pg_create_physical_replication_slot($1, false)", &[&durable])
        .await
        .unwrap();
    assert!(source.slot(&durable).await.is_some_and(|slot| slot.restart_lsn.is_none()));

    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("an accepted archive", 60, async || source.accepted().len() == 1).await;
    running.stop().await;
    assert!(source.durable_restart().await.is_some());
}

#[tokio::test]
async fn drop_without_config_reports_error() {
    let source = source().await;
    let generated_id = source.cfg.generated_id.clone();
    let no_config = DatabasesConfig { databases: vec![] };

    let mut unconfigured = LogStreamService::new(source.ctx.clone());
    unconfigured.reconcile(&[status(&source.cfg, "drop")], &no_config);
    eventually("the failed drop reported", 30, async || {
        unconfigured.reports()[&generated_id].error.is_some()
    })
    .await;
    let report = unconfigured.reports()[&generated_id].clone();
    assert_eq!(report.state, LogStreamState::Stalled);
    assert_eq!(
        report.error.as_deref(),
        Some("Cannot drop the replication slots: no connection settings for this source")
    );

    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;
    service.reconcile(&[status(&source.cfg, "drop")], &no_config);
    eventually("both slots dropped with the running stream's settings", 30, async || {
        source.slot(&durable_slot(&generated_id)).await.is_none()
            && source.slot(&work_slot(&generated_id)).await.is_none()
            && service.reports()[&generated_id].state == LogStreamState::Stopped
    })
    .await;
    assert!(!spool_of(&source.cfg).exists());
}

#[tokio::test]
async fn vanished_source_stops_and_removes_its_spool() {
    let source = source().await;
    let generated_id = source.cfg.generated_id.clone();
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;
    assert!(spool_of(&source.cfg).is_dir());

    service.reconcile(&[], &configs);
    assert!(!service.reports().contains_key(&generated_id));
    eventually("the stream stopped and its spool removed", 30, async || {
        !source.receiving().await && !spool_of(&source.cfg).exists()
    })
    .await;
}

#[tokio::test]
async fn stop_action_removes_the_spool() {
    let source = source().await;
    let generated_id = source.cfg.generated_id.clone();
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;
    assert!(spool_of(&source.cfg).is_dir());

    service.reconcile(&[status(&source.cfg, "stop")], &configs);
    assert_eq!(service.reports()[&generated_id].state, LogStreamState::Stopped);
    eventually("the stream stopped and its spool removed", 30, async || {
        !source.receiving().await && !spool_of(&source.cfg).exists()
    })
    .await;
}

#[tokio::test]
async fn rejected_ticks_still_report_health() {
    let source = source().await;
    source.ledger.lock().unwrap().reject_all = true;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    let writing_until = Instant::now() + Duration::from_secs(3 * SHIP_SECONDS);
    while Instant::now() < writing_until {
        source.write(100).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    eventually("a health report while every archive is rejected", 90, async || {
        running
            .report()
            .health
            .is_some_and(|health| health.pending_commits)
    })
    .await;
    let health = running.report().health.unwrap();
    running.stop().await;

    assert!(source.accepted().is_empty());
    let slot = health.slot.expect("the durable slot is reported");
    assert!(slot.safe_wal_size.unwrap() < slot.keep_limit.unwrap() + 16 * 1024 * 1024);
}

#[tokio::test]
async fn rejected_archives_report_stalled() {
    let source = source().await;
    source.ledger.lock().unwrap().reject_all = true;
    let started = Instant::now();
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a stalled stream", 120, async || running.report().state == LogStreamState::Stalled).await;
    let stalled_after = started.elapsed();
    let report = running.report();
    running.stop().await;

    assert!(stalled_after > Duration::from_secs(3 * SHIP_SECONDS), "{stalled_after:?}");
    assert!(report.error.is_some(), "{report:?}");
    assert!(source.accepted().is_empty());
    assert!(source.ledger.lock().unwrap().conflicts >= 2);
}

const BULK_INSERT: &str =
    "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 40000)";

async fn watch_spool(cfg: DatabaseConfig, pause_bytes: u64, done: CancellationToken) -> (bool, bool) {
    let spool = spool_of(&cfg);
    let work = work_slot(&cfg.generated_id);
    let client = connection::connect(&cfg).await.unwrap();
    let mut paused_above_limit = false;
    let mut receiving_above_limit_since: Option<Instant> = None;
    let mut kept_receiving_above_limit = false;
    while !done.is_cancelled() {
        let complete = complete_segments(&spool, SEGMENT_SIZE)
            .map(|segments| total_bytes(&segments))
            .unwrap_or(0);
        let receiving = slots::state(&client, &work).await.unwrap().is_some_and(|slot| slot.active);
        if complete > pause_bytes && receiving {
            let since = *receiving_above_limit_since.get_or_insert_with(Instant::now);
            kept_receiving_above_limit |= since.elapsed() > Duration::from_secs(1);
        } else {
            receiving_above_limit_since = None;
            paused_above_limit |= complete > pause_bytes;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (paused_above_limit, kept_receiving_above_limit)
}

#[tokio::test]
async fn long_transaction_keeps_shipping_under_back_pressure() {
    let source = source().await;
    let first = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    first.stop().await;
    let cursor = source.cursor().unwrap();
    let known_covered = cursor.covered_until.unwrap();

    let transaction = connection::connect(&source.cfg).await.unwrap();
    transaction.batch_execute("BEGIN").await.unwrap();
    for _ in 0..5 {
        transaction.batch_execute(BULK_INSERT).await.unwrap();
    }

    let mut cfg = source.cfg.clone();
    cfg.options.insert("log_ship_seconds".to_string(), json!(60));
    source.ledger.lock().unwrap().declare_delay = Duration::from_secs(1);
    let limits = ShipLimits { ship_bytes: 32 * MIB, pause_bytes: 64 * MIB };
    let done = CancellationToken::new();
    let watcher = tokio::spawn(watch_spool(cfg.clone(), limits.pause_bytes, done.clone()));
    let running = start(&source, &cfg, Some(cursor), limits);
    let deadline = Instant::now() + Duration::from_secs(120);
    while source.accepted().len() < 3 && Instant::now() < deadline {
        transaction
            .batch_execute(
                "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 10000)",
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let during = source.accepted();
    transaction.batch_execute("COMMIT").await.unwrap();
    done.cancel();
    let (paused_above_limit, kept_receiving_above_limit) = watcher.await.unwrap();
    let stalled = running.reached(LogStreamState::Stalled);
    let failed = running.reported_an_error();
    running.stop().await;

    assert!(during.len() >= 3, "{during:#?}");
    assert_contiguous(&during);
    assert!(during[1..].iter().all(|archive| archive["lastCommitAt"].is_null()), "{during:#?}");
    assert_eq!(
        serde_json::from_value::<DateTime<Utc>>(during[1]["coveredUntil"].clone()).unwrap(),
        known_covered
    );
    assert!(paused_above_limit);
    assert!(!kept_receiving_above_limit);
    assert!(!stalled);
    assert!(!failed);
}

#[tokio::test]
async fn receiver_exit_restarts_the_cycle() {
    let source = source().await;
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;

    let work = work_slot(&source.cfg.generated_id);
    let client = connection::connect(&source.cfg).await.unwrap();
    client
        .execute(
            "SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots WHERE slot_name = $1 AND active",
            &[&work],
        )
        .await
        .unwrap();
    eventually("the walsender gone", 30, async || !source.receiving().await).await;
    slots::drop_if_exists(&client, &work).await.unwrap();
    eventually("the work slot copied again", 60, async || source.receiving().await).await;

    source.write(100).await;
    let written = source.current_lsn().await;
    eventually("the writes archived", 90, async || source.archived_through(written)).await;
    let broke = running.reached(LogStreamState::Broken);
    running.stop().await;

    let declares = source.declares();
    assert_contiguous(&source.accepted());
    assert!(declares.iter().all(|archive| archive["gap"] == false), "{declares:#?}");
    assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
    assert!(!broke);
}

#[tokio::test]
async fn config_change_restarts_the_stream() {
    let source = source().await;
    let generated_id = source.cfg.generated_id.clone();
    let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
    let mut service = LogStreamService::new(source.ctx.clone());
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    eventually("the receiver", 30, async || source.receiving().await).await;
    service.reconcile(&[status(&source.cfg, "stream")], &configs);
    assert_eq!(service.reports()[&generated_id].state, LogStreamState::Streaming);

    let rotated = DatabaseConfig { password: "rotated".to_string(), ..source.cfg.clone() };
    service.reconcile(
        &[status(&rotated, "stream")],
        &DatabasesConfig { databases: vec![rotated.clone()] },
    );
    eventually("the stream restarted with the new password", 30, async || {
        service.reports()[&generated_id]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("password authentication failed"))
    })
    .await;
    assert_ne!(service.reports()[&generated_id].state, LogStreamState::Broken);
}

async fn terminate_receiver(source: &Source) {
    connection::connect(&source.cfg)
        .await
        .unwrap()
        .execute(
            "SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots WHERE slot_name = $1 AND active",
            &[&work_slot(&source.cfg.generated_id)],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn receiver_exit_during_an_accepted_ship_keeps_the_stream_healthy() {
    let source = source().await;
    source.ledger.lock().unwrap().declare_delay = Duration::from_secs(25);
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    eventually("the receiver", 30, async || source.receiving().await).await;
    source.write(100).await;
    eventually("a declare", 60, async || source.declares().len() == 1).await;
    terminate_receiver(&source).await;
    eventually("the accepted archive", 60, async || source.accepted().len() == 1).await;
    eventually("the receiver back", 60, async || source.receiving().await).await;
    let broke = running.reached(LogStreamState::Broken);
    let report = running.report();
    running.stop().await;

    assert!(!broke);
    assert_eq!(report.position, source.accepted()[0]["endPosition"].as_str().map(str::to_string));
}

#[tokio::test]
async fn receiver_exit_during_a_rejected_ship_keeps_the_dashboard_cursor() {
    let source = source().await;
    let facts = preflight(&source.cfg).await.unwrap();
    source.ledger.lock().unwrap().declare_delay = Duration::from_secs(3);
    let running = start(&source, &source.cfg, None, ShipLimits::default());
    eventually("the receiver", 30, async || source.receiving().await).await;
    source.write(100).await;
    let client = connection::connect(&source.cfg).await.unwrap();
    let ahead = switch_lsn(&client).await.div_ceil(SEGMENT_SIZE) * SEGMENT_SIZE;
    source.ledger.lock().unwrap().cursor = Some((
        ahead,
        lineage(facts.system_identifier, facts.timeline),
        Value::Null,
        Value::Null,
    ));
    source.write(100).await;
    eventually("a rejected declare", 60, async || source.ledger.lock().unwrap().conflicts == 1).await;
    terminate_receiver(&source).await;
    eventually("an accepted archive", 90, async || source.accepted().len() == 1).await;
    running.stop().await;

    assert_eq!(source.ledger.lock().unwrap().conflicts, 1);
    assert_eq!(position_of(&source.accepted()[0], "startPosition"), ahead);
}

#[tokio::test]
async fn a_paused_ship_does_not_switch_wal() {
    use crate::domain::postgres::cluster::pitr::position::segment_start;
    use crate::services::log_stream::ship::{ShipOutcome, once};
    let source = source().await;
    let facts = preflight(&source.cfg).await.unwrap();
    let client = connection::connect(&source.cfg).await.unwrap();
    let durable = durable_slot(&source.cfg.generated_id);
    let work = work_slot(&source.cfg.generated_id);
    slots::create_durable(&client, &durable).await.unwrap();
    slots::recopy_work(&client, &durable, &work).await.unwrap();
    source.write(100).await;
    switch_lsn(&client).await;
    source.write(100).await;
    let written = source.current_lsn().await;

    let spool = spool_of(&source.cfg);
    std::fs::create_dir_all(&spool).unwrap();
    let received = std::process::Command::new(select_pg_path("18").join("pg_receivewal"))
        .args(["-w", "--no-loop", "-D"])
        .arg(&spool)
        .arg(format!("--slot={work}"))
        .arg(format!("--endpos={}", format_lsn(written)))
        .args(["-h", &source.cfg.host, "-p", &source.cfg.port.to_string(), "-U", &source.cfg.username])
        .env("PGPASSWORD", &source.cfg.password)
        .output()
        .unwrap();
    assert!(received.status.success(), "{}", String::from_utf8_lossy(&received.stderr));
    slots::drop_if_exists(&client, &work).await.unwrap();

    let mut ship_client = None;
    let (mut cursor, mut gap, mut covered_until) = (None, false, None);
    let started = Instant::now();
    let outcome = once(
        &source.ctx,
        &source.cfg,
        &facts,
        &spool,
        &mut ship_client,
        &mut cursor,
        &mut gap,
        &mut covered_until,
        &[storage()],
        false,
        true,
    )
    .await
    .unwrap();

    assert!(matches!(outcome, ShipOutcome::Accepted { .. }), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(
        segment_start(source.current_lsn().await, SEGMENT_SIZE),
        segment_start(written, SEGMENT_SIZE)
    );
    assert!(source.declares()[0]["lastCommitAt"].is_string(), "{:#?}", source.declares());
}

#[tokio::test]
async fn a_gap_forgets_the_coverage_before_it() {
    let source = source().await;
    let first = start(&source, &source.cfg, None, ShipLimits::default());
    source.write(100).await;
    eventually("a first archive", 60, async || source.accepted().len() == 1).await;
    first.stop().await;
    let old_cursor = source.cursor().unwrap();
    assert!(old_cursor.covered_until.is_some());

    eventually("the work slot released", 30, async || !source.receiving().await).await;
    let client = connection::connect(&source.cfg).await.unwrap();
    slots::drop_if_exists(&client, &work_slot(&source.cfg.generated_id)).await.unwrap();
    slots::drop_if_exists(&client, &durable_slot(&source.cfg.generated_id)).await.unwrap();
    source.write(100).await;
    switch_lsn(&client).await;
    client.batch_execute("CHECKPOINT").await.unwrap();
    let transaction = connection::connect(&source.cfg).await.unwrap();
    transaction.batch_execute("BEGIN").await.unwrap();
    transaction
        .batch_execute(
            "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 60000)",
        )
        .await
        .unwrap();

    let limits = ShipLimits { ship_bytes: 64 * MIB, pause_bytes: 16 * MIB };
    let running = start(&source, &source.cfg, Some(old_cursor), limits);
    eventually("a reported gap", 30, async || running.report().gap.is_some()).await;
    eventually("the receiver paused over the limit", 60, async || {
        let complete = complete_segments(&spool_of(&source.cfg), SEGMENT_SIZE)
            .map(|segments| total_bytes(&segments))
            .unwrap_or(0);
        complete > limits.pause_bytes && !source.receiving().await
    })
    .await;
    tokio::time::sleep(Duration::from_secs(SHIP_SECONDS + 5)).await;
    let declares = source.declares();
    running.stop().await;
    transaction.batch_execute("COMMIT").await.unwrap();

    assert_eq!(declares.len(), 1, "{declares:#?}");
}

#[tokio::test]
async fn a_stalled_source_query_times_out_and_reconnects() {
    use crate::services::log_stream::ship::on_source;
    let source = source().await;
    let limit = Duration::from_secs(1);
    let backend = async |client: &tokio_postgres::Client| -> anyhow::Result<i32> {
        Ok(client.query_one("SELECT pg_backend_pid()", &[]).await?.get(0))
    };
    let mut client = None;
    let first = on_source(&source.cfg, &mut client, limit, backend).await.unwrap();
    assert_eq!(on_source(&source.cfg, &mut client, limit, backend).await.unwrap(), first);

    let started = Instant::now();
    let stalled = on_source(&source.cfg, &mut client, limit, async |client| {
        client.batch_execute("SELECT pg_sleep(10)").await?;
        Ok(())
    })
    .await;
    assert!(stalled.is_err());
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(client.is_none());

    assert_ne!(on_source(&source.cfg, &mut client, limit, backend).await.unwrap(), first);
}

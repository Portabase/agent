mod unit {
    use crate::domain::postgres::cluster::pitr::position::{
        format_lsn, lineage, parse_lsn, parse_segment_file_name, segment_file_name, segment_start,
    };
    use crate::domain::postgres::cluster::pitr::checks::proposed_slot_limit_gb;
    use crate::domain::postgres::cluster::pitr::reconcile::decide;
    use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
    use crate::domain::postgres::cluster::pitr::waldump::parse_last_commit;
    use crate::domain::postgres::cluster::pitr::{
        durable_slot, work_slot, CursorFacts, Reconciliation, SlotState,
    };

    const SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

    fn slot(restart_lsn: Option<u64>, wal_status: Option<&str>) -> SlotState {
        SlotState {
            restart_lsn,
            wal_status: wal_status.map(str::to_string),
            active: false,
        }
    }

    fn cursor(position: u64, lineage: &str) -> CursorFacts {
        CursorFacts {
            position,
            lineage: lineage.to_string(),
        }
    }

    #[test]
    fn lsn_round_trips() {
        assert_eq!(parse_lsn("0/3000028").unwrap(), 0x3000028);
        assert_eq!(parse_lsn("16/B374D848").unwrap(), 0x16_B374D848);
        assert_eq!(format_lsn(0x16_B374D848), "16/B374D848");
        assert!(parse_lsn("zz").is_err());
    }

    #[test]
    fn segment_names_follow_postgres() {
        assert_eq!(segment_start(0x3000028, SEGMENT_SIZE), 0x3000000);
        assert_eq!(
            segment_file_name(1, 0x3000028, SEGMENT_SIZE),
            "000000010000000000000003"
        );
        assert_eq!(
            segment_file_name(2, 0x16_B374D848, SEGMENT_SIZE),
            "0000000200000016000000B3"
        );
        assert_eq!(
            parse_segment_file_name("000000010000000000000003", SEGMENT_SIZE),
            Some((1, 0x3000000))
        );
        assert_eq!(
            parse_segment_file_name("000000010000000000000003.partial", SEGMENT_SIZE),
            None
        );
        assert_eq!(parse_segment_file_name("00000002.history", SEGMENT_SIZE), None);
    }

    #[test]
    fn slot_names() {
        let generated_id = "40875631-E3D2-4dfe-a26b-2a347ecc64fd";
        assert_eq!(
            durable_slot(generated_id),
            "portabase_40875631e3d24dfea26b2a347ecc64fd"
        );
        assert!(work_slot(generated_id).ends_with("_work"));
        assert!(durable_slot(generated_id).len() <= 63);
        assert!(work_slot(generated_id).len() <= 63);
    }

    #[test]
    fn lineage_text() {
        assert_eq!(lineage(7312345678901234567, 3), "7312345678901234567:3");
    }

    #[test]
    fn reconcile_cases() {
        assert_eq!(decide(None, None, "1:1"), Reconciliation::CreateFresh);
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("reserved"))), "1:1"),
            Reconciliation::Resume
        );
        assert_eq!(
            decide(Some(&cursor(200, "1:1")), Some(&slot(Some(100), None)), "1:1"),
            Reconciliation::AdvanceDurable(200)
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(300), None)), "1:1"),
            Reconciliation::Gap { from: 100, recreate: false }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), None, "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(None, None)), "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("lost"))), "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), None)), "1:2"),
            Reconciliation::NewLineage
        );
        assert_eq!(
            decide(None, Some(&slot(Some(100), None)), "1:1"),
            Reconciliation::Resume
        );
    }

    #[test]
    fn proposed_limit() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(proposed_slot_limit_gb(20 * GIB), 10);
        assert_eq!(proposed_slot_limit_gb(100 * GIB), 25);
        assert_eq!(proposed_slot_limit_gb(1024 * GIB), 256);
        assert_eq!(proposed_slot_limit_gb(41 * GIB), 11);
    }

    fn spool_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), b"wal").unwrap();
        }
        dir
    }

    #[test]
    fn spool_lists_only_complete_segments() {
        let dir = spool_with(&[
            "000000010000000000000004",
            "000000010000000000000003",
            "000000010000000000000005.partial",
            "00000002.history",
            "tmp-upload",
        ]);
        let segments = complete_segments(dir.path(), SEGMENT_SIZE).unwrap();
        let names: Vec<_> = segments.iter().map(|segment| segment.name.as_str()).collect();
        assert_eq!(names, ["000000010000000000000003", "000000010000000000000004"]);
        assert_eq!(segments[0].start, 0x3000000);
        assert_eq!(segments[0].size_bytes, 3);

        let from_cursor = contiguous_run(&segments, Some(0x4000000), SEGMENT_SIZE);
        assert_eq!(from_cursor.len(), 1);
        assert_eq!(from_cursor[0].name, "000000010000000000000004");
        assert_eq!(contiguous_run(&segments, None, SEGMENT_SIZE).len(), 2);
        assert!(contiguous_run(&segments, Some(0x9000000), SEGMENT_SIZE).is_empty());
    }

    #[test]
    fn contiguous_run_stops_at_hole_and_timeline_change() {
        let hole = spool_with(&["000000010000000000000003", "000000010000000000000005"]);
        let segments = complete_segments(hole.path(), SEGMENT_SIZE).unwrap();
        let run = contiguous_run(&segments, None, SEGMENT_SIZE);
        assert_eq!(run.len(), 1);
        assert_eq!(run[0].name, "000000010000000000000003");

        let fork = spool_with(&["000000010000000000000003", "000000020000000000000004"]);
        let segments = complete_segments(fork.path(), SEGMENT_SIZE).unwrap();
        assert_eq!(contiguous_run(&segments, None, SEGMENT_SIZE).len(), 1);
    }

    #[test]
    fn waldump_parses_last_commit() {
        let output = "\
rmgr: Transaction len (rec/tot):     34/    34, tx:        740, lsn: 0/03000028, prev 0/03000000, desc: COMMIT 2026-12-11 10:00:00.123456 UTC
rmgr: Transaction len (rec/tot):     34/    34, tx:        741, lsn: 0/03000060, prev 0/03000028, desc: ABORT 2026-12-11 10:00:05.500000 UTC
rmgr: Transaction len (rec/tot):     34/    34, tx:        742, lsn: 0/03000098, prev 0/03000060, desc: COMMIT 2026-12-11 10:00:03.000000 UTC
";
        assert_eq!(
            parse_last_commit(output).unwrap().to_rfc3339(),
            "2026-12-11T10:00:05.500+00:00"
        );
        assert_eq!(
            parse_last_commit("rmgr: Standby len: 50, desc: RUNNING_XACTS nextXid 742"),
            None
        );
        assert_eq!(parse_last_commit(""), None);
    }

    #[test]
    fn waldump_reads_commits_followed_by_record_details() {
        let commit = "desc: COMMIT 2026-12-11 10:00:00.000000 UTC; inval msgs: catcache 1";
        let abort = "desc: ABORT 2026-12-11 10:00:01.000000 UTC; rels: base/5/16384";
        assert_eq!(
            parse_last_commit(commit).unwrap().to_rfc3339(),
            "2026-12-11T10:00:00+00:00"
        );
        assert_eq!(
            parse_last_commit(abort).unwrap().to_rfc3339(),
            "2026-12-11T10:00:01+00:00"
        );
    }

    #[test]
    fn waldump_reads_commits_in_utc_whatever_the_zone() {
        let output = "rmgr: Transaction len: 34, desc: COMMIT 2026-12-11 11:00:00.000000 CET";
        assert_eq!(
            parse_last_commit(output).unwrap().to_rfc3339(),
            "2026-12-11T10:00:00+00:00"
        );
    }
}

mod containers {
    use super::super::start_physical_cluster_with;
    use crate::domain::postgres::cluster::pitr::checks::preflight;
    use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
    use crate::domain::postgres::cluster::pitr::waldump::last_commit;
    use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot};
    use crate::domain::postgres::connection::{self, select_pg_path};
    use crate::services::config::DatabaseConfig;
    use crate::tests::init_tracing_for_test;
    use chrono::Utc;
    use std::process::Command;
    use tempfile::TempDir;

    const TAGS: [&str; 2] = ["17", "18"];
    const GENERATED_ID: &str = "40875631-e3d2-4dfe-a26b-2a347ecc64fd";

    async fn execute(cfg: &DatabaseConfig, sql: &str) {
        connection::connect(cfg)
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn switch_lsn(client: &tokio_postgres::Client) -> u64 {
        let text: String = client
            .query_one("SELECT pg_switch_wal()::text", &[])
            .await
            .unwrap()
            .get(0);
        crate::domain::postgres::cluster::pitr::position::parse_lsn(&text).unwrap()
    }

    #[tokio::test]
    async fn preflight_refuses_unlimited_slot_wal() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) = start_physical_cluster_with(tag, true, &[]).await;
            let message = preflight(&cfg).await.unwrap_err().to_string();
            assert!(
                message.contains("ALTER SYSTEM SET max_slot_wal_keep_size = '10GB'"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn preflight_refuses_missing_switch_grant() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            execute(
                &cfg,
                "CREATE ROLE limited LOGIN REPLICATION NOSUPERUSER PASSWORD 'changeme'",
            )
            .await;
            let limited = DatabaseConfig {
                username: "limited".to_string(),
                ..cfg.clone()
            };
            let message = preflight(&limited).await.unwrap_err().to_string();
            assert!(
                message.contains("GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited;"),
                "{message}"
            );

            execute(&cfg, "GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited").await;
            preflight(&limited).await.unwrap();
        }
    }

    #[tokio::test]
    async fn preflight_reads_lineage() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            let facts = preflight(&cfg).await.unwrap();
            let client = connection::connect(&cfg).await.unwrap();
            let system_identifier: i64 = client
                .query_one("SELECT system_identifier FROM pg_control_system()", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(facts.system_identifier, system_identifier as u64);
            assert_eq!(facts.timeline, 1);
            assert_eq!(facts.segment_size, 16 * 1024 * 1024);
            assert_eq!(facts.major.to_string(), tag);
        }
    }

    #[tokio::test]
    async fn slot_lifecycle() {
        init_tracing_for_test();
        let (_container, cfg) =
            start_physical_cluster_with("17", true, &[("max_slot_wal_keep_size", "10GB")]).await;
        let client = connection::connect(&cfg).await.unwrap();
        let durable = durable_slot(GENERATED_ID);
        let work = work_slot(GENERATED_ID);

        assert_eq!(slots::state(&client, &durable).await.unwrap(), None);
        let restart_lsn = slots::create_durable(&client, &durable).await.unwrap();
        let created = slots::state(&client, &durable).await.unwrap().unwrap();
        assert_eq!(created.restart_lsn, Some(restart_lsn));
        assert!(!created.active);

        slots::recopy_work(&client, &durable, &work).await.unwrap();
        slots::recopy_work(&client, &durable, &work).await.unwrap();
        assert_eq!(
            slots::state(&client, &work).await.unwrap().unwrap().restart_lsn,
            Some(restart_lsn)
        );

        let later = switch_lsn(&client).await;
        assert!(later > restart_lsn);
        slots::advance(&client, &durable, later).await.unwrap();
        let advanced = slots::state(&client, &durable).await.unwrap().unwrap();
        assert!(advanced.restart_lsn.unwrap() > restart_lsn);

        slots::drop_if_exists(&client, &work).await.unwrap();
        slots::drop_if_exists(&client, &durable).await.unwrap();
        slots::drop_if_exists(&client, &durable).await.unwrap();
        assert_eq!(slots::state(&client, &durable).await.unwrap(), None);
        assert_eq!(slots::state(&client, &work).await.unwrap(), None);
    }

    #[tokio::test]
    async fn waldump_finds_last_commit_in_real_wal() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            let facts = preflight(&cfg).await.unwrap();
            let client = connection::connect(&cfg).await.unwrap();
            let slot = durable_slot(GENERATED_ID);
            slots::create_durable(&client, &slot).await.unwrap();

            client
                .batch_execute("CREATE TABLE marks (id int); INSERT INTO marks VALUES (1)")
                .await
                .unwrap();
            client.batch_execute("CREATE TABLE marks_ddl (id int)").await.unwrap();
            let noted_at = Utc::now();
            switch_lsn(&client).await;
            client.batch_execute("INSERT INTO marks VALUES (2)").await.unwrap();
            let end_lsn = crate::domain::postgres::cluster::pitr::position::parse_lsn(
                &client
                    .query_one("SELECT pg_current_wal_lsn()::text", &[])
                    .await
                    .unwrap()
                    .get::<_, String>(0),
            )
            .unwrap();

            let spool = TempDir::new().unwrap();
            let bin_dir = select_pg_path(&tag);
            let receive = Command::new(bin_dir.join("pg_receivewal"))
                .args(["-w", "--no-loop", "-D"])
                .arg(spool.path())
                .arg(format!("--slot={slot}"))
                .arg(format!(
                    "--endpos={}",
                    crate::domain::postgres::cluster::pitr::position::format_lsn(end_lsn)
                ))
                .args(["-h", &cfg.host, "-p", &cfg.port.to_string(), "-U", &cfg.username])
                .env("PGPASSWORD", &cfg.password)
                .output()
                .unwrap();
            assert!(
                receive.status.success(),
                "{}",
                String::from_utf8_lossy(&receive.stderr)
            );

            let segments = complete_segments(spool.path(), facts.segment_size).unwrap();
            let run = contiguous_run(&segments, None, facts.segment_size);
            assert!(!run.is_empty());
            let commit = last_commit(&bin_dir, &run).await.unwrap().unwrap();
            let drift = (commit - noted_at).num_milliseconds().abs();
            assert!(drift < 1000, "commit {commit} noted {noted_at}");
        }
    }

    mod stream {
        use super::{execute, switch_lsn};
        use crate::core::context::Context;
        use crate::domain::postgres::cluster::pitr::checks::preflight;
        use crate::domain::postgres::cluster::pitr::position::lineage;
        use crate::domain::postgres::cluster::pitr::spool::{complete_segments, total_bytes};
        use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot, SlotState};
        use crate::domain::postgres::connection;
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
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use testcontainers::ContainerAsync;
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
            cursor: Option<(u64, String, Value)>,
            declares: Vec<Value>,
            accepted: Vec<Value>,
            conflicts: usize,
            hold_finish: bool,
            declare_delay: Duration,
        }

        fn position_of(body: &Value, field: &str) -> u64 {
            body[field].as_str().unwrap().parse().unwrap()
        }

        fn cursor_json(cursor: &Option<(u64, String, Value)>) -> Value {
            cursor.as_ref().map_or(Value::Null, |(position, lineage, covered_until)| {
                json!({"position": position.to_string(), "lineage": lineage, "coveredUntil": covered_until})
            })
        }

        impl Ledger {
            fn declare(&mut self, body: Value) -> ResponseTemplate {
                let start = position_of(&body, "startPosition");
                let acceptable = match &self.cursor {
                    None => true,
                    Some((cursor, lineage, _)) => {
                        body["lineage"] != lineage.as_str()
                            || start == *cursor
                            || (start > *cursor && body["gap"] == true)
                    }
                };
                if !acceptable {
                    self.conflicts += 1;
                    return ResponseTemplate::new(409)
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
                self.ledger.lock().unwrap().cursor.as_ref().map(|(position, lineage, covered_until)| {
                    LogCursor {
                        position: position.to_string(),
                        lineage: lineage.clone(),
                        covered_until: serde_json::from_value(covered_until.clone()).unwrap(),
                    }
                })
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
                    .is_some_and(|(position, _, _)| *position >= lsn)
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
                let cursor = source.ledger.lock().unwrap().cursor.clone().map(|(position, _, _)| position);
                source.durable_restart().await == cursor
            })
            .await;
            running.stop().await;

            let declares = source.declares();
            assert!(declares.len() >= 2);
            assert_contiguous(&declares);
            assert!(declares.iter().all(|archive| !archive["lastCommitAt"].is_null()), "{declares:#?}");
            assert!(declares.iter().all(|archive| archive["gap"] == false));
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

        #[tokio::test]
        async fn accepted_before_crash_advances_slot_first() {
            let source = source().await;
            let facts = preflight(&source.cfg).await.unwrap();
            let lineage = lineage(facts.system_identifier, facts.timeline);
            let client = connection::connect(&source.cfg).await.unwrap();
            slots::create_durable(&client, &durable_slot(&source.cfg.generated_id))
                .await
                .unwrap();
            source.write(100).await;
            let accepted_end = switch_lsn(&client).await.div_ceil(SEGMENT_SIZE) * SEGMENT_SIZE;
            source.write(100).await;
            assert!(source.durable_restart().await.unwrap() < accepted_end);
            source.ledger.lock().unwrap().cursor = Some((accepted_end, lineage.clone(), Value::Null));

            let running = start(
                &source,
                &source.cfg,
                Some(LogCursor { position: accepted_end.to_string(), lineage, covered_until: None }),
                ShipLimits::default(),
            );
            eventually("the receiver", 30, async || source.receiving().await).await;
            assert_eq!(source.durable_restart().await, Some(accepted_end));
            tokio::time::sleep(Duration::from_secs(2)).await;
            let spooled = complete_segments(&spool_of(&source.cfg), SEGMENT_SIZE).unwrap();
            assert!(spooled.iter().all(|segment| segment.start >= accepted_end), "{spooled:#?}");

            eventually("an accepted archive", 60, async || source.accepted().len() == 1).await;
            running.stop().await;
            let accepted = source.accepted();
            assert_eq!(position_of(&accepted[0], "startPosition"), accepted_end);
            assert_eq!(accepted[0]["gap"], false);
            assert_eq!(source.declares().len(), 1);
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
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
        async fn second_stream_on_same_source_reports_broken() {
            let source = source().await;
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut first = LogStreamService::new(source.ctx.clone());
            first.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the first receiver", 30, async || source.receiving().await).await;

            let mut second = LogStreamService::new(source.ctx.clone());
            second.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the second stream broken", 30, async || {
                second.reports()[&source.cfg.generated_id].state == LogStreamState::Broken
            })
            .await;
            let report = second.reports()[&source.cfg.generated_id].clone();
            assert!(report.error.as_deref().unwrap_or_default().contains("active"), "{report:?}");

            source.write(100).await;
            eventually("the first stream shipping", 60, async || source.accepted().len() == 1).await;
            assert_eq!(first.reports()[&source.cfg.generated_id].state, LogStreamState::Streaming);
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
    }
}

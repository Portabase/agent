use super::ship::{self, ShipOutcome};
use super::{ShipLimits, spool_dir};
use crate::core::context::Context;
use crate::domain::postgres::cluster::pitr::checks::{RequirementError, StreamFacts, preflight};
use crate::domain::postgres::cluster::pitr::position::{format_lsn, lineage, parse_lsn};
use crate::domain::postgres::cluster::pitr::reconcile::decide;
use crate::domain::postgres::cluster::pitr::spool::{list_complete, total_bytes};
use crate::domain::postgres::cluster::pitr::{
    CursorFacts, Reconciliation, durable_slot, slots, work_slot,
};
use crate::domain::postgres::connection::{connect, select_pg_path};
use crate::domain::postgres::tls::libpq_env;
use crate::services::api::models::agent::log_stream::{
    LogCursor, LogGap, LogStreamReport, LogStreamState,
};
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::config::{DatabaseConfig, log_ship_seconds};
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Utc};
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep};
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const MIN_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(250);
const UNACKNOWLEDGED_INTERVALS: u32 = 3;
const WORK_SLOT_ATTEMPTS: u32 = 10;
const WORK_SLOT_RETRY_DELAY: Duration = Duration::from_millis(500);

struct StreamState {
    cursor: Option<CursorFacts>,
    gap: bool,
    covered_until: Option<DateTime<Utc>>,
    healthy_at: Instant,
    refused: Option<String>,
}

enum Interruption {
    Setup(anyhow::Error),
    Receiver(anyhow::Error),
    Ship(anyhow::Error),
    Rejected(Option<LogCursor>),
}

struct Receiver {
    child: Child,
    last_line: Arc<Mutex<String>>,
}

impl Receiver {
    fn start(cfg: &DatabaseConfig, facts: &StreamFacts, spool: &Path) -> Result<Self> {
        let program = select_pg_path(&facts.major.to_string()).join("pg_receivewal");
        let mut command = Command::new(&program);
        #[cfg(target_os = "linux")]
        die_with_parent(command.as_std_mut());
        let mut child = command
            .arg("-D")
            .arg(spool)
            .arg(format!("--slot={}", work_slot(&cfg.generated_id)))
            .args([
                "-h",
                &cfg.host,
                "-p",
                &cfg.port.to_string(),
                "-U",
                &cfg.username,
            ])
            .args(["-w", "-n", "-v"])
            .env("PGPASSWORD", &cfg.password)
            .envs(libpq_env(cfg))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Cannot run {}", program.display()))?;
        let last_line = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let last_line = last_line.clone();
            let generated_id = cfg.generated_id.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!("pg_receivewal ({generated_id}): {line}");
                    if let Ok(mut last) = last_line.lock() {
                        *last = line;
                    }
                }
            });
        }
        Ok(Self { child, last_line })
    }

    fn exited(&mut self) -> Option<anyhow::Error> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => {
                let last_line = self
                    .last_line
                    .lock()
                    .map(|line| line.clone())
                    .unwrap_or_default();
                Some(anyhow!("pg_receivewal exited ({status}): {last_line}"))
            }
            Err(error) => Some(error.into()),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn die_with_parent(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    }
}

fn cursor_facts(cursor: LogCursor) -> Option<CursorFacts> {
    Some(CursorFacts {
        position: cursor.position.parse().ok()?,
        lineage: cursor.lineage,
        tail_hash: cursor.tail_hash,
    })
}

fn slot_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            == Some(&SqlState::OBJECT_IN_USE)
    })
}

fn update(report: &Mutex<LogStreamReport>, change: impl FnOnce(&mut LogStreamReport)) {
    if let Ok(mut report) = report.lock() {
        change(&mut report);
    }
}

pub fn rejection_state(current: LogStreamState) -> Option<LogStreamState> {
    (current != LogStreamState::Broken).then_some(LogStreamState::Stalled)
}

pub fn record_failure(
    report: &Mutex<LogStreamReport>,
    generated_id: &str,
    error: anyhow::Error,
    state: Option<LogStreamState>,
) {
    let message = format!("{error:#}");
    warn!("Log stream {generated_id}: {message}");
    update(report, |report| {
        let next = state.unwrap_or(report.state);
        if report.state != LogStreamState::Broken || next != LogStreamState::Broken {
            report.error = Some(message);
        }
        report.state = next;
    });
}

pub async fn run(
    ctx: Arc<Context>,
    cfg: DatabaseConfig,
    cursor: Option<LogCursor>,
    storages: Vec<DatabaseStorage>,
    encrypt: bool,
    limits: ShipLimits,
    report: Arc<Mutex<LogStreamReport>>,
    cancel: CancellationToken,
) {
    let interval = Duration::from_secs(log_ship_seconds(&cfg));
    let mut stream = StreamState {
        covered_until: cursor.as_ref().and_then(|cursor| cursor.covered_until),
        cursor: cursor.and_then(cursor_facts),
        gap: false,
        healthy_at: Instant::now(),
        refused: None,
    };
    let mut backoff = MIN_BACKOFF;
    loop {
        let healthy_before = stream.healthy_at;
        let interruption = tokio::select! {
            _ = cancel.cancelled() => return,
            interruption = cycle(&ctx, &cfg, &storages, encrypt, limits, interval, &mut stream, &report) => interruption,
        };
        let unacknowledged = stream.healthy_at.elapsed() > interval * UNACKNOWLEDGED_INTERVALS;
        match interruption {
            Interruption::Rejected(cursor) => {
                info!(
                    "Log stream {}: the dashboard holds another cursor, restarting",
                    cfg.generated_id
                );
                if unacknowledged {
                    let current = report
                        .lock()
                        .map(|report| report.state)
                        .unwrap_or(LogStreamState::Stalled);
                    record_failure(
                        &report,
                        &cfg.generated_id,
                        anyhow!(
                            "The dashboard keeps rejecting the archives: it holds another position"
                        ),
                        rejection_state(current),
                    );
                }
                stream.covered_until = cursor.as_ref().and_then(|cursor| cursor.covered_until);
                stream.cursor = cursor.and_then(cursor_facts);
                stream.gap = false;
            }
            Interruption::Setup(error) => {
                let state = (error.is::<RequirementError>() || unacknowledged)
                    .then_some(LogStreamState::Broken);
                record_failure(&report, &cfg.generated_id, error, state)
            }
            Interruption::Receiver(error) => record_failure(
                &report,
                &cfg.generated_id,
                error,
                unacknowledged.then_some(LogStreamState::Broken),
            ),
            Interruption::Ship(error) => record_failure(
                &report,
                &cfg.generated_id,
                error,
                unacknowledged.then_some(LogStreamState::Stalled),
            ),
        }
        if stream.healthy_at > healthy_before {
            backoff = MIN_BACKOFF;
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn cycle(
    ctx: &Arc<Context>,
    cfg: &DatabaseConfig,
    storages: &[DatabaseStorage],
    encrypt: bool,
    limits: ShipLimits,
    interval: Duration,
    stream: &mut StreamState,
    report: &Mutex<LogStreamReport>,
) -> Interruption {
    let spool = spool_dir(&cfg.generated_id);
    let (facts, receiver, client, mut unverified_tail) =
        match prepare(cfg, &spool, stream, report).await {
            Ok(prepared) => prepared,
            Err(error) => return Interruption::Setup(error),
        };
    let mut receiver = Some(receiver);
    let mut client = Some(client);
    let mut last_ship = Instant::now();
    loop {
        sleep(POLL).await;
        let complete = match supervise(&mut receiver, cfg, &facts, &spool, limits).await {
            Ok(complete) => complete,
            Err(error) => return Interruption::Receiver(error),
        };
        if last_ship.elapsed() < interval && complete < limits.ship_bytes {
            continue;
        }
        last_ship = Instant::now();
        if let Some(cursor) = &unverified_tail {
            match ship::verify_tail(cfg, &facts, &spool, &mut client, cursor).await {
                Ok(true) => unverified_tail = None,
                Ok(false) => continue,
                Err(error) if error.is::<RequirementError>() => {
                    stream.refused = Some(error.to_string());
                    return Interruption::Setup(error);
                }
                Err(error) => return Interruption::Ship(error),
            }
        }
        let (outcome, receiver_error) = {
            let shipping = ship::once(
                ctx,
                cfg,
                &facts,
                &spool,
                &mut client,
                &mut stream.cursor,
                &mut stream.gap,
                &mut stream.covered_until,
                storages,
                encrypt,
                receiver.is_none(),
            );
            tokio::pin!(shipping);
            let mut receiver_error = None;
            let outcome = loop {
                tokio::select! {
                    outcome = &mut shipping => break outcome,
                    _ = sleep(POLL), if receiver_error.is_none() => {
                        receiver_error = supervise(&mut receiver, cfg, &facts, &spool, limits).await.err();
                    }
                }
            };
            (outcome, receiver_error)
        };
        refresh_health(cfg, &facts, &spool, &mut client, stream, report).await;
        let healthy = match outcome {
            Ok(ShipOutcome::Rejected(cursor)) => return Interruption::Rejected(cursor),
            Ok(ShipOutcome::Accepted { end }) => {
                update(report, |report| {
                    report.position = Some(end.to_string());
                    report.gap = None;
                });
                true
            }
            _ if receiver_error.is_some() => false,
            Ok(ShipOutcome::Nothing) => true,
            Ok(ShipOutcome::Waiting) => {
                if stream.healthy_at.elapsed() > interval * UNACKNOWLEDGED_INTERVALS {
                    update(report, |report| {
                        report.state = LogStreamState::Stalled;
                        report.error = Some(
                            "The next archive holds no commit and its switched segment has not arrived yet; waiting to date it".to_string(),
                        );
                    });
                }
                false
            }
            Err(error) => return Interruption::Ship(error),
        };
        if healthy {
            stream.healthy_at = Instant::now();
            update(report, |report| {
                report.state = LogStreamState::Streaming;
                report.error = None;
            });
        }
        if let Some(error) = receiver_error {
            return Interruption::Receiver(error);
        }
    }
}

async fn refresh_health(
    cfg: &DatabaseConfig,
    facts: &StreamFacts,
    spool: &Path,
    client: &mut Option<Client>,
    stream: &StreamState,
    report: &Mutex<LogStreamReport>,
) {
    let shipped_until = stream.cursor.as_ref().map(|cursor| cursor.position);
    match ship::source_health(cfg, facts, spool, client, shipped_until).await {
        Ok(health) => update(report, |report| report.health = Some(health)),
        Err(error) => warn!(
            "Log stream {}: could not read the source health: {error:#}",
            cfg.generated_id
        ),
    }
}

async fn prepare(
    cfg: &DatabaseConfig,
    spool: &Path,
    stream: &mut StreamState,
    report: &Mutex<LogStreamReport>,
) -> Result<(StreamFacts, Receiver, Client, Option<CursorFacts>)> {
    if let Some(refusal) = &stream.refused {
        return Err(RequirementError(refusal.clone()).into());
    }
    let facts = preflight(cfg).await?;
    let lineage = lineage(facts.system_identifier, facts.timeline);
    let client = connect(cfg).await?;
    let durable = durable_slot(&cfg.generated_id);
    if let Some(cursor) = stream
        .cursor
        .as_ref()
        .filter(|cursor| cursor.lineage == lineage)
    {
        let flush = parse_lsn(
            &client
                .query_one("SELECT pg_current_wal_flush_lsn()::text", &[])
                .await?
                .try_get::<_, String>(0)?,
        )?;
        if cursor.position > flush {
            return Err(RequirementError(format!(
                "The server's WAL ({}) is behind the archived position ({}): the source was restored or rolled back. Turn point-in-time recovery off and on again, then take a new full backup.",
                format_lsn(flush),
                format_lsn(cursor.position)
            ))
            .into());
        }
    }
    let slot = slots::state(&client, &durable).await?;
    let mut unverified_tail = None;
    match decide(stream.cursor.as_ref(), slot.as_ref(), &lineage) {
        Reconciliation::CreateFresh => {
            slots::drop_if_exists(&client, &durable).await?;
            slots::create_durable(&client, &durable).await?;
        }
        Reconciliation::Resume => {}
        Reconciliation::AdvanceDurable(position) => {
            info!(
                "Log stream {}: advancing {durable} to the accepted cursor {position}",
                cfg.generated_id
            );
            slots::advance(&client, &durable, position).await?;
        }
        Reconciliation::VerifyTail(position) => {
            info!(
                "Log stream {}: {durable} is behind the accepted cursor {position}, comparing the server's WAL with the archive first",
                cfg.generated_id
            );
            unverified_tail = stream.cursor.clone();
        }
        Reconciliation::Gap { from, recreate } => {
            let restart_lsn = match slot.and_then(|slot| slot.restart_lsn) {
                Some(restart_lsn) if !recreate => restart_lsn,
                _ => {
                    slots::drop_if_exists(&client, &durable).await?;
                    slots::create_durable(&client, &durable).await?
                }
            };
            if restart_lsn <= from {
                unverified_tail = stream
                    .cursor
                    .clone()
                    .filter(|cursor| restart_lsn < from && cursor.tail_hash.is_some());
                if unverified_tail.is_none() {
                    slots::advance(&client, &durable, from).await?;
                }
            } else {
                warn!(
                    "Log stream {}: WAL between {from} and {restart_lsn} is gone",
                    cfg.generated_id
                );
                stream.gap = true;
                stream.covered_until = None;
                update(report, |report| {
                    report.gap = Some(LogGap {
                        from: from.to_string(),
                        to: restart_lsn.to_string(),
                    })
                });
            }
        }
        Reconciliation::NewLineage => {
            info!(
                "Log stream {}: the server is on the new lineage {lineage}",
                cfg.generated_id
            );
            slots::drop_if_exists(&client, &durable).await?;
            slots::create_durable(&client, &durable).await?;
            stream.cursor = None;
            stream.gap = false;
            stream.covered_until = None;
        }
    }
    copy_work_slot(&client, &durable, &work_slot(&cfg.generated_id)).await?;
    empty_spool(spool).await?;
    let receiver = Receiver::start(cfg, &facts, spool)?;
    update(report, |report| {
        report.lineage = Some(lineage);
        report.position = stream
            .cursor
            .as_ref()
            .map(|cursor| cursor.position.to_string());
        if report.state == LogStreamState::Starting {
            report.state = LogStreamState::Streaming;
        }
    });
    Ok((facts, receiver, client, unverified_tail))
}

async fn copy_work_slot(client: &Client, durable: &str, work: &str) -> Result<()> {
    let mut attempt = 1;
    loop {
        match slots::recopy_work(client, durable, work).await {
            Err(error) if slot_in_use(&error) && attempt < WORK_SLOT_ATTEMPTS => {
                attempt += 1;
                sleep(WORK_SLOT_RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

async fn empty_spool(spool: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(spool).await {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("Cannot empty {}", spool.display()));
        }
        _ => {}
    }
    tokio::fs::create_dir_all(spool)
        .await
        .with_context(|| format!("Cannot create {}", spool.display()))
}

async fn supervise(
    receiver: &mut Option<Receiver>,
    cfg: &DatabaseConfig,
    facts: &StreamFacts,
    spool: &Path,
    limits: ShipLimits,
) -> Result<u64> {
    if let Some(error) = receiver.as_mut().and_then(Receiver::exited) {
        *receiver = None;
        return Err(error);
    }
    let complete = total_bytes(&list_complete(spool, facts.segment_size).await?);
    let over_limit = complete > limits.pause_bytes;
    if receiver.is_some() && over_limit {
        info!(
            "Log stream {}: pausing pg_receivewal, {complete} bytes of segments wait in the spool",
            cfg.generated_id
        );
        *receiver = None;
    } else if receiver.is_none() && !over_limit {
        info!("Log stream {}: resuming pg_receivewal", cfg.generated_id);
        discard_partial_segments(spool).await?;
        *receiver = Some(Receiver::start(cfg, facts, spool)?);
    }
    Ok(complete)
}

async fn discard_partial_segments(spool: &Path) -> Result<()> {
    let mut entries = tokio::fs::read_dir(spool).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "partial")
        {
            tokio::fs::remove_file(&path).await?;
        }
    }
    Ok(())
}

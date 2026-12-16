pub mod ship;
pub mod stream;

use crate::core::context::Context;
use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot};
use crate::domain::postgres::connection::connect;
use crate::services::api::models::agent::log_stream::{
    LogCursor, LogStreamAction, LogStreamReport, LogStreamState,
};
use crate::services::api::models::agent::status::DatabaseStatus;
use crate::services::config::{DatabaseConfig, DatabasesConfig, pitr_enabled};
use crate::settings::CONFIG;
use anyhow::anyhow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const GIB: u64 = 1024 * 1024 * 1024;
const DROP_ATTEMPTS: u32 = 20;
const DROP_RETRY_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy)]
pub struct ShipLimits {
    pub ship_bytes: u64,
    pub pause_bytes: u64,
}

impl Default for ShipLimits {
    fn default() -> Self {
        Self {
            ship_bytes: GIB,
            pause_bytes: 4 * GIB,
        }
    }
}

pub(crate) fn spool_dir(generated_id: &str) -> PathBuf {
    PathBuf::from(&CONFIG.data_path)
        .join("log-spool")
        .join(generated_id)
}

struct StreamTask {
    cfg: DatabaseConfig,
    storage_ids: BTreeSet<String>,
    encrypt: bool,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
    report: Arc<Mutex<LogStreamReport>>,
}

struct DropJob {
    cfg: Option<DatabaseConfig>,
    handle: JoinHandle<()>,
    report: Arc<Mutex<LogStreamReport>>,
}

pub struct LogStreamService {
    ctx: Arc<Context>,
    tasks: HashMap<String, StreamTask>,
    stopped: HashMap<String, LogStreamReport>,
    finishing: HashMap<String, JoinHandle<()>>,
    drops: HashMap<String, DropJob>,
}

impl LogStreamService {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self {
            ctx,
            tasks: HashMap::new(),
            stopped: HashMap::new(),
            finishing: HashMap::new(),
            drops: HashMap::new(),
        }
    }

    pub fn reconcile(&mut self, statuses: &[DatabaseStatus], configs: &DatabasesConfig) {
        let mut present = HashSet::new();
        for status in statuses {
            let generated_id = status.generated_id.as_str();
            present.insert(generated_id);
            let cfg = configs
                .databases
                .iter()
                .find(|cfg| cfg.generated_id == generated_id);
            match (status.data.log_stream.as_ref(), cfg) {
                (Some(info), Some(cfg))
                    if info.action == LogStreamAction::Stream && pitr_enabled(cfg) =>
                {
                    self.stream(cfg, status, info.cursor.clone())
                }
                (Some(info), cfg) if info.action == LogStreamAction::Drop => {
                    self.drop_stream(generated_id, cfg.cloned())
                }
                (Some(_), _) => self.stop(generated_id, true),
                (None, _) => self.stop(generated_id, false),
            }
        }
        let absent: Vec<String> = self
            .tasks
            .keys()
            .chain(self.stopped.keys())
            .chain(self.drops.keys())
            .filter(|generated_id| !present.contains(generated_id.as_str()))
            .cloned()
            .collect();
        for generated_id in absent {
            self.forget(generated_id);
        }
    }

    pub fn reports(&self) -> HashMap<String, LogStreamReport> {
        self.tasks
            .iter()
            .map(|(generated_id, task)| (generated_id.clone(), snapshot(&task.report)))
            .chain(
                self.stopped
                    .iter()
                    .map(|(generated_id, report)| (generated_id.clone(), report.clone())),
            )
            .chain(
                self.drops
                    .iter()
                    .map(|(generated_id, job)| (generated_id.clone(), snapshot(&job.report))),
            )
            .collect()
    }

    fn stream(&mut self, cfg: &DatabaseConfig, status: &DatabaseStatus, cursor: Option<LogCursor>) {
        let storage_ids: BTreeSet<String> = status
            .storages
            .iter()
            .map(|storage| storage.id.clone())
            .collect();
        if let Some(task) = self.tasks.get(&cfg.generated_id)
            && (DatabaseConfig {
                name: cfg.name.clone(),
                ..task.cfg.clone()
            }) == *cfg
            && task.storage_ids == storage_ids
            && task.encrypt == status.encrypt
            && !task.handle.is_finished()
        {
            return;
        }
        let previous_report = self
            .tasks
            .get(&cfg.generated_id)
            .map(|task| snapshot(&task.report));
        self.stop(&cfg.generated_id, false);
        let cursor = later_cursor(cursor, previous_report);
        let previous = self.finishing.remove(&cfg.generated_id);

        info!("Starting the log stream of {}", cfg.generated_id);
        let report = Arc::new(Mutex::new(LogStreamReport {
            state: LogStreamState::Starting,
            position: cursor.as_ref().map(|cursor| cursor.position.clone()),
            lineage: cursor.as_ref().map(|cursor| cursor.lineage.clone()),
            error: None,
            gap: None,
            health: None,
        }));
        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let ctx = self.ctx.clone();
            let cfg = cfg.clone();
            let storages = status.storages.clone();
            let encrypt = status.encrypt;
            let report = report.clone();
            let cancel = cancel.clone();
            async move {
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                stream::run(
                    ctx,
                    cfg,
                    cursor,
                    storages,
                    encrypt,
                    ShipLimits::default(),
                    report,
                    cancel,
                )
                .await;
            }
        });
        self.tasks.insert(
            cfg.generated_id.clone(),
            StreamTask {
                cfg: cfg.clone(),
                storage_ids,
                encrypt: status.encrypt,
                cancel,
                handle,
                report,
            },
        );
    }

    fn cancel_task(&mut self, generated_id: &str) -> Option<LogStreamReport> {
        let task = self.tasks.remove(generated_id)?;
        info!("Stopping the log stream of {generated_id}");
        task.cancel.cancel();
        self.finishing.insert(
            generated_id.to_string(),
            remove_spool_after(Some(task.handle), generated_id),
        );
        Some(snapshot(&task.report))
    }

    fn stop(&mut self, generated_id: &str, keep_report: bool) {
        let last_report = self.cancel_task(generated_id);
        if let Some(job) = self.drops.remove(generated_id) {
            self.finishing.insert(generated_id.to_string(), job.handle);
        }
        if !keep_report {
            self.stopped.remove(generated_id);
            return;
        }
        let report = last_report
            .or_else(|| self.stopped.remove(generated_id))
            .unwrap_or(LogStreamReport {
                state: LogStreamState::Stopped,
                position: None,
                lineage: None,
                error: None,
                gap: None,
                health: None,
            });
        self.stopped.insert(
            generated_id.to_string(),
            LogStreamReport {
                state: LogStreamState::Stopped,
                health: None,
                ..report
            },
        );
    }

    fn forget(&mut self, generated_id: String) {
        self.stop(&generated_id, false);
        warn!(
            "The source {generated_id} is no longer in the dashboard's answer: its log stream stopped; drop the replication slots {} and {} on its server if they remain",
            durable_slot(&generated_id),
            work_slot(&generated_id)
        );
        let previous = self.finishing.remove(&generated_id);
        let cleanup = remove_spool_after(previous, &generated_id);
        self.finishing.insert(generated_id, cleanup);
    }

    fn drop_stream(&mut self, generated_id: &str, cfg: Option<DatabaseConfig>) {
        if let Some(job) = self.drops.get(generated_id)
            && (!job.handle.is_finished() || snapshot(&job.report).state == LogStreamState::Stopped)
        {
            return;
        }
        let previous_job = self.drops.remove(generated_id);
        let cfg = cfg
            .or_else(|| previous_job.as_ref().and_then(|job| job.cfg.clone()))
            .or_else(|| self.tasks.get(generated_id).map(|task| task.cfg.clone()));
        let previous_report = previous_job.map(|job| snapshot(&job.report));
        let last_error = previous_report
            .as_ref()
            .and_then(|report| report.error.clone());
        let last_report = self
            .cancel_task(generated_id)
            .or_else(|| self.stopped.remove(generated_id))
            .or(previous_report);
        self.stopped.remove(generated_id);
        let previous = self.finishing.remove(generated_id);
        let report = Arc::new(Mutex::new(LogStreamReport {
            state: LogStreamState::Stalled,
            position: last_report
                .as_ref()
                .and_then(|report| report.position.clone()),
            lineage: last_report.and_then(|report| report.lineage),
            error: last_error,
            gap: None,
            health: None,
        }));
        let handle = tokio::spawn({
            let generated_id = generated_id.to_string();
            let report = report.clone();
            let cfg = cfg.clone();
            async move {
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                let dropped = drop_slots_and_spool(cfg.as_ref(), &generated_id).await;
                let mut report = match report.lock() {
                    Ok(report) => report,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match dropped {
                    Ok(()) => {
                        info!("Dropped the log stream of {generated_id}");
                        report.state = LogStreamState::Stopped;
                        report.error = None;
                    }
                    Err(error) => {
                        let message = format!("Cannot drop the replication slots: {error:#}");
                        warn!("Log stream {generated_id}: {message}");
                        report.error = Some(message);
                    }
                }
            }
        });
        self.drops.insert(
            generated_id.to_string(),
            DropJob {
                cfg,
                handle,
                report,
            },
        );
    }
}

pub(crate) fn later_cursor(
    ping: Option<LogCursor>,
    previous: Option<LogStreamReport>,
) -> Option<LogCursor> {
    let ping = ping?;
    let accepted = previous
        .filter(|report| report.lineage.as_deref() == Some(ping.lineage.as_str()))
        .and_then(|report| report.position?.parse::<u64>().ok())
        .filter(|position| {
            ping.position
                .parse::<u64>()
                .is_ok_and(|ping_position| *position > ping_position)
        });
    Some(match accepted {
        Some(position) => LogCursor {
            position: position.to_string(),
            tail_hash: None,
            ..ping
        },
        None => ping,
    })
}

fn remove_spool_after(previous: Option<JoinHandle<()>>, generated_id: &str) -> JoinHandle<()> {
    let spool = spool_dir(generated_id);
    tokio::spawn(async move {
        if let Some(previous) = previous {
            let _ = previous.await;
        }
        if let Err(error) = tokio::fs::remove_dir_all(&spool).await
            && error.kind() != ErrorKind::NotFound
        {
            warn!("Cannot remove {}: {error}", spool.display());
        }
    })
}

fn snapshot(report: &Mutex<LogStreamReport>) -> LogStreamReport {
    match report.lock() {
        Ok(report) => report.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

async fn drop_slots_and_spool(
    cfg: Option<&DatabaseConfig>,
    generated_id: &str,
) -> anyhow::Result<()> {
    let cfg = cfg.ok_or_else(|| anyhow!("no connection settings for this source"))?;
    let client = connect(cfg).await?;
    for slot in [work_slot(generated_id), durable_slot(generated_id)] {
        let mut attempt = 1;
        while let Err(error) = slots::drop_if_exists(&client, &slot).await {
            if attempt == DROP_ATTEMPTS {
                return Err(error);
            }
            attempt += 1;
            tokio::time::sleep(DROP_RETRY_DELAY).await;
        }
    }
    match tokio::fs::remove_dir_all(spool_dir(generated_id)).await {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

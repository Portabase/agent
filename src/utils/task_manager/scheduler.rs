use crate::core::context::Context;
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::backup::BackupService;
use crate::services::config::ConfigService;
use crate::utils::common::BackupMethod;
use crate::utils::task_manager::cron::next_run_timestamp;
use crate::utils::task_manager::models::PeriodicTask;
use crate::utils::task_manager::tasks::SCHEDULE_KEY;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use serde_json::Value;
use std::sync::Arc;
use tracing::error;
use tracing::info;

pub async fn scheduler_loop(mut conn: MultiplexedConnection, ctx: Arc<Context>) {
    loop {
        if !ctx.status_received() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            continue;
        }
        let now = chrono::Local::now().timestamp();

        let due: Vec<String> = match conn.zrangebyscore(SCHEDULE_KEY, 0, now).await {
            Ok(due) => due,
            Err(e) => {
                error!("Failed to fetch due tasks from {}: {:?}", SCHEDULE_KEY, e);
                Vec::new()
            }
        };
        for key in due {
            let raw: Option<String> = match conn.hget(&key, "data").await {
                Ok(raw) => raw,
                Err(e) => {
                    error!("Failed to load task data for key={}: {:?}", key, e);
                    continue;
                }
            };
            let parsed = raw
                .ok_or_else(|| "task data missing".to_string())
                .and_then(|raw| {
                    serde_json::from_str::<PeriodicTask>(&raw).map_err(|e| e.to_string())
                });
            let task = match parsed {
                Ok(task) => task,
                Err(e) => {
                    error!("Dropping unreadable task key={}: {}", key, e);
                    let mut pipe = redis::pipe();
                    pipe.atomic().zrem(SCHEDULE_KEY, &key).del(&key);
                    if let Err(e) = pipe.query_async::<()>(&mut conn).await {
                        error!("Failed to remove unreadable task key={}: {:?}", key, e);
                    }
                    continue;
                }
            };

            if !task.enabled {
                continue;
            }
            let task_clone = task.clone();
            let mut conn_clone = conn.clone();
            let task_ctx = ctx.clone();

            tokio::spawn(async move {
                // Never log metadata: it carries decrypted storage channels (secrets).
                info!("Executing task={} args={:?}", task_clone.task, task_clone.args);
                if let Err(e) = execute_task(
                    task_ctx,
                    task_clone.task.as_str(),
                    task_clone.args,
                    task_clone.metadata,
                )
                .await
                {
                    error!(
                        "An error occurred while executing task={} : {:?}",
                        task_clone.task, e
                    );
                }
                match next_run_timestamp(&task_clone.cron) {
                    Some(next_ts) => {
                        let result: redis::RedisResult<()> =
                            conn_clone.zadd(SCHEDULE_KEY, &key, next_ts).await;
                        if let Err(e) = result {
                            error!(
                                "Failed to reschedule task={} key={}: {:?}",
                                task_clone.task, key, e
                            );
                        }
                    }
                    None => {
                        error!(
                            "Invalid cron expression for task={}: {}",
                            task_clone.task, task_clone.cron
                        );
                    }
                }
            });
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Local config merged with the dashboard-pushed sources, as the agent loop sees them.
fn merged_config(ctx: &Arc<Context>) -> crate::services::config::DatabasesConfig {
    let local = ConfigService::new(ctx.clone()).load_optional(None);
    let cache_path = std::path::PathBuf::from(&crate::settings::CONFIG.data_path).join("dashboard_databases.json");
    let dashboard = crate::services::dashboard_config::load_cache(&cache_path);
    crate::services::dashboard_config::merge(&local.databases, &dashboard)
}

pub async fn execute_task(
    ctx: Arc<Context>,
    task: &str,
    args: Vec<String>,
    metadata: Option<Value>,
) -> Result<(), anyhow::Error> {
    match task {
        "tasks.database.periodic_backup" => {
            let generated_id = args
                .first()
                .ok_or_else(|| anyhow::anyhow!("Missing generated_id argument"))?;
            let dbms = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Missing dbms argument"))?;
            info!("{} | {}", generated_id, dbms);

            let backup_service = BackupService::new(ctx.clone());

            let config = merged_config(&ctx);

            let metadata_obj = metadata
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("Metadata missing"))?;

            let storages_value: &Value = metadata_obj
                .get("storages")
                .ok_or_else(|| anyhow::anyhow!("storages key missing"))?;

            let encrypt_value: &Value = metadata_obj
                .get("encrypt")
                .ok_or_else(|| anyhow::anyhow!("encrypt key missing"))?;

            let storages: Vec<DatabaseStorage> = serde_json::from_value(storages_value.clone())?;
            let encrypt: bool = serde_json::from_value(encrypt_value.clone())?;
            // Tasks stored before P2 have no engine: archive.
            let engine = metadata_obj.get("engine").and_then(Value::as_str).unwrap_or("archive");

            backup_service
                .dispatch(
                    generated_id,
                    &config,
                    BackupMethod::Automatic,
                    &storages,
                    encrypt,
                    engine,
                )
                .await;

            Ok(())
        }

        _ => {
            anyhow::bail!("Unknown task: {}", task)
        }
    }
}

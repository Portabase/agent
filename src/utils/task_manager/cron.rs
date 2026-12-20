use crate::utils::task_manager::models;
use crate::utils::task_manager::tasks::{remove_task, upsert_task};
use crate::utils::text::normalize_cron;
use chrono::{DateTime, Local, TimeZone};
use cron::Schedule;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use serde_json::Value;
use std::str::FromStr;
use tracing::debug;
use tracing::info;

pub fn next_run_timestamp(expr: &str) -> Option<i64> {
    Some(next_run_after(expr, &Local::now())?.timestamp())
}

pub fn next_run_after<Tz: TimeZone>(expr: &str, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
    let schedule = Schedule::from_str(expr).ok()?;
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let is_restricted = |field: &str| field != "*" && field != "?";
    if fields.len() == 6 && is_restricted(fields[3]) && is_restricted(fields[5]) {
        let with_day_field = |index: usize| {
            let mut variant = fields.clone();
            variant[index] = "*";
            Schedule::from_str(&variant.join(" "))
                .ok()
                .and_then(|variant_schedule| variant_schedule.after(after).next())
        };
        return with_day_field(5).into_iter().chain(with_day_field(3)).min();
    }
    schedule.after(after).next()
}

pub async fn check_and_update_cron(
    conn: &mut MultiplexedConnection,
    cron_value: Option<String>,
    args: Vec<String>,
    task: &str,
    task_name: String,
    metadata: Option<Value>,
) {
    let redis_key = format!("redbeat:{}", task_name);

    let exists: bool = conn.exists(&redis_key).await.unwrap_or(false);

    match cron_value {
        None => {
            if exists {
                remove_task(conn, &task_name).await.unwrap_or_else(|e| {
                    tracing::error!("Failed to remove task {}: {:?}", task_name, e);
                });
                info!("Task {} removed", task_name);
            }
        }

        Some(cron) => {
            let raw_cron = cron;
            let cron = normalize_cron(&raw_cron);
            debug!("Task cron normalized: unix \"{}\" -> crate \"{}\"", raw_cron, cron);

            let stored: Option<models::PeriodicTask> = if exists {
                let raw: Option<String> = match conn.hget(&redis_key, "data").await {
                    Ok(raw) => raw,
                    Err(e) => {
                        tracing::error!("Failed to load task data for {}: {:?}", task_name, e);
                        return;
                    }
                };
                raw.and_then(|raw| {
                    serde_json::from_str(&raw)
                        .inspect_err(|e| {
                            tracing::error!("Failed to parse task data for {}: {:?}", task_name, e)
                        })
                        .ok()
                })
            } else {
                None
            };

            match stored {
                Some(stored) => {
                    let cron_changed = stored.cron != cron;
                    let args_changed = stored.args != args;
                    let metadata_changed = stored.metadata != metadata;

                    if cron_changed || args_changed || metadata_changed {
                        match upsert_task(conn, &task_name, task, &cron, args, metadata).await {
                            Ok(()) => info!(
                                "Task {} updated (cron: {}, args: {}, metadata: {})",
                                task_name, cron_changed, args_changed, metadata_changed
                            ),
                            Err(e) => {
                                tracing::error!("Failed to update task {}: {:?}", task_name, e)
                            }
                        }
                    }
                }
                None => match upsert_task(conn, &task_name, task, &cron, args, metadata).await {
                    Ok(()) => info!("Task {} created", task_name),
                    Err(e) => tracing::error!("Failed to create task {}: {:?}", task_name, e),
                },
            }
        }
    }
}

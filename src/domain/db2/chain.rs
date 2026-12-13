use super::backup::{ImageKind, take_image};
use super::instance::{Db2Instance, image_timestamp};
use crate::domain::postgres::cluster::physical::manifest;
use crate::services::api::models::agent::backup::ParentOffer;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct ChainManifest {
    pub timestamp: String,
    pub database: String,
    pub kind: String,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Full { reason: String },
    Delta { parent_backup_id: String },
}

pub(crate) struct ChainFacts {
    pub trackmod_enabled: bool,
    pub latest_backup_timestamp: Option<String>,
    pub latest_restore_timestamp: Option<String>,
    pub database: String,
}

pub(crate) struct ChainBackup {
    pub image: PathBuf,
    pub parent_backup_id: Option<String>,
    pub manifest: Vec<u8>,
}

fn full(reason: impl Into<String>) -> Decision {
    Decision::Full {
        reason: reason.into(),
    }
}

pub(crate) fn decide(
    offer: Option<&ParentOffer>,
    now: DateTime<Utc>,
    full_every_days: u32,
    facts: &ChainFacts,
) -> Decision {
    let Some(offer) = offer else {
        return full("no parent offered (first backup or chain reset by the dashboard)");
    };
    if !facts.trackmod_enabled {
        return full(
            "TRACKMOD is not YES on this database: run `db2 update db cfg for <database> using TRACKMOD YES` to get incremental backups",
        );
    }
    if !offer.scheduled_fulls
        && now - offer.chain_started_at >= Duration::days(i64::from(full_every_days))
    {
        return full(format!("chain is older than {full_every_days} day(s)"));
    }
    let parent = match manifest::decode(&offer.manifest).and_then(|raw| {
        serde_json::from_slice::<ChainManifest>(&raw)
            .context("manifest is not a Db2 chain manifest")
    }) {
        Ok(parent) => parent,
        Err(error) => return full(format!("parent manifest could not be read: {error:#}")),
    };
    if parent.database != facts.database {
        return full(format!(
            "the images are now named {} instead of {} (server or connection settings changed), so a new chain starts",
            facts.database, parent.database
        ));
    }
    if let Some(restore) = facts
        .latest_restore_timestamp
        .as_deref()
        .filter(|restore| *restore > parent.timestamp.as_str())
    {
        return full(format!(
            "the database was restored ({restore}) after the parent image ({}), so a new chain starts",
            parent.timestamp
        ));
    }
    if facts.latest_backup_timestamp.as_deref() != Some(parent.timestamp.as_str()) {
        return full(format!(
            "the latest Db2 backup ({}) is not the parent image ({}): a backup taken outside Portabase moved the incremental base",
            facts.latest_backup_timestamp.as_deref().unwrap_or("none"),
            parent.timestamp
        ));
    }
    Decision::Delta {
        parent_backup_id: offer.backup_id.clone(),
    }
}

pub(crate) fn trackmod_enabled(database_configuration: &str) -> bool {
    database_configuration
        .lines()
        .find(|line| line.contains("(TRACKMOD)"))
        .and_then(|line| line.rsplit('=').next())
        .is_some_and(|value| value.trim() == "YES")
}

fn history_timestamp(value: &str) -> Option<String> {
    (value.len() == 14 && value.chars().all(|character| character.is_ascii_digit()))
        .then(|| value.to_string())
}

pub(crate) fn history_timestamps(query_output: &str) -> (Option<String>, Option<String>) {
    let mut columns = query_output.split_whitespace();
    let latest_backup = columns.next().and_then(history_timestamp);
    let latest_restore = columns.next().and_then(history_timestamp);
    (latest_backup, latest_restore)
}

fn chain_facts(instance: &Db2Instance, logger: &JobLogger) -> Result<ChainFacts> {
    let database = instance.alias();
    let configuration = instance.run_db2_command_checked(
        &format!("{}db2 get db cfg for {database}", instance.attach_clause()),
        logger,
    )?;
    let history = instance.run_db2_command_checked(
        &format!(
            "db2 connect to {database}{} > /dev/null && db2 -x \"select max(case when operation = 'B' then start_time end), max(case when operation = 'R' then start_time end) from sysibmadm.db_history where sqlcode is null\"",
            instance.credentials_clause()
        ),
        logger,
    )?;
    let (latest_backup_timestamp, latest_restore_timestamp) = history_timestamps(&history);
    Ok(ChainFacts {
        trackmod_enabled: trackmod_enabled(&configuration),
        latest_backup_timestamp,
        latest_restore_timestamp,
        database: database.to_string(),
    })
}

pub async fn take(
    cfg: DatabaseConfig,
    offer: Option<ParentOffer>,
    full_every_days: u32,
    backup_dir: PathBuf,
    logger: Arc<JobLogger>,
) -> Result<ChainBackup> {
    tokio::task::spawn_blocking(move || -> Result<ChainBackup> {
        let instance = Db2Instance::new(&cfg)?;
        let facts = chain_facts(&instance, &logger)?;
        let decision = decide(offer.as_ref(), Utc::now(), full_every_days, &facts);
        let (kind, parent_backup_id) = match decision {
            Decision::Full { reason } => {
                logger.log("info", format!("Taking a full backup: {reason}"));
                (ImageKind::Full, None)
            }
            Decision::Delta { parent_backup_id } => {
                logger.log(
                    "info",
                    format!("Taking an incremental delta backup on {parent_backup_id}"),
                );
                (ImageKind::Delta, Some(parent_backup_id))
            }
        };
        let image = take_image(&cfg, &backup_dir, ".001", kind, &logger)?;
        let image_file_name = image
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let chain_manifest = ChainManifest {
            timestamp: image_timestamp(image_file_name)?.to_string(),
            database: instance.alias().to_string(),
            kind: kind.name().to_string(),
        };
        Ok(ChainBackup {
            image,
            parent_backup_id,
            manifest: serde_json::to_vec(&chain_manifest)?,
        })
    })
    .await?
}

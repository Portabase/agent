use super::logger::JobLogger;
use super::models::BackupResult;
use super::service::BackupService;
use crate::domain::db2::chain;
use crate::domain::postgres::cluster::physical::decision::{Decision, decide};
use crate::domain::postgres::cluster::physical::{backup, checks, manifest};
use crate::domain::postgres::cluster::pitr::position::lineage;
use crate::domain::postgres::connection::connect;
use crate::services::api::endpoints::agent::backup::{LogBase, PhysicalOutcome};
use crate::services::api::models::agent::backup::BackupResponse;
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::config::{DatabaseConfig, DbType, full_every_days, pitr_enabled};
use crate::utils::common::BackupMethod;
use crate::utils::compress::compress_to_tar_gz_large;
use crate::utils::locks::{DbOpLock, FileLock};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tempfile::TempDir;

impl BackupService {
    pub async fn execute_physical_backup(
        &self,
        generated_id: String,
        db_cfg: DatabaseConfig,
        storages: Vec<DatabaseStorage>,
        encrypt: bool,
        backup: BackupResponse,
        method: BackupMethod,
        logger: Arc<JobLogger>,
        start: Instant,
    ) -> Result<()> {
        let backup_id = backup.backup.id.clone();
        let mut result = BackupResult {
            generated_id: generated_id.clone(),
            db_type: db_cfg.db_type.clone(),
            status: "failed".into(),
            backup_file: None,
            code: None,
        };

        let outcome = self
            .take_physical_backup(&db_cfg, &generated_id, &backup, Arc::clone(&logger))
            .await;

        let (uploads, physical) = match outcome {
            Ok((bundle, physical, work_dir)) => {
                result.status = "success".into();
                result.backup_file = Some(bundle);
                let uploads = self
                    .upload(
                        result.clone(),
                        method,
                        storages,
                        encrypt,
                        &backup_id,
                        Arc::clone(&logger),
                        Some("physical"),
                    )
                    .await;
                drop(work_dir);
                (uploads?, Some(physical))
            }
            Err(error) => {
                logger.log("error", format!("Physical backup failed: {error:#}"));
                (vec![], None)
            }
        };

        logger.log("info", "Database backup job finished".to_string());
        let duration_ms = start.elapsed().as_millis() as f64;
        let logs = Arc::try_unwrap(logger)
            .unwrap_or_else(|_| JobLogger::new())
            .into_entries();
        self.send_result(
            result,
            uploads,
            &backup_id,
            logs,
            duration_ms,
            physical.as_ref(),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn take_physical_backup(
        &self,
        db_cfg: &DatabaseConfig,
        generated_id: &str,
        backup: &BackupResponse,
        logger: Arc<JobLogger>,
    ) -> Result<(PathBuf, PhysicalOutcome, TempDir)> {
        if matches!(db_cfg.db_type, DbType::Db2) {
            return self
                .take_db2_chain_backup(db_cfg, generated_id, backup, logger)
                .await;
        }
        let facts = checks::preflight(db_cfg).await?;
        let decision = decide(
            backup.parent.as_ref(),
            Utc::now(),
            full_every_days(db_cfg),
            facts.system_identifier,
        );
        match &decision {
            Decision::Full { reason } => {
                logger.log("info", format!("Taking a full backup: {reason}"))
            }
            Decision::Incremental {
                parent_backup_id, ..
            } => logger.log(
                "info",
                format!("Taking an incremental backup on {parent_backup_id}"),
            ),
        }

        let work_dir = TempDir::new()?;
        FileLock::acquire(generated_id, DbOpLock::Backup.as_str()).await?;
        let physical_backup =
            backup::run(db_cfg, &facts, decision, work_dir.path(), Arc::clone(&logger)).await;
        if let Err(error) = FileLock::release(generated_id).await {
            tracing::warn!("Failed to release the backup lock: {error}");
        }
        let physical_backup = physical_backup?;
        let log_base = if pitr_enabled(db_cfg) {
            match read_log_base(db_cfg, &facts, &physical_backup.manifest).await {
                Ok(log_base) => Some(log_base),
                Err(error) => {
                    logger.log(
                        "warn",
                        format!("Could not record the WAL range of this base backup: {error:#}"),
                    );
                    None
                }
            }
        } else {
            None
        };
        let physical = PhysicalOutcome {
            parent_backup_id: physical_backup.parent_backup_id.clone(),
            manifest: manifest::encode(&physical_backup.manifest)?,
            log_base,
        };
        Ok((physical_backup.bundle, physical, work_dir))
    }

    async fn take_db2_chain_backup(
        &self,
        db_cfg: &DatabaseConfig,
        generated_id: &str,
        backup: &BackupResponse,
        logger: Arc<JobLogger>,
    ) -> Result<(PathBuf, PhysicalOutcome, TempDir)> {
        let work_dir = TempDir::new()?;
        FileLock::acquire(generated_id, DbOpLock::Backup.as_str()).await?;
        let chain_backup = chain::take(
            db_cfg.clone(),
            backup.parent.clone(),
            full_every_days(db_cfg),
            work_dir.path().to_path_buf(),
            Arc::clone(&logger),
        )
        .await;
        if let Err(error) = FileLock::release(generated_id).await {
            tracing::warn!("Failed to release the backup lock: {error}");
        }
        let chain_backup = chain_backup?;
        let bundle = compress_to_tar_gz_large(&chain_backup.image, logger)
            .await?
            .compressed_path;
        let physical = PhysicalOutcome {
            parent_backup_id: chain_backup.parent_backup_id,
            manifest: manifest::encode(&chain_backup.manifest)?,
            log_base: None,
        };
        Ok((bundle, physical, work_dir))
    }
}

async fn read_log_base(
    db_cfg: &DatabaseConfig,
    facts: &checks::ServerFacts,
    raw_manifest: &[u8],
) -> Result<LogBase> {
    let (timeline, start, end) = manifest::wal_range(raw_manifest)?;
    let system_identifier = manifest::system_identifier(raw_manifest)
        .or(facts.system_identifier)
        .ok_or_else(|| anyhow::anyhow!("the system identifier is unknown"))?;
    let client = connect(db_cfg).await?;
    let consistent_at: std::time::SystemTime = client.query_one("SELECT now()", &[]).await?.try_get(0)?;
    Ok(LogBase {
        lineage: lineage(system_identifier, timeline),
        start_position: start.to_string(),
        end_position: end.to_string(),
        consistent_at: DateTime::<Utc>::from(consistent_at),
    })
}

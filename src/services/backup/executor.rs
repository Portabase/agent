use super::files_engine::{self, FilesEngine};
use super::hooks::{HookEnv, JobHooks};
use super::logger::JobLogger;
use super::models::{BackupResult, UploadResult};
use super::result::{JobStatus, job_status};
use super::service::BackupService;
use crate::services::api::endpoints::agent::backup::PhysicalOutcome;
use crate::services::api::models::agent::backup::BackupResponse;
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::config::{DatabaseConfig, DbType};
use crate::utils::common::BackupMethod;
use crate::utils::locks::FileLock;

use anyhow::{Result, anyhow};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Instant;
use tempfile::TempDir;

static RUNNING_JOBS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

struct JobGuard(String);

impl JobGuard {
    fn try_acquire(generated_id: &str) -> Option<Self> {
        let mut running = RUNNING_JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        running.insert(generated_id.to_string()).then(|| Self(generated_id.to_string()))
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        RUNNING_JOBS.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
    }
}

fn base_result(db_cfg: &DatabaseConfig, status: JobStatus) -> BackupResult {
    BackupResult {
        generated_id: db_cfg.generated_id.clone(),
        db_type: db_cfg.db_type.clone(),
        status: status.as_str().into(),
        backup_file: None,
        code: None,
    }
}

impl BackupService {
    pub async fn execute_backup(
        &self,
        generated_id: String,
        db_cfg: DatabaseConfig,
        method: BackupMethod,
        storages: Vec<DatabaseStorage>,
        encrypt: bool,
        engine: String,
    ) -> Result<()> {
        let logger = Arc::new(JobLogger::new());

        let Some(_job) = JobGuard::try_acquire(&generated_id) else {
            anyhow::bail!("backup already running");
        };
        if FileLock::is_locked(&generated_id).await? {
            anyhow::bail!("backup already running");
        }
        let start = Instant::now();
        logger.log("info", "Database backup job started".to_string());

        let backup = self.create_backup_record(&generated_id, &method).await?;
        let backup_id = backup.backup.id.clone();

        let job_hooks = JobHooks::new(
            db_cfg.hooks.clone(),
            HookEnv {
                db_name: db_cfg.name.clone(),
                generated_id: generated_id.clone(),
                backup_id: backup_id.clone(),
            },
        );

        let failed = base_result(&db_cfg, JobStatus::Failed);
        let outcome = match job_hooks.pre(&logger).await {
            Ok(()) => {
                self.backup_and_upload(db_cfg, method, storages, encrypt, &engine, &backup, &job_hooks, &logger)
                    .await
            }
            Err(e) => {
                logger.log("error", format!("Pre-backup hook failed, backup skipped: {e:#}"));
                job_hooks.post(JobStatus::Failed, &logger).await;
                Ok((failed.clone(), vec![], None))
            }
        };

        let (result, uploads, physical, error) = match outcome {
            Ok((result, uploads, physical)) => (result, uploads, physical, None),
            Err(e) => {
                logger.log("error", format!("Backup failed: {e:#}"));
                (failed, vec![], None, Some(e))
            }
        };

        job_hooks.finish(job_status(&uploads), &logger).await;
        logger.log("info", "Database backup job finished".to_string());

        let duration_ms = start.elapsed().as_millis() as f64;
        let logs = Arc::try_unwrap(logger).unwrap_or_else(|_| JobLogger::new()).into_entries();
        self.send_result(result, uploads, &backup_id, logs, duration_ms, physical.as_ref())
            .await?;

        error.map_or(Ok(()), Err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn backup_and_upload(
        &self,
        db_cfg: DatabaseConfig,
        method: BackupMethod,
        storages: Vec<DatabaseStorage>,
        encrypt: bool,
        engine: &str,
        backup: &BackupResponse,
        job_hooks: &JobHooks,
        logger: &Arc<JobLogger>,
    ) -> Result<(BackupResult, Vec<UploadResult>, Option<PhysicalOutcome>)> {
        let backup_id = &backup.backup.id;
        if let Some(files_engine) = FilesEngine::parse(engine) {
            if matches!(db_cfg.db_type, DbType::Files) {
                let uploads = files_engine::run(&self.ctx, &db_cfg, files_engine, &storages, backup_id, logger).await;
                job_hooks.post(job_status(&uploads), logger).await;
                let result = base_result(&db_cfg, job_status(&uploads));
                return Ok((result, uploads, None));
            }
            logger.log("warn", format!("The {engine} method only applies to files sources; making an archive"));
        }

        if matches!(db_cfg.db_type, DbType::PostgresqlCluster) && engine == "physical" {
            return self
                .physical_backup_and_upload(&db_cfg, storages, encrypt, backup, method, job_hooks, logger)
                .await;
        }

        let temp_dir = TempDir::new();
        let dump = match &temp_dir {
            Ok(dir) => Self::run(db_cfg, dir.path(), Arc::clone(logger)).await,
            Err(e) => Err(anyhow!("Failed to create temp dir: {e}")),
        };
        let dump_status = match &dump {
            Ok(r) if r.status == "success" => JobStatus::Success,
            _ => JobStatus::Failed,
        };
        job_hooks.post(dump_status, logger).await;

        let mut result = dump?;
        let _temp_dir = temp_dir?; // keep the dump on disk until the upload is done
        if result.status == "failed" {
            return Ok((result, vec![], None));
        }

        let compressed = self.compress_backup(result.backup_file.take(), Arc::clone(logger)).await?;
        result.backup_file = Some(compressed);

        let uploads = self
            .upload(result.clone(), method, storages, encrypt, backup_id, Arc::clone(logger), None)
            .await?;

        Ok((result, uploads, None))
    }
}

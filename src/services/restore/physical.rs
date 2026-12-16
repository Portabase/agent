use super::models::RestoreResult;
use super::service::RestoreService;
use crate::domain::db2::restore as db2_restore;
use crate::domain::postgres::cluster::physical::restore::{
    RestoredCluster, ensure_restore_root, log_start_commands, rebuild, rebuild_data_dir,
};
use crate::domain::postgres::cluster::pitr::recovery;
use crate::domain::postgres::connection::select_pg_path;
use crate::services::api::error::ApiError;
use crate::services::api::models::agent::log_stream::{RestoreLogFile, RestoreLogs};
use crate::services::api::models::agent::status::RestoreFile;
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
use crate::services::status::resolve_log_page_keys;
use crate::settings::CONFIG;
use crate::utils::compress::decompress_large_tar_gz;
use crate::utils::file::decrypt_file_stream_gcm;
use crate::utils::locks::{DbOpLock, FileLock};
use crate::utils::retry::{RetryPolicy, retry};
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const LOG_PAGE_LIMIT: u64 = 100;
const SIGNED_LINK_MAX_AGE: Duration = Duration::from_secs(600);

impl RestoreService {
    pub async fn execute_physical_restore(
        &self,
        cfg: DatabaseConfig,
        files: Vec<RestoreFile>,
        logs: Option<RestoreLogs>,
    ) -> Result<()> {
        if matches!(cfg.db_type, DbType::Db2) {
            return self.execute_db2_chain_restore(cfg, files).await;
        }
        let logger = Arc::new(JobLogger::new());
        let start = Instant::now();
        logger.log("info", "Physical restore job started");

        let outcome = async {
            let restore_root = ensure_restore_root(CONFIG.restore_path.as_deref())?;
            FileLock::acquire(&cfg.generated_id, DbOpLock::Restore.as_str())
                .await
                .context("another backup or restore of this source is running")?;
            let rebuilt = self
                .rebuild_chain(
                    files,
                    &restore_root,
                    &cfg.generated_id,
                    logs,
                    Arc::clone(&logger),
                )
                .await;
            if let Err(error) = FileLock::release(&cfg.generated_id).await {
                tracing::warn!("Failed to release the restore lock: {error}");
            }
            rebuilt
        }
        .await;

        let status = match outcome {
            Ok(restored) => {
                tracing::info!(
                    "Physical restore of {} rebuilt PostgreSQL {} into {} ({} bytes)",
                    cfg.generated_id,
                    restored.major,
                    restored.data_dir.display(),
                    restored.size
                );
                "success"
            }
            Err(error) => {
                logger.log("error", format!("Physical restore failed: {error:#}"));
                "failed"
            }
        };
        logger.log("info", "Physical restore job finished");

        let duration_ms = start.elapsed().as_millis() as f64;
        let logs = Arc::try_unwrap(logger)
            .unwrap_or_else(|_| JobLogger::new())
            .into_entries();
        let result = RestoreResult {
            generated_id: cfg.generated_id,
            status: status.into(),
        };
        self.send_result(result, logs, duration_ms).await?;
        Ok(())
    }

    pub async fn rebuild_chain(
        &self,
        files: Vec<RestoreFile>,
        restore_root: &Path,
        generated_id: &str,
        logs: Option<RestoreLogs>,
        logger: Arc<JobLogger>,
    ) -> Result<RestoredCluster> {
        let download_dir = TempDir::new_in(restore_root)?;
        let bundles = self
            .download_chain(files, download_dir.path(), Arc::clone(&logger))
            .await?;
        let Some(logs) = logs else {
            return rebuild(&bundles, restore_root, generated_id, logger).await;
        };
        let restored =
            rebuild_data_dir(&bundles, restore_root, generated_id, Arc::clone(&logger)).await?;
        self.replay_logs(logs, &restored, restore_root, Arc::clone(&logger))
            .await?;
        log_start_commands(&restored, &logger);
        Ok(restored)
    }

    pub async fn replay_logs(
        &self,
        logs: RestoreLogs,
        restored: &RestoredCluster,
        restore_root: &Path,
        logger: Arc<JobLogger>,
    ) -> Result<()> {
        self.replay_logs_with_link_age(
            logs,
            restored,
            restore_root,
            Arc::clone(&logger),
            SIGNED_LINK_MAX_AGE,
        )
        .await
        .inspect_err(|_| {
            logger.log(
                "warn",
                format!(
                    "The rebuilt directory at {} was not prepared for WAL replay",
                    restored.data_dir.display()
                ),
            )
        })
    }

    pub(crate) async fn replay_logs_with_link_age(
        &self,
        logs: RestoreLogs,
        restored: &RestoredCluster,
        restore_root: &Path,
        logger: Arc<JobLogger>,
        link_max_age: Duration,
    ) -> Result<()> {
        let work_dir = TempDir::new_in(restore_root)?;
        let segments_dir = work_dir.path().join("segments");
        tokio::fs::create_dir(&segments_dir).await?;
        let mut pending = VecDeque::new();
        let mut fetched_at = Instant::now();
        let mut offset = 0;
        let mut declared: Option<(u64, u64)> = None;
        while offset < logs.count {
            if pending.is_empty() || fetched_at.elapsed() > link_max_age {
                let (limit, expected) = match pending.len() as u64 {
                    0 => (LOG_PAGE_LIMIT, (logs.count - offset).min(LOG_PAGE_LIMIT)),
                    remaining => (remaining, remaining),
                };
                pending = self
                    .log_page(&logs, offset, limit, expected, &logger)
                    .await?
                    .into();
                fetched_at = Instant::now();
            }
            let file = pending
                .pop_front()
                .context("the dashboard sent an empty WAL archive page")?;
            let start = archive_position(&file.start_position)?;
            declared = Some((
                declared.map_or(start, |(first_start, _)| first_start),
                archive_position(&file.end_position)?,
            ));
            let archive_dir = work_dir.path().join(offset.to_string());
            tokio::fs::create_dir(&archive_dir).await?;
            let archive = self
                .download_log_archive(file, &archive_dir, logs.encryption_required)
                .await?;
            recovery::extract_segments(archive, segments_dir.clone()).await?;
            tokio::fs::remove_dir_all(&archive_dir).await?;
            offset += 1;
            if offset % LOG_PAGE_LIMIT == 0 || offset == logs.count {
                logger.log(
                    "info",
                    format!(
                        "Downloaded WAL archives {}-{offset} of {}",
                        (offset - 1) / LOG_PAGE_LIMIT * LOG_PAGE_LIMIT + 1,
                        logs.count
                    ),
                );
            }
        }

        let segments = recovery::archived_segments(&segments_dir, declared)?;
        let target_at = recovery::replay_target(
            &select_pg_path(&restored.major.to_string()),
            &segments,
            logs.target_at,
        )
        .await?;
        if let Some(target) = logs.target_at
            && target_at.is_none()
        {
            logger.log(
                "warn",
                format!(
                    "No transaction in the archived WAL ends after {target}; replaying to the end restores the same data."
                ),
            );
        }
        let paths: Vec<PathBuf> = segments.into_iter().map(|segment| segment.path).collect();
        recovery::apply(&restored.data_dir, &paths, target_at)?;
        logger.log(
            "info",
            format!(
                "PostgreSQL replays WAL to {} on first start, then opens read-write.",
                target_at.map_or_else(
                    || "the end of the archived WAL".to_string(),
                    |target| target.to_string()
                )
            ),
        );
        Ok(())
    }

    async fn log_page(
        &self,
        logs: &RestoreLogs,
        offset: u64,
        limit: u64,
        expected: u64,
        logger: &JobLogger,
    ) -> Result<Vec<RestoreLogFile>> {
        let mut page = retry(
            "Fetch of a WAL archive page",
            logger,
            &RetryPolicy::default(),
            |_| async {
                match self
                    .ctx
                    .api
                    .restore_log_page(
                        &self.ctx.edge_key.agent_id,
                        &logs.restoration_id,
                        offset,
                        limit,
                    )
                    .await
                {
                    Err(error) if !transient(&error) => Ok(Err(error)),
                    fetched => fetched.map(Ok),
                }
            },
        )
        .await??;
        if page.files.len() as u64 != expected {
            bail!(
                "The dashboard sent {} WAL archive(s) from offset {offset} instead of {expected}",
                page.files.len()
            );
        }
        resolve_log_page_keys(&mut page, &self.ctx.edge_key.master_key_b64)
            .map_err(anyhow::Error::msg)?;
        Ok(page.files)
    }

    async fn download_log_archive(
        &self,
        file: RestoreLogFile,
        archive_dir: &Path,
        encryption_required: bool,
    ) -> Result<PathBuf> {
        let archive_logger = Arc::new(JobLogger::new());
        let archive_name = format!("{}-{}", file.start_position, file.end_position);
        let downloaded = self
            .download_backup(
                &file.url,
                archive_dir,
                Arc::clone(&archive_logger),
                file.size,
            )
            .await
            .with_context(|| format!("could not download WAL archive {archive_name}"))?;
        if encryption_required && !is_encrypted(&downloaded) {
            bail!(
                "WAL archive {archive_name} is not encrypted although the source requires encryption; restore refused"
            );
        }
        self.decrypted(downloaded, file.key_b64, &archive_logger)
            .await
    }

    pub(crate) async fn download_chain(
        &self,
        files: Vec<RestoreFile>,
        download_dir: &Path,
        logger: Arc<JobLogger>,
    ) -> Result<Vec<PathBuf>> {
        let mut bundles = Vec::new();
        for (index, file) in files.into_iter().enumerate() {
            let target = download_dir.join(index.to_string());
            tokio::fs::create_dir(&target).await?;
            let downloaded = self
                .download_backup(&file.url, &target, Arc::clone(&logger), file.size)
                .await?;
            bundles.push(self.decrypted(downloaded, file.key_b64, &logger).await?);
        }
        Ok(bundles)
    }

    async fn decrypted(
        &self,
        downloaded: PathBuf,
        key_b64: Option<String>,
        logger: &JobLogger,
    ) -> Result<PathBuf> {
        if !is_encrypted(&downloaded) {
            return Ok(downloaded);
        }
        let decrypted = downloaded.with_extension("");
        logger.log("info", format!("Decrypting {}", downloaded.display()));
        decrypt_file_stream_gcm(
            downloaded.clone(),
            decrypted.clone(),
            key_b64.unwrap_or_else(|| self.ctx.edge_key.master_key_b64.clone()),
        )
        .await
        .with_context(|| format!("could not decrypt {}", downloaded.display()))?;
        tokio::fs::remove_file(&downloaded).await?;
        Ok(decrypted)
    }

    async fn execute_db2_chain_restore(
        &self,
        cfg: DatabaseConfig,
        files: Vec<RestoreFile>,
    ) -> Result<()> {
        let logger = Arc::new(JobLogger::new());
        let start = Instant::now();
        logger.log(
            "info",
            format!(
                "Db2 restore of a chain of {} backup(s) started",
                files.len()
            ),
        );

        let outcome = async {
            FileLock::acquire(&cfg.generated_id, DbOpLock::Restore.as_str())
                .await
                .context("another backup or restore of this source is running")?;
            let restored = async {
                let download_dir = TempDir::new()?;
                let bundles = self
                    .download_chain(files, download_dir.path(), Arc::clone(&logger))
                    .await?;
                let mut images = Vec::new();
                for (index, bundle) in bundles.iter().enumerate() {
                    let image_dir = download_dir.path().join(format!("image-{index}"));
                    tokio::fs::create_dir(&image_dir).await?;
                    let extracted = decompress_large_tar_gz(bundle, &image_dir).await?;
                    let image = extracted
                        .into_iter()
                        .find(|path| path.to_string_lossy().ends_with(".001"))
                        .with_context(|| {
                            format!("{} holds no Db2 backup image", bundle.display())
                        })?;
                    images.push(image);
                }
                db2_restore::run_chain(cfg.clone(), images, Arc::clone(&logger)).await
            }
            .await;
            if let Err(error) = FileLock::release(&cfg.generated_id).await {
                tracing::warn!("Failed to release the restore lock: {error}");
            }
            restored
        }
        .await;

        let status = match outcome {
            Ok(()) => "success",
            Err(error) => {
                logger.log("error", format!("Db2 restore failed: {error:#}"));
                "failed"
            }
        };
        logger.log("info", "Db2 restore job finished");
        let duration_ms = start.elapsed().as_millis() as f64;
        let logs = Arc::try_unwrap(logger)
            .unwrap_or_else(|_| JobLogger::new())
            .into_entries();
        let result = RestoreResult {
            generated_id: cfg.generated_id,
            status: status.into(),
        };
        self.send_result(result, logs, duration_ms).await?;
        Ok(())
    }
}

fn is_encrypted(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "enc")
}

fn archive_position(text: &str) -> Result<u64> {
    text.parse()
        .with_context(|| format!("The dashboard sent an invalid WAL archive position {text}"))
}

fn transient(error: &ApiError) -> bool {
    match error {
        ApiError::Http(_) => true,
        ApiError::HttpResponse { status, .. } => {
            status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
        }
        _ => false,
    }
}

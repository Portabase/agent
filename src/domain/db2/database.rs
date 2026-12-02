use super::command_line;
use crate::domain::factory::Database;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use crate::utils::locks::{DbOpLock, FileLock};
use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Db2Database {
    cfg: DatabaseConfig,
}

impl Db2Database {
    pub fn new(cfg: DatabaseConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Database for Db2Database {
    fn file_extension(&self) -> &'static str {
        ".001"
    }

    async fn ping(&self) -> Result<bool> {
        command_line::ping(&self.cfg).await
    }

    async fn backup(&self, backup_directory: &Path, logger: Arc<JobLogger>) -> Result<PathBuf> {
        FileLock::acquire(&self.cfg.generated_id, DbOpLock::Backup.as_str()).await?;
        let outcome = command_line::backup(&self.cfg, backup_directory, &logger).await;
        FileLock::release(&self.cfg.generated_id).await?;
        outcome
    }

    async fn restore(&self, image_file: &Path, logger: Arc<JobLogger>) -> Result<()> {
        FileLock::acquire(&self.cfg.generated_id, DbOpLock::Restore.as_str()).await?;
        let outcome = command_line::restore(&self.cfg, image_file, &logger).await;
        FileLock::release(&self.cfg.generated_id).await?;
        outcome
    }
}

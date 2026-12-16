use super::{backup, ping, restore};
use crate::domain::factory::Database;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use crate::utils::locks::{DbOpLock, FileLock};
use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct SupabaseDatabase {
    cfg: DatabaseConfig,
}

impl SupabaseDatabase {
    pub fn new(cfg: DatabaseConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Database for SupabaseDatabase {
    fn file_extension(&self) -> &'static str {
        ".tar.gz"
    }

    async fn ping(&self) -> Result<bool> {
        ping::run(self.cfg.clone()).await
    }

    async fn backup(&self, backup_directory: &Path, logger: Arc<JobLogger>) -> Result<PathBuf> {
        FileLock::acquire(&self.cfg.generated_id, DbOpLock::Backup.as_str()).await?;
        let outcome = backup::run(
            self.cfg.clone(),
            backup_directory.to_path_buf(),
            self.file_extension(),
            logger,
        )
        .await;
        FileLock::release(&self.cfg.generated_id).await?;
        outcome
    }

    async fn restore(&self, restore_file: &Path, logger: Arc<JobLogger>) -> Result<()> {
        FileLock::acquire(&self.cfg.generated_id, DbOpLock::Restore.as_str()).await?;
        let outcome = restore::run(self.cfg.clone(), restore_file.to_path_buf(), logger).await;
        FileLock::release(&self.cfg.generated_id).await?;
        outcome
    }
}

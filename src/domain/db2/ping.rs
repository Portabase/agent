use super::instance::Db2Instance;
use crate::services::config::DatabaseConfig;
use anyhow::Result;
use tracing::{error, info};

pub async fn run(cfg: DatabaseConfig) -> Result<bool> {
    tokio::task::spawn_blocking(move || -> Result<bool> {
        info!("Running ping for Db2 database {}", cfg.name);
        let instance = Db2Instance::new(&cfg)?;
        let (exit_code, output) = instance.run_shell(&format!(
            "db2 connect to {}{} > /dev/null && db2 connect reset > /dev/null",
            instance.database,
            instance.credentials_clause()
        ))?;
        if exit_code != Some(0) {
            error!("Db2 ping failed for {}: {}", cfg.name, output);
        }
        Ok(exit_code == Some(0))
    })
    .await?
}

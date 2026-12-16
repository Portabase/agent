use crate::domain::postgres::connection::connect;
use crate::services::config::DatabaseConfig;
use anyhow::Result;
use tracing::{error, info};

pub async fn run(cfg: DatabaseConfig) -> Result<bool> {
    info!("Running ping for Supabase database {}", cfg.name);
    match connect(&cfg).await {
        Ok(_) => Ok(true),
        Err(error) => {
            error!("Supabase connection failed for {}: {:?}", cfg.name, error);
            Ok(false)
        }
    }
}

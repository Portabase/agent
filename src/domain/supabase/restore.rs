use super::connection::{DUMP_FILES, postgres_binaries};
use crate::domain::postgres::connection::psql_binary_name;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

pub async fn run(cfg: DatabaseConfig, restore_file: PathBuf, logger: Arc<JobLogger>) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        logger.log("info", format!("Starting Supabase restore for {}", cfg.name));

        let dump_dir = tempfile::TempDir::new()?;
        let archive = flate2::read::GzDecoder::new(
            std::fs::File::open(&restore_file).with_context(|| format!("Failed to open {}", restore_file.display()))?,
        );
        tar::Archive::new(archive)
            .unpack(dump_dir.path())
            .with_context(|| format!("Failed to extract {}", restore_file.display()))?;
        for (file_name, _) in DUMP_FILES {
            if !dump_dir.path().join(file_name).is_file() {
                anyhow::bail!("Invalid Supabase backup: {file_name} not found");
            }
        }

        let psql = postgres_binaries(&cfg)?.join(psql_binary_name());
        let command_label = "psql --single-transaction --variable ON_ERROR_STOP=1 --file roles.sql --file schema.sql --command 'SET session_replication_role = replica' --file data.sql";
        let started_at = Instant::now();
        let output = Command::new(&psql)
            .args(["--host", &cfg.host, "--port", &cfg.port.to_string(), "--username", &cfg.username, "--dbname", &cfg.database])
            .args(["--single-transaction", "--variable", "ON_ERROR_STOP=1"])
            .arg("--file")
            .arg(dump_dir.path().join("roles.sql"))
            .arg("--file")
            .arg(dump_dir.path().join("schema.sql"))
            .args(["--command", "SET session_replication_role = replica"])
            .arg("--file")
            .arg(dump_dir.path().join("data.sql"))
            .env("PGPASSWORD", &cfg.password)
            .output()
            .with_context(|| format!("Failed to run {}", psql.display()))?;
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let duration_ms = started_at.elapsed().as_millis() as f64;

        if !output.status.success() {
            logger.log_command(command_label, Some(stderr.clone()), output.status.code(), Some(duration_ms));
            let requirement = if stderr.contains("must be owner of") {
                format!("{} must own the database {}, as on a hosted Supabase project", cfg.username, cfg.database)
            } else {
                "the target must be a new, empty Supabase project".to_string()
            };
            anyhow::bail!("Supabase restore failed for {} ({requirement}): {}", cfg.name, stderr.trim());
        }
        logger.log_command(command_label, if stderr.is_empty() { None } else { Some(stderr) }, Some(0), Some(duration_ms));
        logger.log("info", format!("Supabase restore finished for {}", cfg.name));
        Ok(())
    })
    .await?
}

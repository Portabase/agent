use super::instance::{
    Db2Instance, identifier, image_includes_logs, image_timestamp, rollforward_pending,
};
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

pub async fn run(cfg: DatabaseConfig, restore_file: PathBuf, logger: Arc<JobLogger>) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        let instance = Db2Instance::new(&cfg)?;
        let target_database = &instance.database;
        let image_file_name = restore_file
            .file_name()
            .and_then(|name| name.to_str())
            .context("Restore file has no name")?;
        let timestamp = image_timestamp(image_file_name)?;
        let source_database = identifier(image_file_name.split('.').next().unwrap_or_default(), "backup image database", &cfg.name)?;
        let image_dir = restore_file.parent().context("Restore file has no folder")?;
        let logs_dir = image_dir.join("logs");
        let _ = std::fs::remove_dir_all(&logs_dir);
        std::fs::create_dir_all(&logs_dir)?;
        instance.give_to_instance_owner(image_dir)?;
        let (image_dir_path, logs_dir_path) = (image_dir.display(), logs_dir.display());

        let image_header = instance.run_db2_command_checked(&format!("db2ckbkp -h {}", restore_file.display()), &logger)?;
        let log_target_clause = if image_includes_logs(&image_header) { format!(" logtarget {logs_dir_path}") } else { String::new() };
        let credentials = instance.credentials_clause();
        let into_clause = if source_database.eq_ignore_ascii_case(target_database) {
            String::new()
        } else {
            format!(" into {target_database}")
        };

        logger.log("info", format!("Starting Db2 restore of image {source_database} {timestamp} into {target_database}"));
        let quiesced = instance.quiesce(&logger);
        if !quiesced {
            logger.log("info", format!("{target_database} could not be quiesced (it may not exist yet)"));
        }

        let restore_outcome = (|| -> Result<()> {
            instance.run_db2_command_checked(
                &format!(
                    "db2 restore db {source_database}{credentials} from {image_dir_path} taken at {timestamp}{into_clause}{log_target_clause} replace existing without prompting"
                ),
                &logger,
            )?;
            let database_configuration = instance.run_db2_command_checked(&format!("db2 get db cfg for {target_database}"), &logger)?;
            if rollforward_pending(&database_configuration) {
                let overflow_clause = if log_target_clause.is_empty() {
                    String::new()
                } else {
                    format!(" overflow log path \\({logs_dir_path}\\)")
                };
                instance.run_db2_command_checked(
                    &format!("db2 rollforward db {target_database}{credentials} to end of backup and complete{overflow_clause}"),
                    &logger,
                )?;
            }
            Ok(())
        })();

        if quiesced {
            instance.unquiesce(&logger);
        }
        restore_outcome?;
        logger.log("info", format!("Db2 restore finished for {target_database}"));
        Ok(())
    })
    .await?
}

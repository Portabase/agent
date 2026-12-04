use super::instance::{
    Db2Instance, identifier, image_includes_logs, image_timestamp, rollforward_pending,
};
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub async fn run(cfg: DatabaseConfig, restore_file: PathBuf, logger: Arc<JobLogger>) -> Result<()> {
    tokio::task::spawn_blocking(move || restore_images(&cfg, &[restore_file], &logger)).await?
}

pub async fn run_chain(
    cfg: DatabaseConfig,
    images: Vec<PathBuf>,
    logger: Arc<JobLogger>,
) -> Result<()> {
    tokio::task::spawn_blocking(move || restore_images(&cfg, &images, &logger)).await?
}

struct Image<'a> {
    directory: &'a Path,
    timestamp: &'a str,
    source_database: String,
}

fn describe<'a>(cfg: &DatabaseConfig, path: &'a Path) -> Result<Image<'a>> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Restore file has no name")?;
    Ok(Image {
        directory: path.parent().context("Restore file has no folder")?,
        timestamp: image_timestamp(file_name)?,
        source_database: identifier(
            file_name.split('.').next().unwrap_or_default(),
            "backup image database",
            &cfg.name,
        )?,
    })
}

pub(crate) fn restore_order(image_count: usize) -> Vec<usize> {
    match image_count {
        0 => vec![],
        1 => vec![0],
        _ => std::iter::once(image_count - 1)
            .chain(0..image_count)
            .collect(),
    }
}

fn restore_images(cfg: &DatabaseConfig, image_paths: &[PathBuf], logger: &JobLogger) -> Result<()> {
    let instance = Db2Instance::new(cfg)?;
    let target_database = &instance.database;
    let images = image_paths
        .iter()
        .map(|path| describe(cfg, path))
        .collect::<Result<Vec<_>>>()?;
    let target = images.last().context("No Db2 backup image to restore")?;
    let source_database = &target.source_database;
    if let Some(other) = images
        .iter()
        .find(|image| !image.source_database.eq_ignore_ascii_case(source_database))
    {
        anyhow::bail!(
            "The backup chain mixes databases {source_database} and {}",
            other.source_database
        );
    }
    for image in &images {
        instance.give_to_instance_owner(image.directory)?;
    }

    let logs_dir = target.directory.join("logs");
    let _ = std::fs::remove_dir_all(&logs_dir);
    std::fs::create_dir_all(&logs_dir)?;
    instance.give_to_instance_owner(&logs_dir)?;
    let logs_dir_path = logs_dir.display();
    let target_path = image_paths
        .last()
        .context("No Db2 backup image to restore")?;
    let target_header = instance
        .run_db2_command_checked(&format!("db2ckbkp -h {}", target_path.display()), logger)?;
    let log_target_clause = if image_includes_logs(&target_header) {
        format!(" logtarget {logs_dir_path}")
    } else {
        String::new()
    };
    let credentials = instance.credentials_clause();
    let into_clause = if source_database.eq_ignore_ascii_case(target_database) {
        String::new()
    } else {
        format!(" into {target_database}")
    };
    let incremental_clause = if images.len() > 1 { " incremental" } else { "" };

    logger.log(
        "info",
        format!(
            "Starting Db2 restore of {} image(s) of {source_database} up to {} into {target_database}",
            images.len(),
            target.timestamp
        ),
    );
    let quiesced = instance.quiesce(logger);
    if !quiesced {
        logger.log(
            "info",
            format!("{target_database} could not be quiesced (it may not exist yet)"),
        );
    }

    let restore_outcome = (|| -> Result<()> {
        let order = restore_order(images.len());
        for (step, index) in order.iter().enumerate() {
            let image = &images[*index];
            let is_first = step == 0;
            let is_last = step == order.len() - 1;
            let replace_clause = if is_first { " replace existing" } else { "" };
            let logs_clause = if is_last {
                log_target_clause.as_str()
            } else {
                ""
            };
            let restore_step = format!(
                "db2 restore db {source_database}{credentials}{incremental_clause} from {} taken at {}{into_clause}{logs_clause}{replace_clause} without prompting",
                image.directory.display(),
                image.timestamp
            );
            if is_first {
                instance.run_db2_command_when_free(&restore_step, logger)?;
            } else {
                instance.run_db2_command_checked(&restore_step, logger)?;
            }
        }
        let database_configuration = instance
            .run_db2_command_checked(&format!("db2 get db cfg for {target_database}"), logger)?;
        if rollforward_pending(&database_configuration) {
            let overflow_clause = if log_target_clause.is_empty() {
                String::new()
            } else {
                format!(" overflow log path \\({logs_dir_path}\\) noretrieve")
            };
            instance.run_db2_command_checked(
                &format!("db2 rollforward db {target_database}{credentials} to end of backup and complete{overflow_clause}"),
                logger,
            )?;
        }
        Ok(())
    })();

    if quiesced {
        instance.unquiesce(logger);
    }
    restore_outcome?;
    logger.log(
        "info",
        format!("Db2 restore finished for {target_database}"),
    );
    Ok(())
}

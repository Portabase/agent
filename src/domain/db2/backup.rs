use super::instance::{CLP_WARNING_EXIT_CODE, Db2Instance, ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING};
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageKind {
    Full,
    Delta,
}

impl ImageKind {
    fn clause(self) -> &'static str {
        match self {
            ImageKind::Full => "",
            ImageKind::Delta => " incremental delta",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            ImageKind::Full => "full",
            ImageKind::Delta => "delta",
        }
    }
}

pub async fn run(
    cfg: DatabaseConfig,
    backup_dir: PathBuf,
    file_extension: &'static str,
    logger: Arc<JobLogger>,
) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        take_image(&cfg, &backup_dir, file_extension, ImageKind::Full, &logger)
    })
    .await?
}

pub(crate) fn take_image(
    cfg: &DatabaseConfig,
    backup_dir: &Path,
    file_extension: &str,
    kind: ImageKind,
    logger: &JobLogger,
) -> Result<PathBuf> {
    let instance = Db2Instance::new(cfg)?;
    let database = &instance.database;
    logger.log(
        "info",
        format!("Starting Db2 {} backup for {database}", kind.name()),
    );

    let image_dir = backup_dir.join(format!("{}_db2", cfg.generated_id));
    std::fs::create_dir_all(&image_dir)
        .with_context(|| format!("Failed to create {}", image_dir.display()))?;
    instance.give_to_instance_owner(&image_dir)?;
    let image_dir_path = image_dir.display();

    let credentials = instance.credentials_clause();
    let kind_clause = kind.clause();
    let online_backup = format!(
        "db2 backup db {database}{credentials} online{kind_clause} to {image_dir_path} compress include logs without prompting"
    );
    match instance.run_db2_command(&online_backup, logger)? {
        (Some(0 | CLP_WARNING_EXIT_CODE), _) => {}
        (_, output) if output.contains(ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING) => {
            logger.log(
                "warn",
                format!("{database} uses circular logging (LOGARCHMETH1 is OFF): taking an offline backup, open connections are closed while it runs"),
            );
            let quiesced = instance.quiesce(logger);
            let offline_backup = instance.run_db2_command_when_free(
                &format!(
                    "db2 deactivate db {database}{credentials}; db2 backup db {database}{credentials}{kind_clause} to {image_dir_path} compress without prompting"
                ),
                logger,
            );
            if quiesced {
                instance.unquiesce(logger);
            }
            offline_backup?;
        }
        (exit_code, output) => {
            anyhow::bail!("Db2 backup failed for {database} ({exit_code:?}): {output}")
        }
    }

    let image = std::fs::read_dir(&image_dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with(file_extension))
        .with_context(|| {
            format!(
                "Db2 reported a backup of {database} but no image was found in {image_dir_path}"
            )
        })?;
    logger.log(
        "info",
        format!(
            "Db2 {} backup finished for {database} at {}",
            kind.name(),
            image.display()
        ),
    );
    Ok(image)
}

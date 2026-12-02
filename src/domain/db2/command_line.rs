use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::process::Command;

const ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING: &str = "SQL2413N";

pub(crate) fn identifier(value: &str, field: &str, database_name: &str) -> Result<String> {
    if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Ok(value.to_string());
    }
    bail!("Db2 {field} '{value}' of {database_name} may only contain letters, digits and _")
}

pub(crate) fn image_timestamp(image_file_name: &str) -> Result<&str> {
    image_file_name
        .rsplit('.')
        .nth(1)
        .filter(|timestamp| timestamp.len() == 14 && timestamp.chars().all(|character| character.is_ascii_digit()))
        .with_context(|| format!("{image_file_name} is not a Db2 backup image (DATABASE.0.INSTANCE.DBPART000.<timestamp>.001)"))
}

pub(crate) fn image_includes_logs(image_header: &str) -> bool {
    image_header
        .lines()
        .any(|line| line.trim_start().starts_with("Includes Logs") && line.contains("-- 1"))
}

pub(crate) fn rollforward_pending(database_configuration: &str) -> bool {
    database_configuration
        .lines()
        .find(|line| line.trim_start().starts_with("Rollforward pending"))
        .and_then(|line| line.rsplit('=').next())
        .is_some_and(|value| value.trim() != "NO")
}

struct Db2Instance {
    instance_owner: String,
    database: String,
    running_as_root: bool,
}

impl Db2Instance {
    fn new(cfg: &DatabaseConfig) -> Result<Self> {
        let instance_owner = cfg
            .options
            .get("instance")
            .and_then(|value| value.as_str())
            .unwrap_or("db2inst1");
        Ok(Self {
            instance_owner: identifier(instance_owner, "instance", &cfg.name)?,
            database: identifier(&cfg.database, "database", &cfg.name)?,
            running_as_root: unsafe { libc::geteuid() } == 0,
        })
    }

    async fn run_shell(&self, script: &str) -> Result<(Option<i32>, String)> {
        let mut command = if self.running_as_root {
            let mut command = Command::new("su");
            command.args(["-", &self.instance_owner, "-c", script]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        };
        let output = command
            .output()
            .await
            .with_context(|| format!("Failed to run {script}"))?;
        let combined_output = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok((output.status.code(), combined_output.trim().to_string()))
    }

    async fn run_db2_command(
        &self,
        script: &str,
        logger: &JobLogger,
    ) -> Result<(Option<i32>, String)> {
        let started_at = Instant::now();
        let (exit_code, output) = self.run_shell(script).await?;
        logger.log_command(
            script,
            Some(output.clone()),
            exit_code,
            Some(started_at.elapsed().as_millis() as f64),
        );
        Ok((exit_code, output))
    }

    async fn run_db2_command_checked(&self, script: &str, logger: &JobLogger) -> Result<String> {
        match self.run_db2_command(script, logger).await? {
            (Some(0 | 2), output) => Ok(output),
            (exit_code, output) => bail!("Db2 command failed ({exit_code:?}): {script}: {output}"),
        }
    }

    async fn quiesce(&self, logger: &JobLogger) -> bool {
        let database = &self.database;
        self.run_db2_command_checked(
            &format!("db2 connect to {database} && db2 quiesce database immediate force connections && db2 connect reset"),
            logger,
        )
        .await
        .is_ok()
    }

    async fn unquiesce(&self, logger: &JobLogger) {
        let database = &self.database;
        let script =
            format!("db2 connect to {database} && db2 unquiesce database && db2 connect reset");
        if let Err(error) = self.run_db2_command_checked(&script, logger).await {
            logger.log("warn", format!("Could not unquiesce {database}: {error}"));
        }
    }

    async fn give_to_instance_owner(&self, path: &Path) -> Result<()> {
        if !self.running_as_root {
            return Ok(());
        }
        let status = Command::new("chown")
            .arg("-R")
            .arg(&self.instance_owner)
            .arg(path)
            .status()
            .await?;
        if !status.success() {
            bail!(
                "Cannot give {} to the instance owner {}",
                path.display(),
                self.instance_owner
            );
        }
        Ok(())
    }
}

pub async fn ping(cfg: &DatabaseConfig) -> Result<bool> {
    let instance = Db2Instance::new(cfg)?;
    let (exit_code, _) = instance
        .run_shell(&format!(
            "db2 connect to {} > /dev/null && db2 connect reset > /dev/null",
            instance.database
        ))
        .await?;
    Ok(exit_code == Some(0))
}

pub async fn backup(
    cfg: &DatabaseConfig,
    backup_directory: &Path,
    logger: &JobLogger,
) -> Result<PathBuf> {
    let instance = Db2Instance::new(cfg)?;
    let database = &instance.database;
    let work_directory = backup_directory.join(format!("db2-{}", cfg.generated_id));
    tokio::fs::create_dir_all(&work_directory).await?;
    instance.give_to_instance_owner(&work_directory).await?;
    let work_directory_path = work_directory.display();

    logger.log("info", format!("Starting Db2 backup of {database}"));
    let online_backup = format!(
        "db2 backup db {database} online to {work_directory_path} compress include logs without prompting"
    );
    match instance.run_db2_command(&online_backup, logger).await? {
        (Some(0 | 2), _) => {}
        (_, output) if output.contains(ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING) => {
            logger.log(
                "warn",
                format!("{database} uses circular logging (LOGARCHMETH1 is OFF): taking an offline backup, open connections are closed while it runs"),
            );
            let quiesced = instance.quiesce(logger).await;
            let offline_backup = instance
                .run_db2_command_checked(
                    &format!("db2 deactivate db {database}; db2 backup db {database} to {work_directory_path} compress without prompting"),
                    logger,
                )
                .await;
            if quiesced {
                instance.unquiesce(logger).await;
            }
            offline_backup?;
        }
        (exit_code, output) => bail!("Db2 backup of {database} failed ({exit_code:?}): {output}"),
    }

    let mut entries = tokio::fs::read_dir(&work_directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_name().to_string_lossy().ends_with(".001") {
            logger.log("info", format!("Db2 backup of {database} completed"));
            return Ok(entry.path());
        }
    }
    bail!("Db2 reported a backup of {database} but no image was found in {work_directory_path}")
}

pub async fn restore(cfg: &DatabaseConfig, image_file: &Path, logger: &JobLogger) -> Result<()> {
    let instance = Db2Instance::new(cfg)?;
    let target_database = &instance.database;
    let image_file_name = image_file
        .file_name()
        .and_then(|name| name.to_str())
        .context("Restore file has no name")?;
    let timestamp = image_timestamp(image_file_name)?;
    let source_database = identifier(
        image_file_name.split('.').next().unwrap_or_default(),
        "backup image database",
        &cfg.name,
    )?;
    let work_directory = image_file.parent().context("Restore file has no folder")?;
    let logs_directory = work_directory.join("logs");
    let _ = tokio::fs::remove_dir_all(&logs_directory).await;
    tokio::fs::create_dir_all(&logs_directory).await?;
    instance.give_to_instance_owner(work_directory).await?;
    let (work_directory_path, logs_directory_path) =
        (work_directory.display(), logs_directory.display());

    let image_header = instance
        .run_db2_command_checked(&format!("db2ckbkp -h {}", image_file.display()), logger)
        .await?;
    let log_target_clause = if image_includes_logs(&image_header) {
        format!(" logtarget {logs_directory_path}")
    } else {
        String::new()
    };
    let into_clause = if source_database.eq_ignore_ascii_case(target_database) {
        String::new()
    } else {
        format!(" into {target_database}")
    };

    logger.log(
        "info",
        format!("Restoring Db2 image {source_database} {timestamp} into {target_database}"),
    );
    let quiesced = instance.quiesce(logger).await;
    if !quiesced {
        logger.log(
            "info",
            format!("{target_database} could not be quiesced (it may not exist yet)"),
        );
    }

    let restore_outcome = async {
        instance
            .run_db2_command_checked(
                &format!(
                    "db2 restore db {source_database} from {work_directory_path} taken at {timestamp}{into_clause}{log_target_clause} replace existing without prompting"
                ),
                logger,
            )
            .await?;
        let database_configuration = instance.run_db2_command_checked(&format!("db2 get db cfg for {target_database}"), logger).await?;
        if rollforward_pending(&database_configuration) {
            let overflow_clause = if log_target_clause.is_empty() {
                String::new()
            } else {
                format!(" overflow log path ({logs_directory_path})")
            };
            instance
                .run_db2_command_checked(
                    &format!("db2 \"rollforward db {target_database} to end of backup and complete{overflow_clause}\""),
                    logger,
                )
                .await?;
        }
        anyhow::Ok(())
    }
    .await;

    if quiesced {
        instance.unquiesce(logger).await;
    }
    restore_outcome?;
    logger.log(
        "info",
        format!("Db2 restore of {target_database} completed"),
    );
    Ok(())
}

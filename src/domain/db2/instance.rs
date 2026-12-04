use crate::domain::files::platform::is_root;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub(crate) const ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING: &str = "SQL2413N";
pub(crate) const CLP_WARNING_EXIT_CODE: i32 = 2;
const DATABASE_IN_USE: &str = "SQL1035N";
const DATABASE_IN_USE_ATTEMPTS: u32 = 10;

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

const PASSWORD_VARIABLE: &str = "DB2_PASSWORD";

pub(crate) struct Db2Instance {
    pub(crate) instance_owner: String,
    pub(crate) database: String,
    username: Option<String>,
    password: String,
    running_as_root: bool,
}

impl Db2Instance {
    pub(crate) fn new(cfg: &DatabaseConfig) -> Result<Self> {
        let instance_owner = cfg
            .options
            .get("instance")
            .and_then(|value| value.as_str())
            .unwrap_or("db2inst1");
        Ok(Self {
            instance_owner: identifier(instance_owner, "instance", &cfg.name)?,
            database: identifier(&cfg.database, "database", &cfg.name)?,
            username: (!cfg.username.is_empty())
                .then(|| identifier(&cfg.username, "username", &cfg.name))
                .transpose()?,
            password: cfg.password.clone(),
            running_as_root: is_root(),
        })
    }

    pub(crate) fn credentials_clause(&self) -> String {
        match &self.username {
            Some(username) => format!(" user {username} using \"${PASSWORD_VARIABLE}\""),
            None => String::new(),
        }
    }

    pub(crate) fn run_shell(&self, script: &str) -> Result<(Option<i32>, String)> {
        let session = format!("{script}\nstatus=$?\ndb2 terminate > /dev/null 2>&1\nexit $status");
        let script = session.as_str();
        let mut command = if self.running_as_root {
            let mut command = Command::new("su");
            if self.username.is_some() {
                command.args(["--whitelist-environment", PASSWORD_VARIABLE]);
            }
            command.args(["-", &self.instance_owner, "-c", script]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        };
        let output = command
            .env(PASSWORD_VARIABLE, &self.password)
            .output()
            .with_context(|| format!("Failed to run {script}"))?;
        let combined_output = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok((output.status.code(), combined_output.trim().to_string()))
    }

    pub(crate) fn run_db2_command(
        &self,
        script: &str,
        logger: &JobLogger,
    ) -> Result<(Option<i32>, String)> {
        let started_at = Instant::now();
        let (exit_code, output) = self.run_shell(script)?;
        let completed_with_warning = exit_code == Some(CLP_WARNING_EXIT_CODE);
        logger.log_command(
            script,
            Some(output.clone()),
            if completed_with_warning {
                Some(0)
            } else {
                exit_code
            },
            Some(started_at.elapsed().as_millis() as f64),
        );
        if completed_with_warning {
            logger.log(
                "warn",
                format!(
                    "Db2 completed with a warning: {}",
                    output.lines().next().unwrap_or_default()
                ),
            );
        }
        Ok((exit_code, output))
    }

    pub(crate) fn run_db2_command_checked(
        &self,
        script: &str,
        logger: &JobLogger,
    ) -> Result<String> {
        match self.run_db2_command(script, logger)? {
            (Some(0 | CLP_WARNING_EXIT_CODE), output) => Ok(output),
            (exit_code, output) => bail!("Db2 command failed ({exit_code:?}): {script}: {output}"),
        }
    }

    pub(crate) fn run_db2_command_when_free(
        &self,
        script: &str,
        logger: &JobLogger,
    ) -> Result<String> {
        for attempt in 1..=DATABASE_IN_USE_ATTEMPTS {
            match self.run_db2_command(script, logger)? {
                (Some(0 | CLP_WARNING_EXIT_CODE), output) => return Ok(output),
                (_, output)
                    if output.contains(DATABASE_IN_USE) && attempt < DATABASE_IN_USE_ATTEMPTS =>
                {
                    logger.log(
                        "info",
                        format!(
                            "{} is still in use, retrying in a few seconds",
                            self.database
                        ),
                    );
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
                (exit_code, output) => {
                    bail!("Db2 command failed ({exit_code:?}): {script}: {output}")
                }
            }
        }
        unreachable!()
    }

    pub(crate) fn quiesce(&self, logger: &JobLogger) -> bool {
        let database = &self.database;
        self.run_db2_command_checked(
            &format!("db2 connect to {database}{} && db2 quiesce database immediate force connections && db2 connect reset", self.credentials_clause()),
            logger,
        )
        .is_ok()
    }

    pub(crate) fn unquiesce(&self, logger: &JobLogger) {
        let database = &self.database;
        let script = format!(
            "db2 connect to {database}{} && db2 unquiesce database && db2 connect reset",
            self.credentials_clause()
        );
        if let Err(error) = self.run_db2_command_checked(&script, logger) {
            logger.log("warn", format!("Could not unquiesce {database}: {error}"));
        }
    }

    pub(crate) fn give_to_instance_owner(&self, path: &Path) -> Result<()> {
        if !self.running_as_root {
            return Ok(());
        }
        let status = Command::new("chown")
            .arg("-R")
            .arg(&self.instance_owner)
            .arg(path)
            .status()?;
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

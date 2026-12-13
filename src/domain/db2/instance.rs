use crate::domain::files::platform::is_root;
use crate::domain::mssql::native::join_server_path;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub(crate) const ONLINE_BACKUP_NEEDS_ARCHIVE_LOGGING: &str = "SQL2413N";
pub(crate) const CLP_WARNING_EXIT_CODE: i32 = 2;
const DATABASE_IN_USE: &str = "SQL1035N";
const LOGS_NOT_IN_IMAGE: &str = "SQL2581N";
const NO_LOGS_REASON: &str = "Reason code \"1\"";
const DATABASE_NOT_FOUND: [&str; 2] = ["SQL30061N", "SQL1013N"];
const DATABASE_IN_USE_ATTEMPTS: u32 = 10;

pub(crate) const DEFAULT_REMOTE_PORT: u16 = 50000;
const CONNECT_TIMEOUT_SECONDS: u32 = 15;
const HOST_CHARACTERS: &str = "._:-";
const FOLDER_CHARACTERS: &str = "_./\\:-";

fn checked(value: &str, field: &str, database_name: &str, allowed_extra: &str) -> Result<String> {
    if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || allowed_extra.contains(character))
    {
        return Ok(value.to_string());
    }
    let extra_characters = allowed_extra
        .chars()
        .map(String::from)
        .collect::<Vec<_>>()
        .join(" ");
    bail!("Db2 {field} '{value}' of {database_name} may only contain letters, digits and {extra_characters}")
}

pub(crate) fn identifier(value: &str, field: &str, database_name: &str) -> Result<String> {
    checked(value, field, database_name, "_")
}

pub(crate) fn catalog_name(generated_id: &str, host: &str, port: u16, database: &str) -> String {
    let digest = Sha256::digest(format!("{generated_id}|{host}|{port}|{database}").as_bytes());
    format!("PB{}", hex::encode_upper(&digest[..3]))
}

pub(crate) fn image_timestamp(image_file_name: &str) -> Result<&str> {
    image_file_name
        .strip_suffix(".tar.gz")
        .unwrap_or(image_file_name)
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

pub(crate) fn logs_missing(output: &str) -> bool {
    output.contains(LOGS_NOT_IN_IMAGE) && output.contains(NO_LOGS_REASON)
}

pub(crate) fn database_not_found(output: &str) -> bool {
    DATABASE_NOT_FOUND.iter().any(|code| output.contains(code))
}

pub(crate) fn rollforward_pending(database_configuration: &str) -> bool {
    database_configuration
        .lines()
        .find(|line| line.trim_start().starts_with("Rollforward pending"))
        .and_then(|line| line.rsplit('=').next())
        .is_some_and(|value| value.trim() != "NO")
}

const PASSWORD_VARIABLE: &str = "DB2_PASSWORD";

pub(crate) struct Remote {
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) server_dir: String,
    pub(crate) agent_dir: PathBuf,
}

impl Remote {
    fn from_config(cfg: &DatabaseConfig, database: &str) -> Result<Option<Self>> {
        let host = cfg.host.trim();
        if host.is_empty() {
            return Ok(None);
        }
        let host = checked(host, "host", &cfg.name, HOST_CHARACTERS)?;
        for (field, value) in [("username", &cfg.username), ("password", &cfg.password)] {
            if value.is_empty() {
                bail!("Db2 {} reaches the remote server {host}: set its {field}", cfg.name);
            }
        }
        let folder = |option: &str| -> Result<String> {
            let value = cfg
                .options
                .get(option)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim();
            if value.is_empty() {
                bail!(
                    "Db2 {} reaches the remote server {host}: set {option}, the folder shared with that server",
                    cfg.name
                );
            }
            checked(value, option, &cfg.name, FOLDER_CHARACTERS)
        };
        let server_dir = folder("bak_server_path")?;
        let agent_dir = PathBuf::from(folder("bak_agent_path")?);
        let port = if cfg.port == 0 { DEFAULT_REMOTE_PORT } else { cfg.port };
        Ok(Some(Self {
            name: catalog_name(&cfg.generated_id, &host, port, database),
            host,
            port,
            server_dir,
            agent_dir,
        }))
    }
}

pub(crate) struct Db2Instance {
    pub(crate) instance_owner: String,
    pub(crate) database: String,
    pub(crate) remote: Option<Remote>,
    pub(crate) work_name: String,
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
        let database = identifier(&cfg.database, "database", &cfg.name)?;
        Ok(Self {
            instance_owner: identifier(instance_owner, "instance", &cfg.name)?,
            remote: Remote::from_config(cfg, &database)?,
            database,
            work_name: format!("{}_db2", cfg.generated_id),
            username: (!cfg.username.is_empty())
                .then(|| identifier(&cfg.username, "username", &cfg.name))
                .transpose()?,
            password: cfg.password.clone(),
            running_as_root: is_root(),
        })
    }

    pub(crate) fn alias(&self) -> &str {
        self.remote
            .as_ref()
            .map_or(self.database.as_str(), |remote| remote.name.as_str())
    }

    pub(crate) fn catalog_script(&self) -> String {
        let Some(remote) = &self.remote else {
            return String::new();
        };
        let (name, host, port, database) = (&remote.name, &remote.host, remote.port, &self.database);
        format!(
            "export DB2TCP_CLIENT_CONTIMEOUT={CONNECT_TIMEOUT_SECONDS}\ndb2 catalog tcpip node {name} remote {host} server {port} > /dev/null 2>&1\ndb2 catalog db {database} as {name} at node {name} > /dev/null 2>&1\ndb2 terminate > /dev/null 2>&1\n"
        )
    }

    pub(crate) fn attach_clause(&self) -> String {
        match (&self.remote, &self.username) {
            (Some(remote), Some(username)) => format!(
                "db2 attach to {} user {username} using \"${PASSWORD_VARIABLE}\" > /dev/null && ",
                remote.name
            ),
            _ => String::new(),
        }
    }

    pub(crate) fn work_dir(&self, local_parent: &Path) -> PathBuf {
        match &self.remote {
            Some(remote) => remote.agent_dir.join(&self.work_name),
            None => local_parent.join(&self.work_name),
        }
    }

    pub(crate) fn path_arg(&self, agent_path: &Path) -> Result<String> {
        if agent_path.to_string_lossy().contains('\'') {
            bail!("{} contains a quote, which Db2 commands cannot take", agent_path.display());
        }
        let Some(remote) = &self.remote else {
            return Ok(format!("'{}'", agent_path.display()));
        };
        let relative = agent_path.strip_prefix(&remote.agent_dir).with_context(|| {
            format!(
                "{} is not inside the shared folder {}",
                agent_path.display(),
                remote.agent_dir.display()
            )
        })?;
        let server_path = relative
            .components()
            .fold(remote.server_dir.clone(), |directory, component| {
                join_server_path(&directory, &component.as_os_str().to_string_lossy())
            });
        Ok(format!("'{server_path}'"))
    }

    pub(crate) fn credentials_clause(&self) -> String {
        match &self.username {
            Some(username) => format!(" user {username} using \"${PASSWORD_VARIABLE}\""),
            None => String::new(),
        }
    }

    pub(crate) fn run_shell(&self, script: &str) -> Result<(Option<i32>, String)> {
        let session = format!(
            "{}{script}\nstatus=$?\ndb2 terminate > /dev/null 2>&1\nexit $status",
            self.catalog_script()
        );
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

    pub(crate) fn quiesce(&self, logger: &JobLogger) -> Result<()> {
        let database = self.alias();
        self.run_db2_command_checked(
            &format!("db2 connect to {database}{} && db2 quiesce database immediate force connections && db2 connect reset", self.credentials_clause()),
            logger,
        )
        .map(|_| ())
    }

    pub(crate) fn unquiesce(&self, logger: &JobLogger) {
        let database = self.alias();
        let script = format!(
            "db2 connect to {database}{} && db2 unquiesce database && db2 connect reset",
            self.credentials_clause()
        );
        if let Err(error) = self.run_db2_command_checked(&script, logger) {
            logger.log("warn", format!("Could not unquiesce {database}: {error}"));
        }
    }

    pub(crate) fn prepare_dir(&self, path: &Path) -> Result<()> {
        if self.remote.is_some() {
            return open_to_server(path, 0o777);
        }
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

pub(crate) fn remove_work_dir(path: &Path, logger: &JobLogger) {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => logger.log(
            "warn",
            format!("Could not remove {}, the next job empties it: {error}", path.display()),
        ),
        _ => {}
    }
}

pub(crate) fn make_readable(path: &Path) -> Result<()> {
    open_to_server(path, 0o644)
}

#[cfg(unix)]
fn open_to_server(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("Cannot open {} to the Db2 server", path.display()))
}

#[cfg(not(unix))]
fn open_to_server(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

pub(super) fn build_backup_command(cfg: &DatabaseConfig, file_path: &Path) -> Command {
    let mut cmd = Command::new("valkey-cli");
    cmd.arg("-h")
        .arg(&cfg.host)
        .arg("-p")
        .arg(cfg.port.to_string());

    if !cfg.username.is_empty() {
        cmd.arg("--user").arg(&cfg.username);
    }
    if !cfg.password.is_empty() {
        cmd.env("REDISCLI_AUTH", &cfg.password);
    }
    cmd.arg("--rdb").arg(file_path);
    cmd
}

pub async fn run(
    cfg: DatabaseConfig,
    backup_dir: PathBuf,
    file_extension: &'static str,
    logger: Arc<JobLogger>,
) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        logger.log(
            "info",
            format!("Starting Valkey backup for database {}", cfg.name),
        );

        let file_path = backup_dir.join(format!("{}{}", cfg.generated_id, file_extension));

        let mut cmd = build_backup_command(&cfg, &file_path);

        logger.log("info", format!("Running valkey-cli --rdb for {}", cfg.name));

        let start = Instant::now();
        let output = cmd.output().context("Valkey backup command failed")?;
        let duration_ms = start.elapsed().as_millis() as f64;
        let exit_code = output.status.code().unwrap_or(-1);

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);

        if !output.status.success() {
            if stderr.contains("NOAUTH") {
                logger.log(
                    "error",
                    format!(
                        "Valkey backup failed for {}: Authentication required (NOAUTH)",
                        cfg.name
                    ),
                );
                logger.log_command(
                    "valkey-cli",
                    Some("Authentication required (NOAUTH)".into()),
                    Some(exit_code),
                    Some(duration_ms),
                );
                anyhow::bail!(
                    "Valkey backup failed for {}: Authentication required",
                    cfg.name
                );
            } else {
                logger.log(
                    "error",
                    format!("Valkey backup failed for {}: {}", cfg.name, stderr),
                );
                logger.log_command(
                    "valkey-cli",
                    Some(stderr.to_string()),
                    Some(exit_code),
                    Some(duration_ms),
                );
                anyhow::bail!("Valkey backup failed for {}: {}", cfg.name, stderr);
            }
        }

        logger.log_command(
            "valkey-cli",
            if stdout.is_empty() {
                None
            } else {
                Some(stdout.to_string())
            },
            Some(0),
            Some(duration_ms),
        );
        logger.log("info", format!("Valkey backup completed for {}", cfg.name));

        Ok(file_path)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::config::DbType;

    #[test]
    fn password_goes_through_env_only_when_set() {
        let cfg = DatabaseConfig {
            name: "n".into(),
            database: "0".into(),
            db_type: DbType::Valkey,
            username: "u".into(),
            password: "s3cret".into(),
            port: 1,
            host: "h".into(),
            generated_id: "g".into(),
            path: "".into(),
            max_packet_size: "".into(),
            volume_name: "".into(),
            container_name: None,
            options: std::collections::HashMap::new(),
        };
        let std_cmd = build_backup_command(&cfg, Path::new("/tmp/x.rdb"));
        let args: Vec<_> = std_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "s3cret" || arg == "-a"));
        assert!(args.contains(&"--user".to_string()));
        assert!(
            std_cmd
                .get_envs()
                .any(|(key, value)| key == "REDISCLI_AUTH"
                    && value.is_some_and(|value| value == "s3cret"))
        );

        let open_cfg = DatabaseConfig {
            password: "".into(),
            ..cfg
        };
        let open_std_cmd = build_backup_command(&open_cfg, Path::new("/tmp/x.rdb"));
        assert!(!open_std_cmd.get_args().any(|arg| arg == "-a"));
        assert!(!open_std_cmd.get_envs().any(|(key, _)| key == "REDISCLI_AUTH"));
    }
}

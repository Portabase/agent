use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use tracing::{debug, info, error};

pub(super) fn build_ping_command(cfg: &DatabaseConfig) -> Command {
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

    cmd.arg("PING");
    cmd.kill_on_drop(true);
    cmd
}

pub async fn run(cfg: DatabaseConfig) -> Result<bool> {
    let mut cmd = build_ping_command(&cfg);

    debug!(
        "Command Ping Valkey: {:?}",
        cmd.as_std().get_args().collect::<Vec<_>>()
    );

    let result = timeout(Duration::from_secs(10), cmd.output()).await;

    match result {
        Ok(output) => {
            let output = output.context("Failed to execute valkey-cli")?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            
            if stderr.contains("NOAUTH") {
                error!("Valkey authentication failed (NOAUTH required)");
                return Ok(false);
            }

            if !output.status.success() {
                error!("Valkey command failed with status: {:?}", output.status);
                return Ok(false);
            }

            Ok(stdout.contains("PONG"))
        }
        Err(_) => {
            info!("Timeout connecting to Valkey at {}:{}", cfg.host, cfg.port);
            Ok(false)
        }
    }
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
        let cmd = build_ping_command(&cfg);
        let std_cmd = cmd.as_std();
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
        let open_cmd = build_ping_command(&open_cfg);
        let open_std_cmd = open_cmd.as_std();
        assert!(!open_std_cmd.get_args().any(|arg| arg == "-a"));
        assert!(!open_std_cmd.get_envs().any(|(key, _)| key == "REDISCLI_AUTH"));
    }
}

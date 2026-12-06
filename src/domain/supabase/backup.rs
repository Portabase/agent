use super::connection::{
    DUMP_FILES, postgres_binaries, remote_url_without_password, supabase_cli,
    without_password_export,
};
use crate::services::backup::logger::JobLogger;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

pub async fn run(
    cfg: DatabaseConfig,
    backup_dir: PathBuf,
    file_extension: &'static str,
    logger: Arc<JobLogger>,
) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        logger.log("info", format!("Starting Supabase backup for {}", cfg.name));

        let postgres_binaries = postgres_binaries(&cfg)?;
        let search_path = format!(
            "{}:{}",
            postgres_binaries.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let dump_dir = backup_dir.join(format!("{}_supabase", cfg.generated_id));
        std::fs::create_dir_all(&dump_dir)
            .with_context(|| format!("Failed to create dump directory {}", dump_dir.display()))?;

        for (file_name, flags) in DUMP_FILES {
            dump(
                &cfg,
                flags,
                &search_path,
                &dump_dir.join(file_name),
                &logger,
            )?;
        }

        let archive_path = backup_dir.join(format!("{}{}", cfg.generated_id, file_extension));
        let encoder = flate2::write::GzEncoder::new(
            std::fs::File::create(&archive_path)?,
            flate2::Compression::default(),
        );
        let mut archive = tar::Builder::new(encoder);
        archive.append_dir_all(".", &dump_dir)?;
        archive.into_inner()?.finish()?;
        std::fs::remove_dir_all(&dump_dir)?;

        logger.log("info", format!("Supabase backup finished for {}", cfg.name));
        Ok(archive_path)
    })
    .await?
}

fn dump(
    cfg: &DatabaseConfig,
    flags: &[&str],
    search_path: &str,
    destination: &Path,
    logger: &JobLogger,
) -> Result<()> {
    let command_label = format!(
        "supabase db dump --dry-run {} | bash > {}",
        flags.join(" "),
        destination.display()
    );
    let started_at = Instant::now();

    let script_output = Command::new(supabase_cli())
        .args([
            "db",
            "dump",
            &format!("--remote={}", remote_url_without_password(cfg)),
            "--dry-run",
        ])
        .args(flags)
        .output()
        .context("Failed to run the Supabase CLI: install it or set SUPABASE_CLI")?;
    if !script_output.status.success() {
        let stderr = String::from_utf8_lossy(&script_output.stderr).to_string();
        logger.log_command(
            &command_label,
            Some(stderr.clone()),
            script_output.status.code(),
            Some(started_at.elapsed().as_millis() as f64),
        );
        anyhow::bail!(
            "supabase db dump --dry-run failed for {}: {}",
            cfg.name,
            stderr.trim()
        );
    }
    let script = without_password_export(&String::from_utf8_lossy(&script_output.stdout));

    let mut shell = Command::new("bash")
        .arg("-s")
        .env("PATH", search_path)
        .env("PGPASSWORD", &cfg.password)
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(destination)?)
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to start bash for the Supabase dump script")?;
    shell
        .stdin
        .take()
        .context("bash has no stdin")?
        .write_all(script.as_bytes())?;
    let output = shell.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let duration_ms = started_at.elapsed().as_millis() as f64;

    if !output.status.success() {
        logger.log_command(
            &command_label,
            Some(stderr.clone()),
            output.status.code(),
            Some(duration_ms),
        );
        anyhow::bail!("Supabase dump failed for {}: {}", cfg.name, stderr.trim());
    }
    logger.log_command(
        &command_label,
        if stderr.is_empty() {
            None
        } else {
            Some(stderr)
        },
        Some(0),
        Some(duration_ms),
    );
    Ok(())
}

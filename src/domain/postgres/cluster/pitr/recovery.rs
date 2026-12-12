use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn settings(target_at: Option<DateTime<Utc>>) -> String {
    let mut settings = String::from(
        "restore_command = 'false'\narchive_mode = 'off'\nrecovery_target_action = 'promote'\nrecovery_target_timeline = 'latest'\n",
    );
    if let Some(target) = target_at {
        settings.push_str(&format!(
            "recovery_target_time = '{}'\n",
            target.format("%Y-%m-%d %H:%M:%S%.6f+00")
        ));
    }
    settings
}

pub fn apply(
    data_dir: &Path,
    segments: &[PathBuf],
    target_at: Option<DateTime<Utc>>,
) -> Result<()> {
    let wal_dir = data_dir.join("pg_wal");
    for segment in segments {
        let name = segment
            .file_name()
            .with_context(|| format!("{} is not a WAL file", segment.display()))?;
        fs::rename(segment, wal_dir.join(name)).with_context(|| {
            format!(
                "could not move {} into {}",
                segment.display(),
                wal_dir.display()
            )
        })?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("postgresql.auto.conf"))?
        .write_all(settings(target_at).as_bytes())?;
    File::create(data_dir.join("recovery.signal"))?;
    Ok(())
}

use super::spool::Segment;
use super::waldump::last_commit;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn settings(target_at: Option<DateTime<Utc>>) -> String {
    let mut settings = String::from(
        "restore_command = 'exit 1'\narchive_mode = 'off'\nrecovery_target_action = 'promote'\nrecovery_target_timeline = 'latest'\n",
    );
    if let Some(target) = target_at {
        settings.push_str(&format!(
            "recovery_target_time = '{}'\n",
            target.format("%Y-%m-%d %H:%M:%S%.6f+00")
        ));
    }
    settings
}

pub async fn replay_target(
    bin_dir: &Path,
    segments: &[Segment],
    target_at: Option<DateTime<Utc>>,
) -> Result<Option<DateTime<Utc>>> {
    let Some(target) = target_at else {
        return Ok(None);
    };
    let last_archived_commit = last_commit(bin_dir, segments).await?;
    Ok((!last_archived_commit.is_some_and(|commit| commit <= target)).then_some(target))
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
    let auto_conf = data_dir.join("postgresql.auto.conf");
    let unterminated = fs::read(&auto_conf)
        .is_ok_and(|content| content.last().is_some_and(|last| *last != b'\n'));
    let mut appended = settings(target_at);
    if unterminated {
        appended.insert(0, '\n');
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&auto_conf)?
        .write_all(appended.as_bytes())?;
    File::create(data_dir.join("recovery.signal"))?;
    Ok(())
}

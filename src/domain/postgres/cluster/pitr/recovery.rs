use super::position::{format_lsn, parse_segment_file_name, segment_file_name, segment_start};
use super::spool::{Segment, complete_segments, contiguous_run};
use super::waldump::last_commit;
use anyhow::{Context, Result, bail, ensure};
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

pub async fn extract_segments(archive: PathBuf, segments_dir: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        tar::Archive::new(zstd::Decoder::new(File::open(&archive)?)?)
            .unpack(&segments_dir)
            .with_context(|| format!("could not extract {}", archive.display()))
    })
    .await?
}

pub fn archived_segments(
    segments_dir: &Path,
    declared: Option<(u64, u64)>,
) -> Result<Vec<Segment>> {
    let mut wal_files = Vec::new();
    for entry in fs::read_dir(segments_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let metadata = entry.metadata()?;
        if metadata.is_file() && parse_segment_file_name(&name, 1).is_some() {
            wal_files.push((name, metadata.len()));
        }
    }
    wal_files.sort();
    let Some((first_name, segment_size)) = wal_files.first().cloned() else {
        if let Some((start, end)) = declared {
            bail!(missing_range(start, end));
        }
        return Ok(Vec::new());
    };
    ensure!(
        segment_size.is_power_of_two(),
        "{first_name} is not a WAL segment"
    );
    if let Some((name, size)) = wal_files.iter().find(|(_, size)| *size != segment_size) {
        bail!("WAL file {name} is {size} bytes instead of {segment_size}; restore refused");
    }
    let segments = complete_segments(segments_dir, segment_size)?;
    let run = contiguous_run(&segments, None, segment_size);
    let (Some(first), Some(last)) = (run.first(), run.last()) else {
        return Ok(segments);
    };
    if run.len() < segments.len() {
        bail!(
            "WAL file {} is missing from the archived WAL; restore refused",
            segment_file_name(last.timeline, last.start + segment_size, segment_size)
        );
    }
    if let Some((start, end)) = declared {
        let start = segment_start(start, segment_size);
        let reached = last.start + segment_size;
        if first.start > start {
            bail!(missing_range(start, first.start));
        }
        if reached < end {
            bail!(missing_range(reached, end));
        }
    }
    Ok(segments)
}

fn missing_range(from: u64, to: u64) -> String {
    format!(
        "WAL from {} to {} is missing from the archived WAL; restore refused",
        format_lsn(from),
        format_lsn(to)
    )
}

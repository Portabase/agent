use super::spool::Segment;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use std::path::Path;
use tokio::process::Command;
use tracing::debug;

fn offset_seconds(zone: &str) -> Option<i64> {
    match zone {
        "UTC" | "GMT" => Some(0),
        _ => {
            let sign = match zone.chars().next()? {
                '+' => 1,
                '-' => -1,
                _ => return None,
            };
            let (hours, minutes) = match zone[1..].split_once(':') {
                Some((hours, minutes)) => (hours, minutes),
                None => (&zone[1..], "0"),
            };
            Some(sign * (hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60))
        }
    }
}

fn parse_commit_time(description: &str) -> Option<DateTime<Utc>> {
    let stamp = match description.split_once(' ')? {
        ("COMMIT" | "ABORT", stamp) => stamp,
        ("COMMIT_PREPARED" | "ABORT_PREPARED", prepared) => prepared.split_once(": ")?.1,
        _ => return None,
    };
    let mut fields = stamp.split_whitespace();
    let date = fields.next()?;
    let time = fields.next()?;
    let zone = fields.next()?.trim_end_matches(';');
    let local = NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S%.f").ok()?;
    Some(local.and_utc() - chrono::Duration::seconds(offset_seconds(zone)?))
}

pub fn parse_last_commit(output: &str) -> Option<DateTime<Utc>> {
    output
        .lines()
        .filter_map(|line| parse_commit_time(line.split_once("desc: ")?.1))
        .max()
}

pub async fn last_commit(bin_dir: &Path, run: &[Segment]) -> Result<Option<DateTime<Utc>>> {
    let waldump = bin_dir.join("pg_waldump");
    for segment in run.iter().rev() {
        let output = Command::new(&waldump)
            .arg("--rmgr=Transaction")
            .arg(&segment.path)
            .env("TZ", "UTC")
            .output()
            .await
            .with_context(|| format!("Cannot run {}", waldump.display()))?;
        if let Some(commit) = parse_last_commit(&String::from_utf8_lossy(&output.stdout)) {
            return Ok(Some(commit));
        }
        if !output.status.success() {
            debug!(
                "pg_waldump found no commit in {} ({}): {}",
                segment.path.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    Ok(None)
}

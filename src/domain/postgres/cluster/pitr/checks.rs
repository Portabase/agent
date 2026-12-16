use crate::domain::postgres::cluster::physical::checks as physical_checks;
use crate::domain::postgres::connection::{connect, select_pg_path};
use crate::domain::postgres::tls::libpq_env;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, anyhow, bail};
use std::path::Path;
use thiserror::Error;
use tokio::process::Command;

const GIB: u64 = 1024 * 1024 * 1024;
const MIN_SLOT_LIMIT_GB: u64 = 10;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct RequirementError(pub String);

fn requirement_unless_unreachable(error: anyhow::Error) -> anyhow::Error {
    let unreachable = error.chain().any(|cause| {
        cause.is::<tokio_postgres::Error>() || cause.is::<std::io::Error>()
    });
    if unreachable {
        error
    } else {
        RequirementError(format!("{error:#}")).into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFacts {
    pub major: u32,
    pub system_identifier: u64,
    pub timeline: u32,
    pub segment_size: u64,
}

pub fn proposed_slot_limit_gb(total_bytes: u64) -> u64 {
    total_bytes.div_ceil(4 * GIB).max(MIN_SLOT_LIMIT_GB)
}

pub fn quote_identifier(name: &str) -> String {
    let bare = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        });
    match bare {
        true => name.to_string(),
        false => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

pub fn segment_size(setting: i64) -> Result<u64> {
    u64::try_from(setting)
        .ok()
        .filter(|size| size.is_power_of_two())
        .ok_or_else(|| {
            RequirementError(format!(
                "Unsupported wal_segment_size {setting}: it must be a power of two"
            ))
            .into()
        })
}

fn conninfo_value(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

async fn identify_system(cfg: &DatabaseConfig, major: u32) -> Result<(u64, u32)> {
    let psql = select_pg_path(&major.to_string()).join("psql");
    let conninfo = format!(
        "host={} port={} user={} dbname={} replication=true",
        conninfo_value(&cfg.host),
        cfg.port,
        conninfo_value(&cfg.username),
        conninfo_value(&cfg.database),
    );
    let output = Command::new(&psql)
        .args(["-w", "-At", "-c", "IDENTIFY_SYSTEM", &conninfo])
        .env("PGPASSWORD", &cfg.password)
        .envs(libpq_env(cfg))
        .output()
        .await
        .with_context(|| format!("Cannot run {}", psql.display()))?;
    if !output.status.success() {
        bail!(
            "IDENTIFY_SYSTEM failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut fields = stdout.trim().split('|');
    let system_identifier = fields
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| anyhow!("Unexpected IDENTIFY_SYSTEM output: {}", stdout.trim()))?;
    let timeline = fields
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| anyhow!("Unexpected IDENTIFY_SYSTEM output: {}", stdout.trim()))?;
    Ok((system_identifier, timeline))
}

pub async fn check_waldump(bin_dir: &Path, major: u32) -> Result<()> {
    let waldump = bin_dir.join("pg_waldump");
    let failure = match Command::new(&waldump).arg("--version").output().await {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => match String::from_utf8_lossy(&output.stderr).trim() {
            "" => output.status.to_string(),
            stderr => stderr.to_string(),
        },
        Err(error) => error.to_string(),
    };
    Err(RequirementError(format!(
        "pg_waldump {major} is missing ({path}); install the PostgreSQL {major} server tools or use the Docker image: {failure}",
        path = waldump.display()
    ))
    .into())
}

pub async fn preflight(cfg: &DatabaseConfig) -> Result<StreamFacts> {
    let physical = physical_checks::preflight(cfg)
        .await
        .map_err(requirement_unless_unreachable)?;
    let client = connect(cfg).await?;
    let row = client
        .query_one(
            "SELECT current_setting('max_slot_wal_keep_size') = '-1', \
             has_function_privilege('pg_switch_wal()', 'EXECUTE'), \
             (SELECT setting::bigint FROM pg_settings WHERE name = 'wal_segment_size'), \
             (SELECT coalesce(sum(pg_database_size(oid)), 0)::bigint \
              FROM pg_database WHERE has_database_privilege(oid, 'CONNECT'))",
            &[],
        )
        .await?;

    if row.try_get::<_, bool>(0)? {
        let total_bytes: i64 = row.try_get(3)?;
        return Err(RequirementError(format!(
            "max_slot_wal_keep_size is -1 (unlimited): a stopped agent could let the replication slot fill the server's disk. Run: ALTER SYSTEM SET max_slot_wal_keep_size = '{}GB'; SELECT pg_reload_conf();",
            proposed_slot_limit_gb(total_bytes.max(0) as u64)
        ))
        .into());
    }
    if !row.try_get::<_, bool>(1)? {
        return Err(RequirementError(format!(
            "The role {} cannot force a WAL switch. Run in database {}: GRANT EXECUTE ON FUNCTION pg_switch_wal() TO {};",
            cfg.username,
            cfg.database,
            quote_identifier(&cfg.username)
        ))
        .into());
    }
    let segment_size = segment_size(row.try_get(2)?)?;

    check_waldump(&select_pg_path(&physical.major.to_string()), physical.major).await?;

    let (system_identifier, timeline) = identify_system(cfg, physical.major).await?;
    Ok(StreamFacts {
        major: physical.major,
        system_identifier,
        timeline,
        segment_size,
    })
}

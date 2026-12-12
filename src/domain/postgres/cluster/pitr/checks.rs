use crate::domain::postgres::cluster::physical::checks as physical_checks;
use crate::domain::postgres::connection::{connect, select_pg_path};
use crate::domain::postgres::tls::libpq_env;
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, anyhow, bail};
use thiserror::Error;
use tokio::process::Command;

const GIB: u64 = 1024 * 1024 * 1024;
const MIN_SLOT_LIMIT_GB: u64 = 10;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct RequirementError(String);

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
            "The role {user} cannot force a WAL switch. Run: GRANT EXECUTE ON FUNCTION pg_switch_wal() TO {user};",
            user = cfg.username
        ))
        .into());
    }
    let segment_size: i64 = row.try_get(2)?;
    if segment_size <= 0 || (segment_size & (segment_size - 1)) != 0 {
        return Err(RequirementError(format!(
            "Unsupported wal_segment_size {segment_size}: it must be a power of two"
        ))
        .into());
    }

    let waldump = select_pg_path(&physical.major.to_string()).join("pg_waldump");
    if !waldump.is_file() {
        return Err(RequirementError(format!(
            "pg_waldump {major} is missing ({path}); install the PostgreSQL {major} server tools or use the Docker image",
            major = physical.major,
            path = waldump.display()
        ))
        .into());
    }

    let (system_identifier, timeline) = identify_system(cfg, physical.major).await?;
    Ok(StreamFacts {
        major: physical.major,
        system_identifier,
        timeline,
        segment_size: segment_size as u64,
    })
}

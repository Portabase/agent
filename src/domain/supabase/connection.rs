use crate::domain::postgres::connection::{select_pg_path, server_version};
use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use std::path::PathBuf;

pub(crate) const DUMP_FILES: [(&str, &[&str]); 3] = [
    ("roles.sql", &["--role-only"]),
    ("schema.sql", &[]),
    (
        "data.sql",
        &[
            "--data-only",
            "--use-copy",
            "-x",
            "storage.buckets_vectors",
            "-x",
            "storage.vector_indexes",
        ],
    ),
];

pub(crate) fn supabase_cli() -> String {
    std::env::var("SUPABASE_CLI").unwrap_or_else(|_| "supabase".to_string())
}

pub(crate) fn remote_url_without_password(cfg: &DatabaseConfig) -> String {
    format!(
        "postgresql://{}@{}:{}/{}",
        utf8_percent_encode(&cfg.username, NON_ALPHANUMERIC),
        cfg.host,
        cfg.port,
        utf8_percent_encode(&cfg.database, NON_ALPHANUMERIC)
    )
}

pub(crate) fn without_password_export(script: &str) -> String {
    script
        .lines()
        .filter(|line| !line.trim_start().starts_with("export PGPASSWORD="))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn postgres_binaries(cfg: &DatabaseConfig) -> Result<PathBuf> {
    let version = futures::executor::block_on(server_version(cfg))
        .context("Cannot read the Supabase Postgres version")?;
    Ok(select_pg_path(&version))
}

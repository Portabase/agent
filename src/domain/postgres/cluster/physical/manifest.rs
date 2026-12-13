use crate::domain::postgres::cluster::pitr::position::parse_lsn;
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use std::io::{Read, Write};

pub fn encode(raw: &[u8]) -> Result<String> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw)?;
    Ok(STANDARD.encode(encoder.finish()?))
}

pub fn decode(encoded: &str) -> Result<Vec<u8>> {
    let compressed = STANDARD
        .decode(encoded)
        .context("manifest is not valid base64")?;
    let mut raw = Vec::new();
    GzDecoder::new(compressed.as_slice())
        .read_to_end(&mut raw)
        .context("manifest is not valid gzip")?;
    Ok(raw)
}

pub fn system_identifier(raw: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()?
        .get("System-Identifier")?
        .as_u64()
}

pub fn wal_range(raw: &[u8]) -> Result<(u32, u64, u64)> {
    let manifest: serde_json::Value =
        serde_json::from_slice(raw).context("manifest is not valid JSON")?;
    let range = manifest
        .get("WAL-Ranges")
        .and_then(|ranges| ranges.as_array())
        .and_then(|ranges| ranges.last())
        .context("manifest has no WAL-Ranges")?;
    let timeline = range
        .get("Timeline")
        .and_then(|value| value.as_u64())
        .context("WAL range has no Timeline")?;
    let lsn_field = |name: &str| -> Result<u64> {
        parse_lsn(
            range
                .get(name)
                .and_then(|value| value.as_str())
                .with_context(|| format!("WAL range has no {name}"))?,
        )
    };
    Ok((
        u32::try_from(timeline).context("WAL range Timeline is out of range")?,
        lsn_field("Start-LSN")?,
        lsn_field("End-LSN")?,
    ))
}

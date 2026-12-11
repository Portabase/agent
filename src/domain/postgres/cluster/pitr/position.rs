use anyhow::{anyhow, Result};

const LSN_HIGH_UNIT: u64 = 0x1_0000_0000;

pub fn parse_lsn(text: &str) -> Result<u64> {
    let (high, low) = text
        .split_once('/')
        .ok_or_else(|| anyhow!("invalid LSN: {text}"))?;
    let high = u32::from_str_radix(high, 16).map_err(|_| anyhow!("invalid LSN: {text}"))?;
    let low = u32::from_str_radix(low, 16).map_err(|_| anyhow!("invalid LSN: {text}"))?;
    Ok((u64::from(high) << 32) | u64::from(low))
}

pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF)
}

pub fn segment_start(lsn: u64, segment_size: u64) -> u64 {
    lsn - lsn % segment_size
}

pub fn segment_file_name(timeline: u32, lsn: u64, segment_size: u64) -> String {
    format!(
        "{:08X}{:08X}{:08X}",
        timeline,
        lsn / LSN_HIGH_UNIT,
        (lsn % LSN_HIGH_UNIT) / segment_size
    )
}

pub fn parse_segment_file_name(name: &str, segment_size: u64) -> Option<(u32, u64)> {
    if name.len() != 24 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let timeline = u32::from_str_radix(&name[0..8], 16).ok()?;
    let high = u64::from_str_radix(&name[8..16], 16).ok()?;
    let index = u64::from_str_radix(&name[16..24], 16).ok()?;
    if index >= LSN_HIGH_UNIT / segment_size {
        return None;
    }
    Some((timeline, high * LSN_HIGH_UNIT + index * segment_size))
}

pub fn lineage(system_identifier: u64, timeline: u32) -> String {
    format!("{system_identifier}:{timeline}")
}

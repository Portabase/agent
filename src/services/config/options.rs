use super::models::DatabaseConfig;
use std::collections::HashMap;

pub const FILES_METHODS: [&str; 4] = ["archive", "snapshot", "sync", "copy"];

pub fn files_method(cfg: &DatabaseConfig) -> &'static str {
    match cfg.options.get("method").and_then(|v| v.as_str()) {
        Some("snapshot") => "snapshot",
        Some("sync") => "sync",
        Some("copy") => "copy",
        _ => "archive",
    }
}

pub const CLUSTER_METHODS: [&str; 2] = ["archive", "physical"];

pub fn cluster_method(cfg: &DatabaseConfig) -> &'static str {
    match cfg.options.get("method").and_then(|v| v.as_str()) {
        Some("physical") => "physical",
        _ => "archive",
    }
}

pub fn full_every_days(cfg: &DatabaseConfig) -> u32 {
    cfg.options
        .get("full_every_days")
        .and_then(|v| v.as_u64())
        .and_then(|days| u32::try_from(days).ok())
        .filter(|days| *days >= 1)
        .unwrap_or(7)
}

pub fn pitr_enabled(cfg: &DatabaseConfig) -> bool {
    cfg.options.get("pitr").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn log_ship_seconds(cfg: &DatabaseConfig) -> u64 {
    cfg.options
        .get("log_ship_seconds")
        .and_then(|v| v.as_u64())
        .filter(|seconds| (10..=3600).contains(seconds))
        .unwrap_or(60)
}

pub fn validate_cluster_options(source_type: &str, name: &str, options: Option<&HashMap<String, serde_json::Value>>) -> Result<(), String> {
    if let Some(method) = options.and_then(|options| options.get("method")) {
        if !method.as_str().is_some_and(|m| CLUSTER_METHODS.contains(&m)) {
            return Err(format!(
                "Unknown method {method} for {source_type} source '{}' (expected archive or physical)",
                name
            ));
        }
    }
    if let Some(days) = options.and_then(|options| options.get("full_every_days")) {
        if !days.as_u64().is_some_and(|days| (1..=u32::MAX as u64).contains(&days)) {
            return Err(format!(
                "Invalid full_every_days {days} for {source_type} source '{}' (expected a whole number >= 1)",
                name
            ));
        }
    }
    if let Some(pitr) = options.and_then(|options| options.get("pitr")) {
        let Some(enabled) = pitr.as_bool() else {
            return Err(format!(
                "Invalid pitr {pitr} for {source_type} source '{name}' (expected true or false)"
            ));
        };
        if enabled {
            if source_type != "postgresql-cluster" {
                return Err(format!("pitr is only available for postgresql-cluster sources ('{name}')"));
            }
            let physical = options
                .and_then(|options| options.get("method"))
                .and_then(|method| method.as_str())
                == Some("physical");
            if !physical {
                return Err(format!("pitr needs method physical for {source_type} source '{name}'"));
            }
        }
    }
    if let Some(seconds) = options.and_then(|options| options.get("log_ship_seconds")) {
        if !seconds.as_u64().is_some_and(|seconds| (10..=3600).contains(&seconds)) {
            return Err(format!(
                "Invalid log_ship_seconds {seconds} for {source_type} source '{name}' (expected a whole number between 10 and 3600)"
            ));
        }
    }
    Ok(())
}

pub fn list_option_args(cfg: &DatabaseConfig, flags: &[(&'static str, &str)]) -> (Vec<String>, Vec<&'static str>) {
    let mut args = Vec::new();
    let mut invalid = Vec::new();
    for &(key, flag) in flags {
        match cfg.options.get(key).map(|v| v.as_array()) {
            None => {}
            Some(Some(items)) => args.extend(
                items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("{flag}={p}")),
            ),
            Some(None) => invalid.push(key),
        }
    }
    (args, invalid)
}

pub fn validate_files_options(name: &str, options: Option<&HashMap<String, serde_json::Value>>) -> Result<(), String> {
    if let Some(method) = options.and_then(|options| options.get("method")) {
        if !method.as_str().is_some_and(|m| FILES_METHODS.contains(&m)) {
            return Err(format!(
                "Unknown method {method} for files source '{}' (expected archive, snapshot, sync or copy)",
                name
            ));
        }
    }
    if let Some(limit) = options.and_then(|options| options.get("max_delete")) {
        if !limit.is_u64() {
            return Err(format!(
                "Invalid max_delete {limit} for files source '{}' (expected a whole number >= 0)",
                name
            ));
        }
    }
    if let Some(size) = options.and_then(|options| options.get("max_delete_size")) {
        if !size.as_str().is_some_and(is_size) {
            return Err(format!(
                "Invalid max_delete_size {size} for files source '{}' (expected a size such as 500M or 10G)",
                name
            ));
        }
    }
    Ok(())
}

fn is_size(value: &str) -> bool {
    let number = value.strip_suffix(|suffix: char| "bkmgtp".contains(suffix.to_ascii_lowercase())).unwrap_or(value);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    let all_digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    all_digits(whole) && all_digits(fraction)
}

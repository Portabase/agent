use crate::settings::{parse_max_concurrent_backups, parse_restore_path, resolve_timezone};
use crate::services::api::endpoints::agent::status::StatusRequest;
use std::env::VarError;

#[test]
fn unset_means_unlimited() {
    assert_eq!(
        parse_max_concurrent_backups(Err(VarError::NotPresent)),
        None
    );
}

#[test]
fn blank_means_unlimited() {
    assert_eq!(parse_max_concurrent_backups(Ok("".to_string())), None);
    assert_eq!(parse_max_concurrent_backups(Ok("   ".to_string())), None);
}

#[test]
fn valid_value_is_parsed() {
    assert_eq!(parse_max_concurrent_backups(Ok("2".to_string())), Some(2));
}

#[test]
fn surrounding_whitespace_is_trimmed() {
    assert_eq!(parse_max_concurrent_backups(Ok(" 2 ".to_string())), Some(2));
}

#[test]
#[should_panic(expected = "must be valid Unicode")]
fn non_unicode_value_panics() {
    parse_max_concurrent_backups(Err(VarError::NotUnicode("\u{fffd}".into())));
}

#[test]
#[should_panic(expected = "must be at least 1")]
fn zero_panics() {
    parse_max_concurrent_backups(Ok("0".to_string()));
}

#[test]
#[should_panic(expected = "must be a valid positive integer")]
fn malformed_value_panics() {
    parse_max_concurrent_backups(Ok("not-a-number".to_string()));
}

#[test]
#[should_panic(expected = "must not exceed")]
fn value_exceeding_semaphore_max_permits_panics() {
    let over_limit = (tokio::sync::Semaphore::MAX_PERMITS as u128 + 1).to_string();
    parse_max_concurrent_backups(Ok(over_limit));
}

#[test]
fn restore_path_empty_is_none() {
    assert_eq!(parse_restore_path(None), None);
    assert_eq!(parse_restore_path(Some("".to_string())), None);
    assert_eq!(parse_restore_path(Some("  ".to_string())), None);
    assert_eq!(parse_restore_path(Some("/restore".to_string())), Some("/restore".to_string()));
}

fn zoneinfo_fixture() -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("zoneinfo-fixture-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("Europe")).unwrap();
    std::fs::write(directory.join("Europe/Paris"), b"").unwrap();
    std::fs::write(directory.join("UTC"), b"").unwrap();
    directory
}

#[test]
fn timezone_comes_from_tz_when_the_zone_exists() {
    let zoneinfo = zoneinfo_fixture();
    assert_eq!(resolve_timezone(Ok("Europe/Paris".to_string()), &zoneinfo), Some("Europe/Paris".to_string()));
    assert_eq!(resolve_timezone(Ok(" UTC ".to_string()), &zoneinfo), Some("UTC".to_string()));
    assert_eq!(resolve_timezone(Ok(":Europe/Paris".to_string()), &zoneinfo), Some("Europe/Paris".to_string()));
}

#[test]
fn unknown_tz_is_not_reported_as_the_agent_timezone() {
    let zoneinfo = zoneinfo_fixture();
    assert_ne!(resolve_timezone(Ok("Mars/Olympus".to_string()), &zoneinfo), Some("Mars/Olympus".to_string()));
}

#[test]
fn status_request_carries_timezone_only_when_known() {
    let without = serde_json::to_value(StatusRequest { version: "1.29.2", timezone: None, databases: vec![] }).unwrap();
    assert!(without.get("timezone").is_none());

    let with = serde_json::to_value(StatusRequest { version: "1.29.2", timezone: Some("Europe/Paris"), databases: vec![] }).unwrap();
    assert_eq!(with["timezone"], "Europe/Paris");
}

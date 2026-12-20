use crate::utils::task_manager::cron::{next_run_after, next_run_timestamp};
use crate::utils::text::normalize_cron;
use cron::Schedule;
use std::str::FromStr;

#[test]
fn normalize_adds_seconds_to_five_field_cron() {
    let input = "*/5 * * * *";
    let normalized = normalize_cron(input);

    assert_eq!(normalized, "0 */5 * * * *");
}

#[test]
fn normalize_keeps_six_field_cron() {
    let input = "0 */5 * * * *";
    let normalized = normalize_cron(input);

    assert_eq!(normalized, "0 */5 * * * *");
}

#[test]
fn normalized_expression_is_valid_for_cron_schedule() {
    let input = "*/5 * * * *";
    let normalized = normalize_cron(input);

    let schedule = Schedule::from_str(&normalized);
    assert!(schedule.is_ok());
}

#[test]
fn next_run_timestamp_returns_future_timestamp() {
    let expr = normalize_cron("*/1 * * * *");
    let ts = next_run_timestamp(&expr).unwrap();

    let now = chrono::Local::now().timestamp();
    assert!(ts > now);
}

#[test]
fn normalize_converts_unix_sunday_zero_to_crate_dow() {
    let input = "00 06 * * 0";
    let normalized = normalize_cron(input);

    assert_eq!(normalized, "0 00 06 * * 1");

    let schedule = Schedule::from_str(&normalized);
    assert!(schedule.is_ok());
}

#[test]
fn normalize_converts_unix_saturday_to_crate_dow() {
    assert_eq!(normalize_cron("00 06 * * 6"), "0 00 06 * * 7");
}

#[test]
fn normalized_sunday_actually_fires_on_sunday() {
    use chrono::{Datelike, Timelike, Weekday};

    let normalized = normalize_cron("00 03 * * 0");
    assert_eq!(normalized, "0 00 03 * * 1");

    let schedule = Schedule::from_str(&normalized).unwrap();
    let next = schedule.upcoming(chrono::Utc).next().unwrap();

    assert_eq!(next.weekday(), Weekday::Sun);
    assert_eq!(next.hour(), 3);
    assert_eq!(next.minute(), 0);
}

#[test]
fn normalize_converts_unix_dow_range() {
    assert_eq!(normalize_cron("00 06 * * 0-4"), "0 00 06 * * 1-5");
}

#[test]
fn next_run_timestamp_returns_none_for_invalid_cron() {
    assert!(next_run_timestamp("not a cron").is_none());
}

#[test]
fn normalize_leaves_out_of_range_dow_untouched() {
    let normalized = normalize_cron("* * * * 100");
    assert_eq!(normalized, "0 * * * * 100");
    assert!(Schedule::from_str(&normalized).is_err());
}

#[test]
fn normalization_does_not_break_schedule_parsing() {
    let input = "0 */10 * * * *";
    let normalized = normalize_cron(input);

    let schedule = Schedule::from_str(&normalized).unwrap();
    let next = schedule.upcoming(chrono::Local).next();

    assert!(next.is_some());
}

fn utc(value: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn both_day_fields_match_either_like_standard_cron() {
    let expr = normalize_cron("0 2 1 * 1");

    assert_eq!(next_run_after(&expr, &utc("2026-12-20T00:00:00Z")), Some(utc("2026-12-21T02:00:00Z")));
    assert_eq!(next_run_after(&expr, &utc("2026-12-29T00:00:00Z")), Some(utc("2027-01-01T02:00:00Z")));
}

#[test]
fn single_day_field_is_unchanged() {
    let expr = normalize_cron("0 2 * * 1");

    assert_eq!(next_run_after(&expr, &utc("2026-12-29T00:00:00Z")), Some(utc("2027-01-04T02:00:00Z")));
}

#[test]
fn invalid_day_of_week_stays_invalid_when_day_of_month_is_set() {
    let expr = normalize_cron("0 2 1 * 9");

    assert_eq!(next_run_after(&expr, &utc("2026-12-20T00:00:00Z")), None);
}

#[test]
fn expressions_without_both_day_fields_keep_the_crate_schedule() {
    let expressions = [
        "0 3 * * *", "*/15 * * * *", "0 */6 * * *", "30 2 * * 0", "0 4 1 * *", "0 1 1 1 *",
        "0 0 * * 1-5", "15 3 1,15 * *", "0 2 * 1-6 6", "5 4 * * 7", "0 22 * * 1,3,5", "0 0 29 2 *",
    ];
    let starts = [
        "2026-01-01T00:00:00Z", "2026-02-28T23:59:00Z", "2026-03-29T00:30:00Z", "2026-06-15T12:00:00Z",
        "2026-10-25T01:30:00Z", "2026-12-31T23:59:59Z", "2027-02-28T00:00:00Z",
    ];
    for expression in expressions {
        let normalized = normalize_cron(expression);
        let schedule = Schedule::from_str(&normalized).unwrap();
        for start in starts {
            let after = utc(start);
            assert_eq!(
                next_run_after(&normalized, &after),
                schedule.after(&after).next(),
                "{expression} after {start}"
            );
        }
    }
}

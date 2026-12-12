use crate::domain::postgres::cluster::pitr::position::{
    format_lsn, lineage, parse_lsn, parse_segment_file_name, segment_file_name, segment_start,
};
use crate::domain::postgres::cluster::pitr::checks::proposed_slot_limit_gb;
use crate::domain::postgres::cluster::pitr::reconcile::decide;
use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
use crate::domain::postgres::cluster::pitr::waldump::parse_last_commit;
use crate::domain::postgres::cluster::pitr::{
    durable_slot, work_slot, CursorFacts, Reconciliation, SlotState,
};

const SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

#[test]
fn a_rejection_never_downgrades_a_broken_stream() {
    use crate::services::api::models::agent::log_stream::LogStreamState;
    use crate::services::log_stream::stream::rejection_state;
    assert_eq!(rejection_state(LogStreamState::Broken), None);
    for current in [LogStreamState::Starting, LogStreamState::Streaming, LogStreamState::Stalled] {
        assert_eq!(rejection_state(current), Some(LogStreamState::Stalled));
    }
}

fn slot(restart_lsn: Option<u64>, wal_status: Option<&str>) -> SlotState {
    SlotState {
        restart_lsn,
        wal_status: wal_status.map(str::to_string),
        active: false,
    }
}

fn cursor(position: u64, lineage: &str) -> CursorFacts {
    CursorFacts {
        position,
        lineage: lineage.to_string(),
    }
}

#[test]
fn lsn_round_trips() {
    assert_eq!(parse_lsn("0/3000028").unwrap(), 0x3000028);
    assert_eq!(parse_lsn("16/B374D848").unwrap(), 0x16_B374D848);
    assert_eq!(format_lsn(0x16_B374D848), "16/B374D848");
    assert!(parse_lsn("zz").is_err());
}

#[test]
fn segment_names_follow_postgres() {
    assert_eq!(segment_start(0x3000028, SEGMENT_SIZE), 0x3000000);
    assert_eq!(
        segment_file_name(1, 0x3000028, SEGMENT_SIZE),
        "000000010000000000000003"
    );
    assert_eq!(
        segment_file_name(2, 0x16_B374D848, SEGMENT_SIZE),
        "0000000200000016000000B3"
    );
    assert_eq!(
        parse_segment_file_name("000000010000000000000003", SEGMENT_SIZE),
        Some((1, 0x3000000))
    );
    assert_eq!(
        parse_segment_file_name("000000010000000000000003.partial", SEGMENT_SIZE),
        None
    );
    assert_eq!(parse_segment_file_name("00000002.history", SEGMENT_SIZE), None);
}

#[test]
fn slot_names() {
    let generated_id = "40875631-E3D2-4dfe-a26b-2a347ecc64fd";
    assert_eq!(
        durable_slot(generated_id),
        "portabase_40875631e3d24dfea26b2a347ecc64fd"
    );
    assert!(work_slot(generated_id).ends_with("_work"));
    assert!(durable_slot(generated_id).len() <= 63);
    assert!(work_slot(generated_id).len() <= 63);
}

#[test]
fn lineage_text() {
    assert_eq!(lineage(7312345678901234567, 3), "7312345678901234567:3");
}

#[test]
fn reconcile_cases() {
    assert_eq!(decide(None, None, "1:1"), Reconciliation::CreateFresh);
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("reserved"))), "1:1"),
        Reconciliation::Resume
    );
    assert_eq!(
        decide(Some(&cursor(200, "1:1")), Some(&slot(Some(100), None)), "1:1"),
        Reconciliation::AdvanceDurable(200)
    );
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), Some(&slot(Some(300), None)), "1:1"),
        Reconciliation::Gap { from: 100, recreate: false }
    );
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), None, "1:1"),
        Reconciliation::Gap { from: 100, recreate: true }
    );
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), Some(&slot(None, None)), "1:1"),
        Reconciliation::Gap { from: 100, recreate: true }
    );
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("lost"))), "1:1"),
        Reconciliation::Gap { from: 100, recreate: true }
    );
    assert_eq!(
        decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), None)), "1:2"),
        Reconciliation::NewLineage
    );
    assert_eq!(
        decide(None, Some(&slot(Some(100), None)), "1:1"),
        Reconciliation::Resume
    );
}

#[test]
fn proposed_limit() {
    const GIB: u64 = 1024 * 1024 * 1024;
    assert_eq!(proposed_slot_limit_gb(20 * GIB), 10);
    assert_eq!(proposed_slot_limit_gb(100 * GIB), 25);
    assert_eq!(proposed_slot_limit_gb(1024 * GIB), 256);
    assert_eq!(proposed_slot_limit_gb(41 * GIB), 11);
}

#[cfg(unix)]
#[tokio::test]
async fn preflight_refuses_an_unrunnable_waldump() {
    use crate::domain::postgres::cluster::pitr::checks::{RequirementError, check_waldump};
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = tempfile::TempDir::new().unwrap();
    let waldump = bin_dir.path().join("pg_waldump");
    let install = |script: &str| {
        std::fs::write(&waldump, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&waldump, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    let missing = check_waldump(bin_dir.path(), 18).await.unwrap_err();
    assert!(missing.is::<RequirementError>());
    assert!(missing.to_string().starts_with("pg_waldump 18 is missing"), "{missing}");

    install("echo 'pg_waldump: error while loading shared libraries: libpq.so.5' >&2\nexit 127");
    let unrunnable = check_waldump(bin_dir.path(), 18)
        .await
        .expect_err("an unrunnable pg_waldump passed the preflight");
    assert!(unrunnable.is::<RequirementError>());
    let message = unrunnable.to_string();
    assert!(message.starts_with("pg_waldump 18 is missing"), "{message}");
    assert!(message.contains("error while loading shared libraries: libpq.so.5"), "{message}");

    install("echo 'pg_waldump (PostgreSQL) 18.1'");
    check_waldump(bin_dir.path(), 18).await.unwrap();
}

fn spool_with(names: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    for name in names {
        std::fs::File::create(dir.path().join(name))
            .unwrap()
            .set_len(SEGMENT_SIZE)
            .unwrap();
    }
    dir
}

fn names(segments: &[crate::domain::postgres::cluster::pitr::spool::Segment]) -> Vec<&str> {
    segments.iter().map(|segment| segment.name.as_str()).collect()
}

#[test]
fn spool_lists_only_complete_segments() {
    let dir = spool_with(&[
        "000000010000000000000004",
        "000000010000000000000003",
        "000000010000000000000005.partial",
        "00000002.history",
        "tmp-upload",
    ]);
    let segments = complete_segments(dir.path(), SEGMENT_SIZE).unwrap();
    let names: Vec<_> = segments.iter().map(|segment| segment.name.as_str()).collect();
    assert_eq!(names, ["000000010000000000000003", "000000010000000000000004"]);
    assert_eq!(segments[0].start, 0x3000000);
    assert_eq!(segments[0].size_bytes, SEGMENT_SIZE);

    let from_cursor = contiguous_run(&segments, Some((1, 0x4000000)), SEGMENT_SIZE);
    assert_eq!(from_cursor.len(), 1);
    assert_eq!(from_cursor[0].name, "000000010000000000000004");
    assert_eq!(contiguous_run(&segments, None, SEGMENT_SIZE).len(), 2);
    assert!(contiguous_run(&segments, Some((1, 0x9000000)), SEGMENT_SIZE).is_empty());
}

#[test]
fn spool_skips_segments_of_another_size() {
    let dir = spool_with(&["000000010000000000000003"]);
    std::fs::write(dir.path().join("000000010000000000000004"), b"wal").unwrap();
    assert_eq!(
        names(&complete_segments(dir.path(), SEGMENT_SIZE).unwrap()),
        ["000000010000000000000003"]
    );
}

#[test]
fn contiguous_run_starts_on_the_cursor_timeline() {
    let dir = spool_with(&[
        "000000010000000000000003",
        "000000010000000000000004",
        "000000020000000000000004",
        "000000020000000000000005",
    ]);
    let segments = complete_segments(dir.path(), SEGMENT_SIZE).unwrap();
    assert_eq!(
        names(&contiguous_run(&segments, Some((2, 0x4000000)), SEGMENT_SIZE)),
        ["000000020000000000000004", "000000020000000000000005"]
    );
    assert_eq!(
        names(&contiguous_run(&segments, Some((1, 0x4000000)), SEGMENT_SIZE)),
        ["000000010000000000000004"]
    );
}

#[test]
fn contiguous_run_stops_at_hole_and_timeline_change() {
    let hole = spool_with(&["000000010000000000000003", "000000010000000000000005"]);
    let segments = complete_segments(hole.path(), SEGMENT_SIZE).unwrap();
    let run = contiguous_run(&segments, None, SEGMENT_SIZE);
    assert_eq!(run.len(), 1);
    assert_eq!(run[0].name, "000000010000000000000003");

    let fork = spool_with(&["000000010000000000000003", "000000020000000000000004"]);
    let segments = complete_segments(fork.path(), SEGMENT_SIZE).unwrap();
    assert_eq!(contiguous_run(&segments, None, SEGMENT_SIZE).len(), 1);
}

#[test]
fn waldump_parses_last_commit() {
    let output = "\
rmgr: Transaction len (rec/tot):     34/    34, tx:        740, lsn: 0/03000028, prev 0/03000000, desc: COMMIT 2026-12-11 10:00:00.123456 UTC
rmgr: Transaction len (rec/tot):     34/    34, tx:        741, lsn: 0/03000060, prev 0/03000028, desc: ABORT 2026-12-11 10:00:05.500000 UTC
rmgr: Transaction len (rec/tot):     34/    34, tx:        742, lsn: 0/03000098, prev 0/03000060, desc: COMMIT 2026-12-11 10:00:03.000000 UTC
";
    assert_eq!(
        parse_last_commit(output).unwrap().to_rfc3339(),
        "2026-12-11T10:00:05.500+00:00"
    );
    assert_eq!(
        parse_last_commit("rmgr: Standby len: 50, desc: RUNNING_XACTS nextXid 742"),
        None
    );
    assert_eq!(parse_last_commit(""), None);
}

#[test]
fn waldump_reads_commits_followed_by_record_details() {
    let commit = "desc: COMMIT 2026-12-11 10:00:00.000000 UTC; inval msgs: catcache 1";
    let abort = "desc: ABORT 2026-12-11 10:00:01.000000 UTC; rels: base/5/16384";
    assert_eq!(
        parse_last_commit(commit).unwrap().to_rfc3339(),
        "2026-12-11T10:00:00+00:00"
    );
    assert_eq!(
        parse_last_commit(abort).unwrap().to_rfc3339(),
        "2026-12-11T10:00:01+00:00"
    );
}

#[test]
fn waldump_reads_prepared_transaction_outcomes() {
    for (description, expected) in [
        ("desc: COMMIT_PREPARED 745: 2026-12-11 10:00:02.000000 UTC", "2026-12-11T10:00:02+00:00"),
        (
            "desc: COMMIT_PREPARED 746: 2026-12-11 10:00:03.000000 UTC; inval msgs: catcache 1",
            "2026-12-11T10:00:03+00:00",
        ),
        ("desc: ABORT_PREPARED 747: 2026-12-11 10:00:04.000000 UTC", "2026-12-11T10:00:04+00:00"),
        (
            "desc: ABORT_PREPARED 748: 2026-12-11 10:00:05.000000 UTC; rels: base/5/16384",
            "2026-12-11T10:00:05+00:00",
        ),
    ] {
        let line = format!("rmgr: Transaction len (rec/tot): 82/82, tx: 0, lsn: 0/03000100, prev 0/030000C8, {description}");
        assert_eq!(
            parse_last_commit(&line).map(|commit| commit.to_rfc3339()).as_deref(),
            Some(expected),
            "{line}"
        );
    }
}

#[test]
fn spool_listing_skips_segments_removed_while_listing() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = spool_with(&["000000010000000000000001"]);
    let churned: Vec<_> = (2..66)
        .map(|index| dir.path().join(format!("0000000100000000{index:08X}")))
        .collect();
    let listing_done = Arc::new(AtomicBool::new(false));
    let churn = std::thread::spawn({
        let listing_done = listing_done.clone();
        move || {
            while !listing_done.load(Ordering::Relaxed) {
                for path in &churned {
                    std::fs::write(path, b"wal").unwrap();
                }
                for path in &churned {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
    });
    let failures = (0..2000)
        .filter(|_| complete_segments(dir.path(), SEGMENT_SIZE).is_err())
        .count();
    listing_done.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    assert_eq!(failures, 0);
}

#[test]
fn waldump_reads_commits_in_utc_whatever_the_zone() {
    let output = "rmgr: Transaction len: 34, desc: COMMIT 2026-12-11 11:00:00.000000 CET";
    assert_eq!(
        parse_last_commit(output).unwrap().to_rfc3339(),
        "2026-12-11T10:00:00+00:00"
    );
}

mod recovery;

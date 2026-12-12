use crate::utils::edge_key::EncryptionKey;
use crate::utils::file::encrypt_file_stream_gcm;
use base64::Engine;
use futures::StreamExt;
use std::path::PathBuf;

const SECRET: &str = "secret-signature";

fn master_key() -> String {
    base64::engine::general_purpose::STANDARD.encode([7u8; 32])
}

async fn encrypted_bytes(file: PathBuf, key_b64: String) -> Vec<u8> {
    encrypt_file_stream_gcm(file, EncryptionKey { key_b64, kid: None })
        .await
        .unwrap()
        .map(|chunk| chunk.unwrap().to_vec())
        .collect::<Vec<_>>()
        .await
        .concat()
}

mod unit {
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
            std::fs::write(dir.path().join(name), b"wal").unwrap();
        }
        dir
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
        assert_eq!(segments[0].size_bytes, 3);

        let from_cursor = contiguous_run(&segments, Some(0x4000000), SEGMENT_SIZE);
        assert_eq!(from_cursor.len(), 1);
        assert_eq!(from_cursor[0].name, "000000010000000000000004");
        assert_eq!(contiguous_run(&segments, None, SEGMENT_SIZE).len(), 2);
        assert!(contiguous_run(&segments, Some(0x9000000), SEGMENT_SIZE).is_empty());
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

    mod recovery {
        use super::super::{SECRET, encrypted_bytes, master_key};
        use crate::domain::postgres::cluster::physical::restore::RestoredCluster;
        use crate::domain::postgres::cluster::pitr::position::segment_file_name;
        use crate::domain::postgres::cluster::pitr::recovery::{apply, replay_target, settings};
        use crate::domain::postgres::cluster::pitr::spool::{Segment, complete_segments};
        use crate::services::api::models::agent::log_stream::RestoreLogs;
        use crate::services::backup::logger::JobLogger;
        use crate::services::log_stream::ship::write_bundle;
        use crate::services::restore::RestoreService;
        use crate::tests::domain::cluster::physical::{api_context, log_messages};
        use crate::tests::services::api_models_tests::encrypt_json_gcm;
        use crate::utils::file::full_file_name;
        use base64::Engine;
        use chrono::{DateTime, Duration, TimeZone, Utc};
        use serde_json::{Value, json};
        use std::collections::HashMap;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tempfile::TempDir;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        const BASE_SETTINGS: &str = "restore_command = 'exit 1'\narchive_mode = 'off'\nrecovery_target_action = 'promote'\nrecovery_target_timeline = 'latest'\n";
        const PREVIOUS_AUTO_CONF: &str = "# Do not edit this file manually!\nwork_mem = '8MB'\n";
        const GENERATED_ID: &str = "40875631-e3d2-4dfe-a26b-2a347ecc64fd";
        const FAKE_SEGMENT_SIZE: u64 = 16;
        const PAGES_PATH: &str = "/agent/agent-1/restore/restoration-1/log-archives";

        fn target() -> DateTime<Utc> {
            Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap() + Duration::microseconds(123456)
        }

        #[test]
        fn recovery_settings_with_and_without_target() {
            assert_eq!(settings(None), BASE_SETTINGS);
            assert_eq!(
                settings(Some(target())),
                format!("{BASE_SETTINGS}recovery_target_time = '2026-12-11 10:00:00.123456+00'\n")
            );
            let whole_second = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
            assert!(
                settings(Some(whole_second))
                    .ends_with("\nrecovery_target_time = '2026-12-11 10:00:00.000000+00'\n")
            );
        }

        #[test]
        fn recovery_settings_turn_archiving_off() {
            for target_at in [None, Some(target())] {
                assert!(
                    settings(target_at)
                        .lines()
                        .any(|line| line == "archive_mode = 'off'")
                );
            }
        }

        #[test]
        fn apply_places_segments_and_signal() {
            let data_dir = TempDir::new().unwrap();
            let wal_dir = data_dir.path().join("pg_wal");
            std::fs::create_dir(&wal_dir).unwrap();
            std::fs::write(wal_dir.join("000000010000000000000002"), "base copy").unwrap();
            std::fs::write(
                data_dir.path().join("postgresql.auto.conf"),
                PREVIOUS_AUTO_CONF,
            )
            .unwrap();
            let downloaded = TempDir::new().unwrap();
            let names = ["000000010000000000000002", "000000010000000000000003"];
            let segments: Vec<PathBuf> = names
                .iter()
                .map(|name| {
                    let segment = downloaded.path().join(name);
                    std::fs::write(&segment, format!("archived {name}")).unwrap();
                    segment
                })
                .collect();

            apply(data_dir.path(), &segments, Some(target())).unwrap();

            for name in names {
                assert_eq!(
                    std::fs::read_to_string(wal_dir.join(name)).unwrap(),
                    format!("archived {name}")
                );
            }
            assert!(segments.iter().all(|segment| !segment.exists()));
            assert_eq!(
                std::fs::read_to_string(data_dir.path().join("recovery.signal")).unwrap(),
                ""
            );
            assert_eq!(
                std::fs::read_to_string(data_dir.path().join("postgresql.auto.conf")).unwrap(),
                format!("{PREVIOUS_AUTO_CONF}{}", settings(Some(target())))
            );
        }

        #[test]
        fn apply_starts_the_settings_on_their_own_line() {
            let data_dir = TempDir::new().unwrap();
            std::fs::create_dir(data_dir.path().join("pg_wal")).unwrap();
            let unterminated = PREVIOUS_AUTO_CONF.trim_end();
            std::fs::write(data_dir.path().join("postgresql.auto.conf"), unterminated).unwrap();

            apply(data_dir.path(), &[], None).unwrap();

            assert_eq!(
                std::fs::read_to_string(data_dir.path().join("postgresql.auto.conf")).unwrap(),
                format!("{unterminated}\n{}", settings(None))
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn replay_target_is_dropped_only_after_a_known_last_commit() {
            use std::os::unix::fs::PermissionsExt;
            let segment_dir = TempDir::new().unwrap();
            let segment_path = segment_dir.path().join(fake_segment_name(1));
            std::fs::write(&segment_path, "0000000000000001").unwrap();
            let segments = [Segment {
                name: fake_segment_name(1),
                path: segment_path,
                timeline: 1,
                start: FAKE_SEGMENT_SIZE,
                size_bytes: FAKE_SEGMENT_SIZE,
            }];
            let commit_line = |time: &str| {
                format!("echo 'rmgr: Transaction len (rec/tot): 34/34, tx: 740, lsn: 0/03000028, prev 0/03000000, desc: COMMIT 2026-12-11 {time} UTC'")
            };
            for (script, target_at, expected) in [
                ("exit 1".to_string(), Some(target()), Some(target())),
                (String::new(), Some(target()), Some(target())),
                (commit_line("09:59:59.000000"), Some(target()), None),
                (commit_line("10:00:00.123456"), Some(target()), None),
                (commit_line("10:00:01.000000"), Some(target()), Some(target())),
                (commit_line("09:59:59.000000"), None, None),
            ] {
                let bin_dir = TempDir::new().unwrap();
                let waldump = bin_dir.path().join("pg_waldump");
                std::fs::write(&waldump, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(&waldump, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert_eq!(
                    replay_target(bin_dir.path(), &segments, target_at).await.unwrap(),
                    expected,
                    "{script}"
                );
            }
        }

        struct Pages {
            files: Vec<Value>,
            fetches: AtomicUsize,
        }

        impl Respond for Pages {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let fetch = self.fetches.fetch_add(1, Ordering::SeqCst) + 1;
                let query: HashMap<String, String> =
                    request.url.query_pairs().into_owned().collect();
                let offset: usize = query["offset"].parse().unwrap();
                let limit: usize = query["limit"].parse().unwrap();
                let files: Vec<Value> = self
                    .files
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|file| {
                        let mut signed = file.clone();
                        signed["url"] =
                            json!(format!("{}&fetch={fetch}", file["url"].as_str().unwrap()));
                        signed
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({ "files": files }))
            }
        }

        enum Sealing {
            Plain,
            MasterKey,
            OwnKey,
        }

        fn fake_segment_name(index: u64) -> String {
            segment_file_name(1, index * FAKE_SEGMENT_SIZE, FAKE_SEGMENT_SIZE)
        }

        async fn serve_archive(
            server: &MockServer,
            index: usize,
            segments: &[u64],
            sealing: Sealing,
        ) -> Value {
            let dir = TempDir::new().unwrap();
            for segment in segments {
                let name = fake_segment_name(*segment);
                std::fs::write(dir.path().join(&name), &name[8..]).unwrap();
            }
            let bundle = dir.path().join("bundle.tar.zst");
            write_bundle(
                &complete_segments(dir.path(), FAKE_SEGMENT_SIZE).unwrap(),
                &bundle,
            )
            .await
            .unwrap();
            let own_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
            let (bytes, key_ciphertext) = match sealing {
                Sealing::Plain => (std::fs::read(&bundle).unwrap(), Value::Null),
                Sealing::MasterKey => (encrypted_bytes(bundle, master_key()).await, Value::Null),
                Sealing::OwnKey => (
                    encrypted_bytes(bundle, own_key.clone()).await,
                    json!(encrypt_json_gcm(
                        format!("\"{own_key}\"").as_bytes(),
                        &master_key()
                    )),
                ),
            };
            let file_path = format!(
                "/wal/{index}/{}",
                full_file_name(!matches!(sealing, Sealing::Plain))
            );
            Mock::given(method("GET"))
                .and(path(file_path.clone()))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                .mount(server)
                .await;
            json!({
                "url": format!("{}{file_path}?signature={SECRET}", server.uri()),
                "size": bytes.len(),
                "keyCiphertext": key_ciphertext,
                "startPosition": (segments[0] * FAKE_SEGMENT_SIZE).to_string(),
                "endPosition": ((segments[segments.len() - 1] + 1) * FAKE_SEGMENT_SIZE).to_string(),
            })
        }

        fn restored_in(restore_root: &Path) -> RestoredCluster {
            let data_dir = restore_root
                .join(GENERATED_ID)
                .join("20261211T100000Z")
                .join("data");
            std::fs::create_dir_all(data_dir.join("pg_wal")).unwrap();
            std::fs::write(data_dir.join("postgresql.auto.conf"), PREVIOUS_AUTO_CONF).unwrap();
            RestoredCluster {
                data_dir,
                major: 17,
                size: 0,
            }
        }

        fn logs(count: u64, encryption_required: bool) -> RestoreLogs {
            RestoreLogs {
                restoration_id: "restoration-1".to_string(),
                count,
                target_at: None,
                encryption_required,
            }
        }

        struct Replayed {
            restore_root: TempDir,
            restored: RestoredCluster,
            outcome: anyhow::Result<()>,
            messages: Vec<String>,
        }

        async fn replay(
            server: &MockServer,
            files: Vec<Value>,
            logs: RestoreLogs,
            link_max_age: Option<std::time::Duration>,
        ) -> Replayed {
            Mock::given(method("GET"))
                .and(path(PAGES_PATH))
                .respond_with(Pages {
                    files,
                    fetches: AtomicUsize::new(0),
                })
                .mount(server)
                .await;
            let restore_root = TempDir::new().unwrap();
            let restored = restored_in(restore_root.path());
            let logger = Arc::new(JobLogger::new());
            let service = RestoreService::new(api_context(server, master_key()));
            let outcome = match link_max_age {
                None => {
                    service
                        .replay_logs(logs, &restored, restore_root.path(), logger.clone())
                        .await
                }
                Some(link_max_age) => {
                    service
                        .replay_logs_with_link_age(
                            logs,
                            &restored,
                            restore_root.path(),
                            logger.clone(),
                            link_max_age,
                        )
                        .await
                }
            };
            Replayed {
                restore_root,
                restored,
                outcome,
                messages: log_messages(logger),
            }
        }

        fn assert_only_data_dir_left(restore_root: &Path) {
            let entries: Vec<_> = std::fs::read_dir(restore_root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(entries, [GENERATED_ID]);
        }

        fn auto_conf(restored: &RestoredCluster) -> String {
            std::fs::read_to_string(restored.data_dir.join("postgresql.auto.conf")).unwrap()
        }

        async fn page_queries(server: &MockServer) -> Vec<String> {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path() == PAGES_PATH)
                .map(|request| request.url.query().unwrap_or_default().to_string())
                .collect()
        }

        #[tokio::test]
        async fn replay_pages_decrypts_and_places_segments() {
            let server = MockServer::start().await;
            let mut files = Vec::new();
            for index in 0..101 {
                let sealing = match index % 3 {
                    0 => Sealing::Plain,
                    1 => Sealing::MasterKey,
                    _ => Sealing::OwnKey,
                };
                files.push(serve_archive(&server, index, &[index as u64 + 1], sealing).await);
            }

            let replayed = replay(&server, files, logs(101, false), None).await;
            replayed.outcome.unwrap();

            let wal_dir = replayed.restored.data_dir.join("pg_wal");
            for segment in 1..=101 {
                let name = fake_segment_name(segment);
                assert_eq!(
                    std::fs::read_to_string(wal_dir.join(&name)).unwrap(),
                    name[8..]
                );
            }
            assert_eq!(std::fs::read_dir(&wal_dir).unwrap().count(), 101);
            assert!(replayed.restored.data_dir.join("recovery.signal").is_file());
            assert_eq!(
                auto_conf(&replayed.restored),
                format!("{PREVIOUS_AUTO_CONF}{}", settings(None))
            );
            assert_eq!(
                replayed.messages,
                [
                    "Downloaded WAL archives 1-100 of 101",
                    "Downloaded WAL archives 101-101 of 101",
                    "PostgreSQL replays WAL to the end of the archived WAL on first start, then opens read-write.",
                ]
            );
            assert_eq!(
                page_queries(&server).await,
                ["offset=0&limit=100", "offset=100&limit=100"]
            );
            assert_only_data_dir_left(replayed.restore_root.path());
        }

        #[tokio::test]
        async fn replay_refreshes_links_older_than_the_limit() {
            let server = MockServer::start().await;
            let mut files = Vec::new();
            for index in 0..3 {
                files.push(serve_archive(&server, index, &[index as u64 + 1], Sealing::Plain).await);
            }

            let replayed = replay(
                &server,
                files,
                logs(3, false),
                Some(std::time::Duration::ZERO),
            )
            .await;
            replayed.outcome.unwrap();

            assert_eq!(
                page_queries(&server).await,
                ["offset=0&limit=100", "offset=1&limit=2", "offset=2&limit=1"]
            );
            let downloads: Vec<(String, String)> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path().starts_with("/wal/"))
                .map(|request| {
                    let index = request.url.path().split('/').nth(2).unwrap().to_string();
                    let fetch = request
                        .url
                        .query_pairs()
                        .find(|(name, _)| name == "fetch")
                        .unwrap()
                        .1
                        .into_owned();
                    (index, fetch)
                })
                .collect();
            assert_eq!(
                downloads,
                [
                    ("0".to_string(), "1".to_string()),
                    ("1".to_string(), "2".to_string()),
                    ("2".to_string(), "3".to_string()),
                ]
            );
            assert_eq!(
                std::fs::read_dir(replayed.restored.data_dir.join("pg_wal"))
                    .unwrap()
                    .count(),
                3
            );
            assert_eq!(
                replayed.messages,
                [
                    "Downloaded WAL archives 1-3 of 3",
                    "PostgreSQL replays WAL to the end of the archived WAL on first start, then opens read-write.",
                ]
            );
            assert_only_data_dir_left(replayed.restore_root.path());
        }

        async fn assert_refused(
            server: &MockServer,
            files: Vec<Value>,
            logs: RestoreLogs,
            expected: &str,
        ) {
            let replayed = replay(server, files, logs, None).await;
            let error = format!("{:#}", replayed.outcome.unwrap_err());
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(SECRET), "{error}");
            assert!(
                replayed
                    .messages
                    .iter()
                    .all(|message| !message.contains(SECRET)),
                "{:#?}",
                replayed.messages
            );
            assert_eq!(
                std::fs::read_dir(replayed.restored.data_dir.join("pg_wal"))
                    .unwrap()
                    .count(),
                0
            );
            assert!(!replayed.restored.data_dir.join("recovery.signal").exists());
            assert_eq!(auto_conf(&replayed.restored), PREVIOUS_AUTO_CONF);
            assert_only_data_dir_left(replayed.restore_root.path());
        }

        #[tokio::test]
        async fn replay_refuses_a_short_page() {
            let server = MockServer::start().await;
            let files = vec![
                serve_archive(&server, 0, &[1], Sealing::Plain).await,
                serve_archive(&server, 1, &[2], Sealing::Plain).await,
            ];
            assert_refused(
                &server,
                files,
                logs(3, false),
                "The dashboard sent 2 WAL archive(s) from offset 0 instead of 3",
            )
            .await;
        }

        #[tokio::test]
        async fn replay_names_a_missing_segment() {
            let server = MockServer::start().await;
            let files = vec![
                serve_archive(&server, 0, &[1, 2], Sealing::Plain).await,
                serve_archive(&server, 1, &[4, 5], Sealing::MasterKey).await,
            ];
            assert_refused(
                &server,
                files,
                logs(2, false),
                "WAL file 000000010000000000000003 is missing from the archived WAL; restore refused",
            )
            .await;
        }

        #[tokio::test]
        async fn replay_refuses_an_unencrypted_archive_when_encryption_is_required() {
            let server = MockServer::start().await;
            let files = vec![
                serve_archive(&server, 0, &[1], Sealing::MasterKey).await,
                serve_archive(&server, 1, &[2], Sealing::Plain).await,
            ];
            assert_refused(
                &server,
                files,
                logs(2, true),
                "WAL archive 32-48 is not encrypted although the source requires encryption; restore refused",
            )
            .await;
        }

        #[tokio::test]
        async fn replay_keeps_signed_urls_out_of_errors() {
            let server = MockServer::start().await;
            let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let files = vec![json!({
                "url": format!("http://127.0.0.1:{closed_port}/wal/0/archive.tar.gz?signature={SECRET}"),
                "size": 1,
                "startPosition": "16",
                "endPosition": "32",
            })];
            assert_refused(
                &server,
                files,
                logs(1, false),
                "could not download WAL archive 16-32",
            )
            .await;
        }
    }
}

mod containers {
    use super::super::start_physical_cluster_with;
    use crate::domain::postgres::cluster::pitr::checks::preflight;
    use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
    use crate::domain::postgres::cluster::pitr::waldump::last_commit;
    use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot};
    use crate::domain::postgres::connection::{self, select_pg_path};
    use crate::services::config::DatabaseConfig;
    use crate::tests::init_tracing_for_test;
    use chrono::Utc;
    use std::process::Command;
    use tempfile::TempDir;

    const TAGS: [&str; 2] = ["17", "18"];
    const GENERATED_ID: &str = "40875631-e3d2-4dfe-a26b-2a347ecc64fd";

    async fn execute(cfg: &DatabaseConfig, sql: &str) {
        connection::connect(cfg)
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn switch_lsn(client: &tokio_postgres::Client) -> u64 {
        let text: String = client
            .query_one("SELECT pg_switch_wal()::text", &[])
            .await
            .unwrap()
            .get(0);
        crate::domain::postgres::cluster::pitr::position::parse_lsn(&text).unwrap()
    }

    #[tokio::test]
    async fn preflight_refuses_unlimited_slot_wal() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) = start_physical_cluster_with(tag, true, &[]).await;
            let message = preflight(&cfg).await.unwrap_err().to_string();
            assert!(
                message.contains("ALTER SYSTEM SET max_slot_wal_keep_size = '10GB'"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn preflight_refuses_missing_switch_grant() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            execute(
                &cfg,
                "CREATE ROLE limited LOGIN REPLICATION NOSUPERUSER PASSWORD 'changeme'",
            )
            .await;
            let limited = DatabaseConfig {
                username: "limited".to_string(),
                ..cfg.clone()
            };
            let message = preflight(&limited).await.unwrap_err().to_string();
            assert!(
                message.contains("GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited;"),
                "{message}"
            );

            execute(&cfg, "GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited").await;
            preflight(&limited).await.unwrap();
        }
    }

    #[tokio::test]
    async fn preflight_reads_lineage() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            let facts = preflight(&cfg).await.unwrap();
            let client = connection::connect(&cfg).await.unwrap();
            let system_identifier: i64 = client
                .query_one("SELECT system_identifier FROM pg_control_system()", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(facts.system_identifier, system_identifier as u64);
            assert_eq!(facts.timeline, 1);
            assert_eq!(facts.segment_size, 16 * 1024 * 1024);
            assert_eq!(facts.major.to_string(), tag);
        }
    }

    #[tokio::test]
    async fn slot_lifecycle() {
        init_tracing_for_test();
        let (_container, cfg) =
            start_physical_cluster_with("17", true, &[("max_slot_wal_keep_size", "10GB")]).await;
        let client = connection::connect(&cfg).await.unwrap();
        let durable = durable_slot(GENERATED_ID);
        let work = work_slot(GENERATED_ID);

        assert_eq!(slots::state(&client, &durable).await.unwrap(), None);
        let restart_lsn = slots::create_durable(&client, &durable).await.unwrap();
        let created = slots::state(&client, &durable).await.unwrap().unwrap();
        assert_eq!(created.restart_lsn, Some(restart_lsn));
        assert!(!created.active);

        slots::recopy_work(&client, &durable, &work).await.unwrap();
        slots::recopy_work(&client, &durable, &work).await.unwrap();
        assert_eq!(
            slots::state(&client, &work).await.unwrap().unwrap().restart_lsn,
            Some(restart_lsn)
        );

        let later = switch_lsn(&client).await;
        assert!(later > restart_lsn);
        slots::advance(&client, &durable, later).await.unwrap();
        let advanced = slots::state(&client, &durable).await.unwrap().unwrap();
        assert!(advanced.restart_lsn.unwrap() > restart_lsn);

        slots::drop_if_exists(&client, &work).await.unwrap();
        slots::drop_if_exists(&client, &durable).await.unwrap();
        slots::drop_if_exists(&client, &durable).await.unwrap();
        assert_eq!(slots::state(&client, &durable).await.unwrap(), None);
        assert_eq!(slots::state(&client, &work).await.unwrap(), None);
    }

    #[tokio::test]
    async fn waldump_finds_last_commit_in_real_wal() {
        init_tracing_for_test();
        for tag in TAGS {
            let (_container, cfg) =
                start_physical_cluster_with(tag, true, &[("max_slot_wal_keep_size", "10GB")]).await;
            let facts = preflight(&cfg).await.unwrap();
            let client = connection::connect(&cfg).await.unwrap();
            let slot = durable_slot(GENERATED_ID);
            slots::create_durable(&client, &slot).await.unwrap();

            client
                .batch_execute("CREATE TABLE marks (id int); INSERT INTO marks VALUES (1)")
                .await
                .unwrap();
            client.batch_execute("CREATE TABLE marks_ddl (id int)").await.unwrap();
            let noted_at = Utc::now();
            switch_lsn(&client).await;
            client.batch_execute("INSERT INTO marks VALUES (2)").await.unwrap();
            let end_lsn = crate::domain::postgres::cluster::pitr::position::parse_lsn(
                &client
                    .query_one("SELECT pg_current_wal_lsn()::text", &[])
                    .await
                    .unwrap()
                    .get::<_, String>(0),
            )
            .unwrap();

            let spool = TempDir::new().unwrap();
            let bin_dir = select_pg_path(&tag);
            let receive = Command::new(bin_dir.join("pg_receivewal"))
                .args(["-w", "--no-loop", "-D"])
                .arg(spool.path())
                .arg(format!("--slot={slot}"))
                .arg(format!(
                    "--endpos={}",
                    crate::domain::postgres::cluster::pitr::position::format_lsn(end_lsn)
                ))
                .args(["-h", &cfg.host, "-p", &cfg.port.to_string(), "-U", &cfg.username])
                .env("PGPASSWORD", &cfg.password)
                .output()
                .unwrap();
            assert!(
                receive.status.success(),
                "{}",
                String::from_utf8_lossy(&receive.stderr)
            );

            let segments = complete_segments(spool.path(), facts.segment_size).unwrap();
            let run = contiguous_run(&segments, None, facts.segment_size);
            assert!(!run.is_empty());
            let commit = last_commit(&bin_dir, &run).await.unwrap().unwrap();
            let drift = (commit - noted_at).num_milliseconds().abs();
            assert!(drift < 1000, "commit {commit} noted {noted_at}");
        }
    }

    mod restore {
        use super::super::{SECRET, encrypted_bytes, master_key};
        use super::switch_lsn;
        use crate::domain::postgres::cluster::physical::commands::start_commands;
        use crate::domain::postgres::cluster::physical::restore::RestoredCluster;
        use crate::domain::postgres::cluster::pitr::checks::preflight;
        use crate::domain::postgres::cluster::pitr::position::{format_lsn, segment_start};
        use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
        use crate::domain::postgres::cluster::pitr::{durable_slot, slots};
        use crate::domain::postgres::connection::{self, select_pg_path};
        use crate::services::api::models::agent::backup::{Backup, BackupResponse};
        use crate::services::api::models::agent::log_stream::RestoreLogs;
        use crate::services::api::models::agent::status::RestoreFile;
        use crate::services::backup::BackupService;
        use crate::services::backup::logger::JobLogger;
        use crate::services::config::DatabaseConfig;
        use crate::services::log_stream::ship::write_bundle;
        use crate::services::restore::RestoreService;
        use crate::tests::domain::cluster::physical::{api_context, image_mount, log_messages};
        use crate::tests::domain::cluster::start_physical_cluster_with;
        use crate::tests::init_tracing_for_test;
        use crate::tests::shared_folder::shared_tempdir;
        use crate::utils::file::full_file_name;
        use chrono::{DateTime, Utc};
        use serde_json::json;
        use std::collections::HashMap;
        use std::process::Command;
        use std::sync::Arc;
        use std::time::SystemTime;
        use tempfile::TempDir;
        use testcontainers::core::{IntoContainerPort, Mount, WaitFor};
        use testcontainers::runners::AsyncRunner;
        use testcontainers::{GenericImage, ImageExt};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        async fn server_now(client: &tokio_postgres::Client) -> DateTime<Utc> {
            let now: SystemTime = client
                .query_one("SELECT clock_timestamp()", &[])
                .await
                .unwrap()
                .get(0);
            now.into()
        }

        async fn restored_phases(
            restored: &RestoredCluster,
            source_cfg: &DatabaseConfig,
        ) -> Vec<(String, i64)> {
            let (source, target) = image_mount(restored).await;
            let container = GenericImage::new("postgres", &restored.major.to_string())
                .with_exposed_port(5432.tcp())
                .with_wait_for(WaitFor::message_on_stderr(
                    "database system is ready to accept connections",
                ))
                .with_mount(Mount::bind_mount(source, target))
                .start()
                .await
                .unwrap();
            let restored_cfg = DatabaseConfig {
                host: container.get_host().await.unwrap().to_string(),
                port: container.get_host_port_ipv4(5432).await.unwrap(),
                ..source_cfg.clone()
            };
            let client = connection::connect(&restored_cfg).await.unwrap();
            let in_recovery: bool = client
                .query_one("SELECT pg_is_in_recovery()", &[])
                .await
                .unwrap()
                .get(0);
            assert!(!in_recovery);
            client
                .query(
                    "SELECT phase, count(*) FROM marks GROUP BY phase ORDER BY phase",
                    &[],
                )
                .await
                .unwrap()
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect()
        }

        async fn pitr_restore_round_trip(tag: &str) {
            init_tracing_for_test();
            let (_source, mut cfg) = start_physical_cluster_with(
                tag,
                true,
                &[("max_slot_wal_keep_size", "10GB"), ("autovacuum", "off")],
            )
            .await;
            cfg.generated_id = uuid::Uuid::new_v4().to_string();
            cfg.options = HashMap::from([
                ("method".to_string(), json!("physical")),
                ("pitr".to_string(), json!(true)),
            ]);
            let facts = preflight(&cfg).await.unwrap();
            let segment_size = facts.segment_size;
            let client = connection::connect(&cfg).await.unwrap();
            let slot = durable_slot(&cfg.generated_id);
            slots::create_durable(&client, &slot).await.unwrap();
            client
                .batch_execute("CREATE TABLE marks (id int, phase text)")
                .await
                .unwrap();

            let server = MockServer::start().await;
            let ctx = api_context(&server, master_key());
            let response = BackupResponse {
                message: String::new(),
                backup: Backup {
                    id: "backup-1".to_string(),
                },
                parent: None,
            };
            let (bundle, physical, _backup_dir) = BackupService::new(ctx.clone())
                .take_physical_backup(
                    &cfg,
                    &cfg.generated_id,
                    &response,
                    Arc::new(JobLogger::new()),
                )
                .await
                .unwrap();
            let system_identifier: i64 = client
                .query_one("SELECT system_identifier FROM pg_control_system()", &[])
                .await
                .unwrap()
                .get(0);
            let timeline: i32 = client
                .query_one("SELECT timeline_id FROM pg_control_checkpoint()", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(
                physical.log_base.unwrap().lineage,
                format!("{system_identifier}:{timeline}")
            );

            client
                .batch_execute("INSERT INTO marks SELECT generate_series(1, 100), 'a'")
                .await
                .unwrap();
            let between_commits = server_now(&client).await;
            client
                .batch_execute("INSERT INTO marks SELECT generate_series(101, 200), 'b'")
                .await
                .unwrap();
            let after_last_commit = server_now(&client).await;
            let end = segment_start(switch_lsn(&client).await - 1, segment_size) + segment_size;

            let spool = TempDir::new().unwrap();
            let received = Command::new(select_pg_path(tag).join("pg_receivewal"))
                .args(["-w", "--no-loop", "-D"])
                .arg(spool.path())
                .arg(format!("--slot={slot}"))
                .arg(format!("--endpos={}", format_lsn(end)))
                .args(["-h", &cfg.host, "-p", &cfg.port.to_string(), "-U", &cfg.username])
                .env("PGPASSWORD", &cfg.password)
                .output()
                .unwrap();
            assert!(
                received.status.success(),
                "{}",
                String::from_utf8_lossy(&received.stderr)
            );
            let run = contiguous_run(
                &complete_segments(spool.path(), segment_size).unwrap(),
                None,
                segment_size,
            );
            assert!(
                run.last()
                    .is_some_and(|segment| segment.start + segment_size >= end),
                "{run:#?}"
            );

            let mut files = Vec::new();
            for (index, archive_run) in run.chunks(run.len().div_ceil(3)).enumerate() {
                let archive = spool.path().join(format!("archive-{index}.tar.zst"));
                write_bundle(archive_run, &archive).await.unwrap();
                let encrypt = index == 1;
                let bytes = if encrypt {
                    encrypted_bytes(archive, master_key()).await
                } else {
                    std::fs::read(&archive).unwrap()
                };
                let file_path = format!("/wal/{index}/{}", full_file_name(encrypt));
                Mock::given(method("GET"))
                    .and(path(file_path.clone()))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                    .mount(&server)
                    .await;
                let last = &archive_run[archive_run.len() - 1];
                files.push(json!({
                    "url": format!("{}{file_path}?signature={SECRET}", server.uri()),
                    "size": bytes.len(),
                    "startPosition": archive_run[0].start.to_string(),
                    "endPosition": (last.start + segment_size).to_string(),
                }));
            }
            assert!(files.len() >= 2, "{run:#?}");
            let count = files.len() as u64;
            Mock::given(method("GET"))
                .and(path("/agent/agent-1/restore/restoration-1/log-archives"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": files })))
                .mount(&server)
                .await;
            let bundle_bytes = std::fs::read(&bundle).unwrap();
            Mock::given(method("GET"))
                .and(path("/backups/base.tar.gz"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bundle_bytes.clone()))
                .mount(&server)
                .await;

            let service = RestoreService::new(ctx);
            for (target_at, replayed_to, phases) in [
                (
                    Some(between_commits),
                    between_commits.to_string(),
                    vec![("a".to_string(), 100)],
                ),
                (
                    None,
                    "the end of the archived WAL".to_string(),
                    vec![("a".to_string(), 100), ("b".to_string(), 100)],
                ),
                (
                    Some(after_last_commit),
                    "the end of the archived WAL".to_string(),
                    vec![("a".to_string(), 100), ("b".to_string(), 100)],
                ),
            ] {
                let restore_root = shared_tempdir("pg-restore-");
                let logger = Arc::new(JobLogger::new());
                let restored = service
                    .rebuild_chain(
                        vec![RestoreFile {
                            url: format!("{}/backups/base.tar.gz?signature={SECRET}", server.uri()),
                            size: Some(bundle_bytes.len().to_string()),
                            key_ciphertext: None,
                            key_b64: None,
                        }],
                        restore_root.path(),
                        &cfg.generated_id,
                        Some(RestoreLogs {
                            restoration_id: "restoration-1".to_string(),
                            count,
                            target_at,
                            encryption_required: false,
                        }),
                        logger.clone(),
                    )
                    .await
                    .unwrap();
                assert_eq!(std::fs::read_dir(restore_root.path()).unwrap().count(), 1);
                let messages = log_messages(logger);
                assert!(
                    messages.iter().all(|message| !message.contains(SECRET)),
                    "{messages:#?}"
                );
                let start_entry = start_commands(&restored.data_dir, restored.major).join("\n");
                let start_index = messages
                    .iter()
                    .position(|message| *message == start_entry)
                    .unwrap_or_else(|| panic!("{messages:#?}"));
                assert_eq!(
                    messages[start_index - 1],
                    format!(
                        "PostgreSQL replays WAL to {replayed_to} on first start, then opens read-write."
                    )
                );
                let clamp_lines: Vec<&String> = messages
                    .iter()
                    .filter(|message| message.starts_with("No transaction in the archived WAL"))
                    .collect();
                let expected_clamp_line = format!(
                    "No transaction in the archived WAL ends after {after_last_commit}; replaying to the end restores the same data."
                );
                if target_at == Some(after_last_commit) {
                    assert_eq!(clamp_lines, [&expected_clamp_line]);
                } else {
                    assert!(clamp_lines.is_empty(), "{clamp_lines:#?}");
                }
                assert_eq!(
                    restored_phases(&restored, &cfg).await,
                    phases,
                    "{target_at:?}"
                );
            }
        }

        #[tokio::test]
        async fn restore_replays_wal_to_target_pg17() {
            pitr_restore_round_trip("17").await;
        }

        #[tokio::test]
        async fn restore_replays_wal_to_target_pg18() {
            pitr_restore_round_trip("18").await;
        }
    }

    mod stream {
        use super::{execute, switch_lsn};
        use crate::core::context::Context;
        use crate::domain::postgres::cluster::pitr::checks::preflight;
        use crate::domain::postgres::cluster::pitr::position::{format_lsn, lineage};
        use crate::domain::postgres::cluster::pitr::spool::{complete_segments, total_bytes};
        use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot, SlotState};
        use crate::domain::postgres::connection;
        use crate::services::api::ApiClient;
        use crate::services::api::models::agent::log_stream::{
            LogCursor, LogStreamReport, LogStreamState,
        };
        use crate::services::api::models::agent::status::{DatabaseStatus, DatabaseStorage};
        use crate::services::config::{DatabaseConfig, DatabasesConfig};
        use crate::services::log_stream::stream::run;
        use crate::services::log_stream::{LogStreamService, ShipLimits};
        use crate::settings::CONFIG;
        use crate::tests::domain::cluster::start_physical_cluster_at;
        use crate::tests::init_tracing_for_test;
        use crate::utils::edge_key::EdgeKey;
        use chrono::{DateTime, Utc};
        use serde_json::{Value, json};
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use testcontainers::ContainerAsync;
        use testcontainers_modules::postgres::Postgres;
        use tokio::task::JoinHandle;
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        const MIB: u64 = 1024 * 1024;
        const SEGMENT_SIZE: u64 = 16 * MIB;
        const SHIP_SECONDS: u64 = 10;

        #[derive(Default)]
        struct Ledger {
            cursor: Option<(u64, String, Value)>,
            declares: Vec<Value>,
            accepted: Vec<Value>,
            conflicts: usize,
            hold_finish: bool,
            reject_all: bool,
            declare_delay: Duration,
        }

        fn position_of(body: &Value, field: &str) -> u64 {
            body[field].as_str().unwrap().parse().unwrap()
        }

        fn cursor_json(cursor: &Option<(u64, String, Value)>) -> Value {
            cursor.as_ref().map_or(Value::Null, |(position, lineage, covered_until)| {
                json!({"position": position.to_string(), "lineage": lineage, "coveredUntil": covered_until})
            })
        }

        impl Ledger {
            fn declare(&mut self, body: Value) -> ResponseTemplate {
                let start = position_of(&body, "startPosition");
                let acceptable = match &self.cursor {
                    None => true,
                    Some((cursor, lineage, _)) => {
                        body["lineage"] != lineage.as_str()
                            || start == *cursor
                            || (start > *cursor && body["gap"] == true)
                    }
                };
                if !acceptable || self.reject_all {
                    self.conflicts += 1;
                    return ResponseTemplate::new(409)
                        .set_body_json(json!({"cursor": cursor_json(&self.cursor)}));
                }
                self.declares.push(body);
                let archive_id = self.declares.len().to_string();
                ResponseTemplate::new(200)
                    .set_delay(self.declare_delay)
                    .set_body_json(json!({
                        "archiveId": archive_id,
                        "copies": [{"storageChannelId": "storage-1", "copyId": format!("copy-{archive_id}")}]
                    }))
            }

            fn finish(&mut self, archive_id: &str, body: Value) -> ResponseTemplate {
                if self.hold_finish {
                    return ResponseTemplate::new(503).set_delay(Duration::from_secs(300));
                }
                let declare = self.declares[archive_id.parse::<usize>().unwrap() - 1].clone();
                let accepted = body["status"] == "success";
                if accepted {
                    self.cursor = Some((
                        position_of(&declare, "endPosition"),
                        declare["lineage"].as_str().unwrap().to_string(),
                        declare["coveredUntil"].clone(),
                    ));
                    self.accepted.push(declare);
                }
                ResponseTemplate::new(200)
                    .set_body_json(json!({"accepted": accepted, "cursor": cursor_json(&self.cursor)}))
            }
        }

        struct LedgerResponder(Arc<Mutex<Ledger>>);

        impl Respond for LedgerResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let mut ledger = self.0.lock().unwrap();
                let parts: Vec<&str> = request.url.path().split('/').collect();
                match parts.as_slice() {
                    [_, "agent", _, "log-archive"] => ledger.declare(body),
                    [_, "agent", _, "log-archive", archive_id] => ledger.finish(archive_id, body),
                    _ => ResponseTemplate::new(200).set_body_json(json!({})),
                }
            }
        }

        struct Source {
            container: ContainerAsync<Postgres>,
            cfg: DatabaseConfig,
            ledger: Arc<Mutex<Ledger>>,
            ctx: Arc<Context>,
            _server: MockServer,
        }

        impl Source {
            fn declares(&self) -> Vec<Value> {
                self.ledger.lock().unwrap().declares.clone()
            }

            fn accepted(&self) -> Vec<Value> {
                self.ledger.lock().unwrap().accepted.clone()
            }

            fn cursor(&self) -> Option<LogCursor> {
                self.ledger.lock().unwrap().cursor.as_ref().map(|(position, lineage, covered_until)| {
                    LogCursor {
                        position: position.to_string(),
                        lineage: lineage.clone(),
                        covered_until: serde_json::from_value(covered_until.clone()).unwrap(),
                    }
                })
            }

            async fn slot(&self, name: &str) -> Option<SlotState> {
                let client = connection::connect(&self.cfg).await.unwrap();
                slots::state(&client, name).await.unwrap()
            }

            async fn durable_restart(&self) -> Option<u64> {
                self.slot(&durable_slot(&self.cfg.generated_id))
                    .await
                    .and_then(|slot| slot.restart_lsn)
            }

            async fn receiving(&self) -> bool {
                self.slot(&work_slot(&self.cfg.generated_id))
                    .await
                    .is_some_and(|slot| slot.active)
            }

            async fn current_lsn(&self) -> u64 {
                let client = connection::connect(&self.cfg).await.unwrap();
                let text: String = client
                    .query_one("SELECT pg_current_wal_lsn()::text", &[])
                    .await
                    .unwrap()
                    .get(0);
                crate::domain::postgres::cluster::pitr::position::parse_lsn(&text).unwrap()
            }

            fn archived_through(&self, lsn: u64) -> bool {
                self.ledger
                    .lock()
                    .unwrap()
                    .cursor
                    .as_ref()
                    .is_some_and(|(position, _, _)| *position >= lsn)
            }

            async fn write(&self, rows: u32) {
                execute(
                    &self.cfg,
                    &format!(
                        "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, {rows})"
                    ),
                )
                .await;
            }
        }

        async fn source() -> Source {
            source_on(None).await
        }

        async fn source_on(host_port: Option<u16>) -> Source {
            init_tracing_for_test();
            let (container, mut cfg) = start_physical_cluster_at(
                "18",
                true,
                &[("max_slot_wal_keep_size", "10GB"), ("autovacuum", "off")],
                host_port,
            )
            .await;
            cfg.generated_id = uuid::Uuid::new_v4().to_string();
            cfg.options = HashMap::from([
                ("method".to_string(), json!("physical")),
                ("pitr".to_string(), json!(true)),
                ("log_ship_seconds".to_string(), json!(SHIP_SECONDS)),
            ]);
            execute(&cfg, "CREATE TABLE marks (id serial PRIMARY KEY, payload text)").await;

            let server = MockServer::start().await;
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            Mock::given(path_regex("^/agent/agent-1/log-archive"))
                .respond_with(LedgerResponder(ledger.clone()))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/tus/files"))
                .respond_with(ResponseTemplate::new(201).insert_header(
                    "Location",
                    format!("{}/tus/files/upload", server.uri()).as_str(),
                ))
                .mount(&server)
                .await;
            Mock::given(method("PATCH"))
                .and(path("/tus/files/upload"))
                .respond_with(ResponseTemplate::new(204))
                .mount(&server)
                .await;
            let ctx = Arc::new(Context {
                edge_key: EdgeKey {
                    server_url: server.uri(),
                    agent_id: "agent-1".to_string(),
                    master_key_b64: String::new(),
                },
                api: ApiClient::new(server.uri()),
                backup_keys: Default::default(),
            });
            Source { container, cfg, ledger, ctx, _server: server }
        }

        fn storage() -> DatabaseStorage {
            serde_json::from_value(json!({"id": "storage-1", "provider": "local", "config": {}})).unwrap()
        }

        fn status(cfg: &DatabaseConfig, action: &str) -> DatabaseStatus {
            serde_json::from_value(json!({
                "dbms": "postgresql-cluster",
                "generatedId": cfg.generated_id,
                "storages": [{"id": "storage-1", "provider": "local", "config": {}}],
                "encrypt": false,
                "data": {
                    "backup": {"action": false, "cron": null},
                    "restore": {"action": false},
                    "logStream": {"action": action, "cursor": null}
                }
            }))
            .unwrap()
        }

        fn spool_of(cfg: &DatabaseConfig) -> PathBuf {
            PathBuf::from(&CONFIG.data_path)
                .join("log-spool")
                .join(&cfg.generated_id)
        }

        struct Running {
            handle: JoinHandle<()>,
            cancel: CancellationToken,
            report: Arc<Mutex<LogStreamReport>>,
            states: Arc<Mutex<Vec<(LogStreamState, bool)>>>,
        }

        impl Running {
            fn report(&self) -> LogStreamReport {
                self.report.lock().unwrap().clone()
            }

            fn reached(&self, state: LogStreamState) -> bool {
                self.states.lock().unwrap().iter().any(|(seen, _)| *seen == state)
            }

            fn reported_an_error(&self) -> bool {
                self.states.lock().unwrap().iter().any(|(_, failing)| *failing)
            }

            async fn stop(self) {
                self.cancel.cancel();
                self.handle.await.unwrap();
            }
        }

        fn start(
            source: &Source,
            cfg: &DatabaseConfig,
            cursor: Option<LogCursor>,
            limits: ShipLimits,
        ) -> Running {
            let report = Arc::new(Mutex::new(LogStreamReport {
                state: LogStreamState::Starting,
                position: None,
                lineage: None,
                error: None,
                gap: None,
            }));
            let cancel = CancellationToken::new();
            let handle = tokio::spawn(run(
                source.ctx.clone(),
                cfg.clone(),
                cursor,
                vec![storage()],
                false,
                limits,
                report.clone(),
                cancel.clone(),
            ));
            let states = Arc::new(Mutex::new(Vec::new()));
            tokio::spawn({
                let report = report.clone();
                let states = states.clone();
                let cancel = cancel.clone();
                async move {
                    while !cancel.is_cancelled() {
                        let state = {
                            let report = report.lock().unwrap();
                            (report.state, report.error.is_some())
                        };
                        {
                            let mut seen = states.lock().unwrap();
                            if seen.last() != Some(&state) {
                                seen.push(state);
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            });
            Running { handle, cancel, report, states }
        }

        async fn eventually(what: &str, seconds: u64, mut check: impl AsyncFnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            while !check().await {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        fn assert_contiguous(archives: &[Value]) {
            for pair in archives.windows(2) {
                assert_eq!(pair[1]["startPosition"], pair[0]["endPosition"], "{archives:#?}");
            }
        }

        fn free_port() -> u16 {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        }

        #[tokio::test]
        async fn stream_ships_contiguous_archives() {
            let source = source().await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            let writing_until = Instant::now() + Duration::from_secs(3 * SHIP_SECONDS);
            while Instant::now() < writing_until {
                source.write(100).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            eventually("two accepted archives", 60, async || source.accepted().len() >= 2).await;
            eventually("the durable slot at the last accepted end", 30, async || {
                let cursor = source.ledger.lock().unwrap().cursor.clone().map(|(position, _, _)| position);
                source.durable_restart().await == cursor
            })
            .await;
            running.stop().await;

            let declares = source.declares();
            assert!(declares.len() >= 2);
            assert_contiguous(&declares);
            assert!(declares.iter().all(|archive| !archive["lastCommitAt"].is_null()), "{declares:#?}");
            assert!(declares.iter().all(|archive| archive["gap"] == false));
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
        }

        #[tokio::test]
        async fn idle_source_ships_nothing() {
            let source = source().await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;
            tokio::time::sleep(Duration::from_secs(3 * SHIP_SECONDS + 2)).await;
            assert_eq!(source.declares().len(), 1, "{:#?}", source.declares());
            assert_eq!(running.report().state, LogStreamState::Streaming);
            running.stop().await;
        }

        #[tokio::test]
        async fn restart_mid_tick_keeps_contiguity() {
            let source = source().await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;

            source.ledger.lock().unwrap().hold_finish = true;
            source.write(100).await;
            eventually("a second declare", 60, async || source.declares().len() == 2).await;
            running.stop().await;
            source.ledger.lock().unwrap().hold_finish = false;

            let cursor = source.cursor();
            let running = start(&source, &source.cfg, cursor, ShipLimits::default());
            source.write(100).await;
            eventually("a second accepted archive", 60, async || source.accepted().len() == 2).await;
            let report = running.report();
            running.stop().await;

            let accepted = source.accepted();
            assert_contiguous(&accepted);
            assert_eq!(accepted[1]["gap"], false);
            assert!(report.gap.is_none(), "{report:?}");
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
        }

        #[tokio::test]
        async fn accepted_before_crash_advances_slot_first() {
            let source = source().await;
            let facts = preflight(&source.cfg).await.unwrap();
            let lineage = lineage(facts.system_identifier, facts.timeline);
            let client = connection::connect(&source.cfg).await.unwrap();
            slots::create_durable(&client, &durable_slot(&source.cfg.generated_id))
                .await
                .unwrap();
            source.write(100).await;
            let accepted_end = switch_lsn(&client).await.div_ceil(SEGMENT_SIZE) * SEGMENT_SIZE;
            source.write(100).await;
            assert!(source.durable_restart().await.unwrap() < accepted_end);
            source.ledger.lock().unwrap().cursor = Some((accepted_end, lineage.clone(), Value::Null));

            let running = start(
                &source,
                &source.cfg,
                Some(LogCursor { position: accepted_end.to_string(), lineage, covered_until: None }),
                ShipLimits::default(),
            );
            eventually("the receiver", 30, async || source.receiving().await).await;
            assert_eq!(source.durable_restart().await, Some(accepted_end));
            tokio::time::sleep(Duration::from_secs(2)).await;
            let spooled = complete_segments(&spool_of(&source.cfg), SEGMENT_SIZE).unwrap();
            assert!(spooled.iter().all(|segment| segment.start >= accepted_end), "{spooled:#?}");

            eventually("an accepted archive", 60, async || source.accepted().len() == 1).await;
            running.stop().await;
            let accepted = source.accepted();
            assert_eq!(position_of(&accepted[0], "startPosition"), accepted_end);
            assert_eq!(accepted[0]["gap"], false);
            assert_eq!(source.declares().len(), 1);
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
        }

        #[tokio::test]
        async fn lost_slot_reports_gap() {
            let source = source().await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;
            running.stop().await;
            let old_cursor = source.cursor().unwrap();

            eventually("the work slot released", 30, async || !source.receiving().await).await;
            let client = connection::connect(&source.cfg).await.unwrap();
            slots::drop_if_exists(&client, &work_slot(&source.cfg.generated_id)).await.unwrap();
            slots::drop_if_exists(&client, &durable_slot(&source.cfg.generated_id)).await.unwrap();
            source.write(100).await;
            switch_lsn(&client).await;
            source.write(100).await;
            client.batch_execute("CHECKPOINT").await.unwrap();

            let running = start(&source, &source.cfg, Some(old_cursor.clone()), ShipLimits::default());
            eventually("a reported gap", 30, async || running.report().gap.is_some()).await;
            let gap = running.report().gap.unwrap();
            assert_eq!(gap.from, old_cursor.position);
            assert!(gap.to.parse::<u64>().unwrap() > old_cursor.position.parse::<u64>().unwrap());

            source.write(100).await;
            eventually("an archive after the gap", 60, async || source.accepted().len() == 2).await;
            running.stop().await;
            let accepted = source.accepted();
            assert_eq!(accepted[1]["gap"], true);
            assert!(position_of(&accepted[1], "startPosition") > position_of(&accepted[0], "endPosition"));
        }

        #[tokio::test]
        async fn server_restart_resumes_without_gap() {
            let source = source_on(Some(free_port())).await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;

            source.container.stop_with_timeout(Some(10)).await.unwrap();
            source.container.start().await.unwrap();
            eventually("the server back", 60, async || connection::connect(&source.cfg).await.is_ok()).await;
            for _ in 0..5 {
                source.write(100).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let written = source.current_lsn().await;
            eventually("the writes after the restart archived", 120, async || {
                source.archived_through(written)
            })
            .await;
            let broke = running.reached(LogStreamState::Broken);
            running.stop().await;

            let declares = source.declares();
            let accepted = source.accepted();
            assert_contiguous(&accepted);
            assert!(declares.iter().all(|archive| archive["gap"] == false), "{declares:#?}");
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
            assert!(!broke);
        }

        #[tokio::test]
        async fn burst_ships_before_interval_and_pauses_above_limit() {
            let source = source().await;
            let mut cfg = source.cfg.clone();
            cfg.options.insert("log_ship_seconds".to_string(), json!(60));
            source.ledger.lock().unwrap().declare_delay = Duration::from_secs(3);
            let limits = ShipLimits { ship_bytes: 32 * MIB, pause_bytes: 64 * MIB };
            let started = Instant::now();
            let running = start(&source, &cfg, None, limits);
            eventually("the receiver", 30, async || source.receiving().await).await;

            let bulk = tokio::spawn({
                let cfg = cfg.clone();
                async move {
                    for _ in 0..10 {
                        execute(
                            &cfg,
                            "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 20000)",
                        )
                        .await;
                    }
                }
            });

            let spool = spool_of(&cfg);
            let mut first_declare_after = None;
            let mut paused_above_limit = false;
            while (first_declare_after.is_none() || !paused_above_limit || !bulk.is_finished())
                && started.elapsed() < Duration::from_secs(120)
            {
                let complete = complete_segments(&spool, SEGMENT_SIZE)
                    .map(|segments| total_bytes(&segments))
                    .unwrap_or(0);
                if complete > limits.pause_bytes && !source.receiving().await {
                    paused_above_limit = true;
                }
                if first_declare_after.is_none() && !source.declares().is_empty() {
                    first_declare_after = Some(started.elapsed());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            bulk.await.unwrap();
            let first_declare_after = first_declare_after.expect("no declare");
            assert!(first_declare_after < Duration::from_secs(60), "{first_declare_after:?}");
            assert!(paused_above_limit);
            eventually("the receiver resumed", 120, async || source.receiving().await).await;
            running.stop().await;
            assert_contiguous(&source.accepted());
        }

        #[tokio::test]
        async fn broken_on_preflight_failure() {
            let source = source().await;
            execute(
                &source.cfg,
                "CREATE ROLE limited LOGIN REPLICATION NOSUPERUSER PASSWORD 'changeme'",
            )
            .await;
            let limited = DatabaseConfig { username: "limited".to_string(), ..source.cfg.clone() };
            let running = start(&source, &limited, None, ShipLimits::default());
            eventually("a broken stream", 30, async || running.report().state == LogStreamState::Broken).await;
            let report = running.report();
            running.stop().await;
            assert!(
                report.error.as_deref().unwrap_or_default().contains("GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited;"),
                "{report:?}"
            );
            assert!(source.slot(&durable_slot(&source.cfg.generated_id)).await.is_none());
            assert!(source.slot(&work_slot(&source.cfg.generated_id)).await.is_none());
        }

        #[tokio::test]
        async fn drop_action_removes_both_slots() {
            let source = source().await;
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut service = LogStreamService::new(source.ctx.clone());
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the receiver", 30, async || source.receiving().await).await;
            assert!(spool_of(&source.cfg).is_dir());

            let generated_id = source.cfg.generated_id.clone();
            let unreachable = DatabaseConfig { port: free_port(), ..source.cfg.clone() };
            service.reconcile(
                &[status(&unreachable, "drop")],
                &DatabasesConfig { databases: vec![unreachable.clone()] },
            );
            eventually("the failed drop reported", 30, async || {
                service.reports()[&generated_id].error.is_some()
            })
            .await;
            assert_ne!(service.reports()[&generated_id].state, LogStreamState::Stopped);
            assert!(source.slot(&durable_slot(&generated_id)).await.is_some());

            service.reconcile(&[status(&source.cfg, "drop")], &configs);
            eventually("both slots and the spool gone", 30, async || {
                source.slot(&durable_slot(&generated_id)).await.is_none()
                    && source.slot(&work_slot(&generated_id)).await.is_none()
                    && !spool_of(&source.cfg).exists()
                    && service.reports()[&generated_id].state == LogStreamState::Stopped
            })
            .await;
            assert!(service.reports()[&generated_id].error.is_none());
        }

        #[tokio::test]
        async fn failed_drop_keeps_its_connection_settings_for_retries() {
            let source = source().await;
            let generated_id = source.cfg.generated_id.clone();
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut service = LogStreamService::new(source.ctx.clone());
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the receiver", 30, async || source.receiving().await).await;

            let proxied_port = free_port();
            let proxied = DatabaseConfig { port: proxied_port, ..source.cfg.clone() };
            let no_config = DatabasesConfig { databases: vec![] };
            service.reconcile(
                &[status(&proxied, "drop")],
                &DatabasesConfig { databases: vec![proxied.clone()] },
            );
            eventually("the first drop failed", 30, async || {
                service.reports()[&generated_id].error.is_some()
            })
            .await;
            let first_error = service.reports()[&generated_id].error.clone().unwrap();

            service.reconcile(&[status(&proxied, "drop")], &no_config);
            tokio::time::sleep(Duration::from_secs(3)).await;
            let retried = service.reports()[&generated_id].clone();
            assert!(!retried.error.as_deref().unwrap().contains("no connection settings"), "{retried:?}");
            assert_ne!(retried.state, LogStreamState::Stopped);
            assert!(source.slot(&durable_slot(&generated_id)).await.is_some(), "{first_error}");

            let forwarded = tokio::net::TcpListener::bind(("127.0.0.1", proxied_port)).await.unwrap();
            let upstream = (source.cfg.host.clone(), source.cfg.port);
            let forwarder = tokio::spawn(async move {
                loop {
                    let (mut inbound, _) = forwarded.accept().await.unwrap();
                    let upstream = upstream.clone();
                    tokio::spawn(async move {
                        if let Ok(mut outbound) = tokio::net::TcpStream::connect(upstream).await {
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                    });
                }
            });
            service.reconcile(&[status(&proxied, "drop")], &no_config);
            eventually("both slots dropped through the captured settings", 60, async || {
                source.slot(&durable_slot(&generated_id)).await.is_none()
                    && source.slot(&work_slot(&generated_id)).await.is_none()
                    && service.reports()[&generated_id].state == LogStreamState::Stopped
            })
            .await;
            forwarder.abort();
        }

        #[tokio::test]
        async fn second_stream_on_same_source_reports_broken() {
            let source = source().await;
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut first = LogStreamService::new(source.ctx.clone());
            first.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the first receiver", 30, async || source.receiving().await).await;

            let mut second = LogStreamService::new(source.ctx.clone());
            let second_started = Instant::now();
            second.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the second stream failing", 30, async || {
                second.reports()[&source.cfg.generated_id].error.is_some()
            })
            .await;
            let report = second.reports()[&source.cfg.generated_id].clone();
            assert!(report.error.as_deref().unwrap_or_default().contains("active"), "{report:?}");
            assert_ne!(report.state, LogStreamState::Broken, "{report:?}");
            eventually("the second stream broken", 90, async || {
                second.reports()[&source.cfg.generated_id].state == LogStreamState::Broken
            })
            .await;
            assert!(second_started.elapsed() > Duration::from_secs(3 * SHIP_SECONDS));

            source.write(100).await;
            eventually("the first stream shipping", 60, async || source.accepted().len() == 1).await;
            assert_eq!(first.reports()[&source.cfg.generated_id].state, LogStreamState::Streaming);
        }

        #[tokio::test]
        async fn cursor_ahead_of_server_is_refused() {
            let source = source().await;
            let facts = preflight(&source.cfg).await.unwrap();
            let lineage = lineage(facts.system_identifier, facts.timeline);
            let ahead = (source.current_lsn().await.div_ceil(SEGMENT_SIZE) + 4) * SEGMENT_SIZE;
            source.ledger.lock().unwrap().cursor = Some((ahead, lineage.clone(), Value::Null));
            let spool = spool_of(&source.cfg);
            std::fs::create_dir_all(&spool).unwrap();
            let spooled = spool.join(format!("{:08X}0000000000000001", facts.timeline));
            std::fs::write(&spooled, b"wal").unwrap();

            let running = start(
                &source,
                &source.cfg,
                Some(LogCursor { position: ahead.to_string(), lineage, covered_until: None }),
                ShipLimits::default(),
            );
            source.write(100).await;
            eventually("a broken stream", 30, async || running.report().state == LogStreamState::Broken).await;
            tokio::time::sleep(Duration::from_secs(SHIP_SECONDS + 2)).await;
            let report = running.report();
            running.stop().await;

            let error = report.error.unwrap_or_default();
            assert!(error.starts_with("The server's WAL ("), "{error}");
            assert!(
                error.ends_with(&format!(
                    ") is behind the archived position ({}): the source was restored or rolled back. Turn point-in-time recovery off and on again, then take a new full backup.",
                    format_lsn(ahead)
                )),
                "{error}"
            );
            assert_eq!(report.state, LogStreamState::Broken);
            assert!(source.declares().is_empty(), "{:#?}", source.declares());
            assert!(spooled.is_file());
            assert!(!source.receiving().await);
        }

        #[tokio::test]
        async fn fresh_start_over_lost_slot_recreates_it() {
            let source = source().await;
            let durable = durable_slot(&source.cfg.generated_id);
            let client = connection::connect(&source.cfg).await.unwrap();
            client
                .execute("SELECT pg_create_physical_replication_slot($1, false)", &[&durable])
                .await
                .unwrap();
            assert!(source.slot(&durable).await.is_some_and(|slot| slot.restart_lsn.is_none()));

            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("an accepted archive", 60, async || source.accepted().len() == 1).await;
            running.stop().await;
            assert!(source.durable_restart().await.is_some());
        }

        #[tokio::test]
        async fn drop_without_config_reports_error() {
            let source = source().await;
            let generated_id = source.cfg.generated_id.clone();
            let no_config = DatabasesConfig { databases: vec![] };

            let mut unconfigured = LogStreamService::new(source.ctx.clone());
            unconfigured.reconcile(&[status(&source.cfg, "drop")], &no_config);
            eventually("the failed drop reported", 30, async || {
                unconfigured.reports()[&generated_id].error.is_some()
            })
            .await;
            let report = unconfigured.reports()[&generated_id].clone();
            assert_eq!(report.state, LogStreamState::Stalled);
            assert_eq!(
                report.error.as_deref(),
                Some("Cannot drop the replication slots: no connection settings for this source")
            );

            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut service = LogStreamService::new(source.ctx.clone());
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the receiver", 30, async || source.receiving().await).await;
            service.reconcile(&[status(&source.cfg, "drop")], &no_config);
            eventually("both slots dropped with the running stream's settings", 30, async || {
                source.slot(&durable_slot(&generated_id)).await.is_none()
                    && source.slot(&work_slot(&generated_id)).await.is_none()
                    && service.reports()[&generated_id].state == LogStreamState::Stopped
            })
            .await;
            assert!(!spool_of(&source.cfg).exists());
        }

        #[tokio::test]
        async fn vanished_source_stops_and_removes_its_spool() {
            let source = source().await;
            let generated_id = source.cfg.generated_id.clone();
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut service = LogStreamService::new(source.ctx.clone());
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the receiver", 30, async || source.receiving().await).await;
            assert!(spool_of(&source.cfg).is_dir());

            service.reconcile(&[], &configs);
            assert!(!service.reports().contains_key(&generated_id));
            eventually("the stream stopped and its spool removed", 30, async || {
                !source.receiving().await && !spool_of(&source.cfg).exists()
            })
            .await;
        }

        #[tokio::test]
        async fn rejected_archives_report_stalled() {
            let source = source().await;
            source.ledger.lock().unwrap().reject_all = true;
            let started = Instant::now();
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a stalled stream", 120, async || running.report().state == LogStreamState::Stalled).await;
            let stalled_after = started.elapsed();
            let report = running.report();
            running.stop().await;

            assert!(stalled_after > Duration::from_secs(3 * SHIP_SECONDS), "{stalled_after:?}");
            assert!(report.error.is_some(), "{report:?}");
            assert!(source.accepted().is_empty());
            assert!(source.ledger.lock().unwrap().conflicts >= 2);
        }

        const BULK_INSERT: &str =
            "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 40000)";

        async fn watch_spool(cfg: DatabaseConfig, pause_bytes: u64, done: CancellationToken) -> (bool, bool) {
            let spool = spool_of(&cfg);
            let work = work_slot(&cfg.generated_id);
            let client = connection::connect(&cfg).await.unwrap();
            let mut paused_above_limit = false;
            let mut receiving_above_limit_since: Option<Instant> = None;
            let mut kept_receiving_above_limit = false;
            while !done.is_cancelled() {
                let complete = complete_segments(&spool, SEGMENT_SIZE)
                    .map(|segments| total_bytes(&segments))
                    .unwrap_or(0);
                let receiving = slots::state(&client, &work).await.unwrap().is_some_and(|slot| slot.active);
                if complete > pause_bytes && receiving {
                    let since = *receiving_above_limit_since.get_or_insert_with(Instant::now);
                    kept_receiving_above_limit |= since.elapsed() > Duration::from_secs(1);
                } else {
                    receiving_above_limit_since = None;
                    paused_above_limit |= complete > pause_bytes;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (paused_above_limit, kept_receiving_above_limit)
        }

        #[tokio::test]
        async fn long_transaction_keeps_shipping_under_back_pressure() {
            let source = source().await;
            let first = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;
            first.stop().await;
            let cursor = source.cursor().unwrap();
            let known_covered = cursor.covered_until.unwrap();

            let transaction = connection::connect(&source.cfg).await.unwrap();
            transaction.batch_execute("BEGIN").await.unwrap();
            for _ in 0..5 {
                transaction.batch_execute(BULK_INSERT).await.unwrap();
            }

            let mut cfg = source.cfg.clone();
            cfg.options.insert("log_ship_seconds".to_string(), json!(60));
            source.ledger.lock().unwrap().declare_delay = Duration::from_secs(1);
            let limits = ShipLimits { ship_bytes: 32 * MIB, pause_bytes: 64 * MIB };
            let done = CancellationToken::new();
            let watcher = tokio::spawn(watch_spool(cfg.clone(), limits.pause_bytes, done.clone()));
            let running = start(&source, &cfg, Some(cursor), limits);
            let deadline = Instant::now() + Duration::from_secs(120);
            while source.accepted().len() < 3 && Instant::now() < deadline {
                transaction
                    .batch_execute(
                        "INSERT INTO marks (payload) SELECT repeat('x', 1000) FROM generate_series(1, 10000)",
                    )
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let during = source.accepted();
            transaction.batch_execute("COMMIT").await.unwrap();
            done.cancel();
            let (paused_above_limit, kept_receiving_above_limit) = watcher.await.unwrap();
            let stalled = running.reached(LogStreamState::Stalled);
            let failed = running.reported_an_error();
            running.stop().await;

            assert!(during.len() >= 3, "{during:#?}");
            assert_contiguous(&during);
            assert!(during[1..].iter().all(|archive| archive["lastCommitAt"].is_null()), "{during:#?}");
            assert_eq!(
                serde_json::from_value::<DateTime<Utc>>(during[1]["coveredUntil"].clone()).unwrap(),
                known_covered
            );
            assert!(paused_above_limit);
            assert!(!kept_receiving_above_limit);
            assert!(!stalled);
            assert!(!failed);
        }

        #[tokio::test]
        async fn receiver_exit_restarts_the_cycle() {
            let source = source().await;
            let running = start(&source, &source.cfg, None, ShipLimits::default());
            source.write(100).await;
            eventually("a first archive", 60, async || source.accepted().len() == 1).await;

            let work = work_slot(&source.cfg.generated_id);
            let client = connection::connect(&source.cfg).await.unwrap();
            client
                .execute(
                    "SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots WHERE slot_name = $1 AND active",
                    &[&work],
                )
                .await
                .unwrap();
            eventually("the walsender gone", 30, async || !source.receiving().await).await;
            slots::drop_if_exists(&client, &work).await.unwrap();
            eventually("the work slot copied again", 60, async || source.receiving().await).await;

            source.write(100).await;
            let written = source.current_lsn().await;
            eventually("the writes archived", 90, async || source.archived_through(written)).await;
            let broke = running.reached(LogStreamState::Broken);
            running.stop().await;

            let declares = source.declares();
            assert_contiguous(&source.accepted());
            assert!(declares.iter().all(|archive| archive["gap"] == false), "{declares:#?}");
            assert_eq!(source.ledger.lock().unwrap().conflicts, 0);
            assert!(!broke);
        }

        #[tokio::test]
        async fn config_change_restarts_the_stream() {
            let source = source().await;
            let generated_id = source.cfg.generated_id.clone();
            let configs = DatabasesConfig { databases: vec![source.cfg.clone()] };
            let mut service = LogStreamService::new(source.ctx.clone());
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            eventually("the receiver", 30, async || source.receiving().await).await;
            service.reconcile(&[status(&source.cfg, "stream")], &configs);
            assert_eq!(service.reports()[&generated_id].state, LogStreamState::Streaming);

            let rotated = DatabaseConfig { password: "rotated".to_string(), ..source.cfg.clone() };
            service.reconcile(
                &[status(&rotated, "stream")],
                &DatabasesConfig { databases: vec![rotated.clone()] },
            );
            eventually("the stream restarted with the new password", 30, async || {
                service.reports()[&generated_id]
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("password authentication failed"))
            })
            .await;
            assert_ne!(service.reports()[&generated_id].state, LogStreamState::Broken);
        }
    }
}

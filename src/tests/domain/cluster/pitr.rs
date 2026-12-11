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
    fn waldump_reads_commits_in_utc_whatever_the_zone() {
        let output = "rmgr: Transaction len: 34, desc: COMMIT 2026-12-11 11:00:00.000000 CET";
        assert_eq!(
            parse_last_commit(output).unwrap().to_rfc3339(),
            "2026-12-11T10:00:00+00:00"
        );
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
}

use super::super::start_physical_cluster_with;
use crate::domain::postgres::cluster::pitr::checks::preflight;
use crate::domain::postgres::cluster::pitr::spool::{complete_segments, contiguous_run};
use crate::domain::postgres::cluster::pitr::waldump::last_commit;
use crate::domain::postgres::cluster::pitr::{durable_slot, slots, work_slot};
use crate::domain::postgres::connection::{self, select_pg_path};
use crate::services::config::DatabaseConfig;
use crate::tests::init_tracing_for_test;
use chrono::{DateTime, Utc};
use std::process::Command;
use std::time::SystemTime;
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
        assert_eq!(
            message,
            format!(
                "The role limited cannot force a WAL switch. Run in database {}: GRANT EXECUTE ON FUNCTION pg_switch_wal() TO limited;",
                cfg.database
            )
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
        client.batch_execute("BEGIN; CREATE TABLE marks_ddl (id int)").await.unwrap();
        let noted_at: DateTime<Utc> = client
            .query_one("SELECT now()", &[])
            .await
            .unwrap()
            .get::<_, SystemTime>(0)
            .into();
        client.batch_execute("COMMIT").await.unwrap();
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

mod restore;
mod stream;

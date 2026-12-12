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

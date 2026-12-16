use serde_json::json;

use crate::services::api::endpoints::agent::backup::{BackupUpdateRequest, LogBase, PhysicalOutcome};
use crate::services::api::models::agent::backup::{BackupResponse, BackupUploadResponse};
use crate::services::api::models::agent::restore::ResultRestoreResponse;
use crate::services::api::models::agent::status::{DatabaseStatus, DatabaseStorage, PingResult, RestoreInfo};

#[test]
fn backup_response_deserializes_nested_backup_id() {
    let response: BackupResponse = serde_json::from_value(json!({
        "message": "created",
        "backup": {
            "id": "backup-123"
        }
    }))
    .unwrap();

    assert_eq!(response.message, "created");
    assert_eq!(response.backup.id, "backup-123");
}

#[test]
fn backup_upload_response_deserializes_storage_payload() {
    let response: BackupUploadResponse = serde_json::from_value(json!({
        "message": "uploaded",
        "backupStorage": {
            "id": "storage-456"
        }
    }))
    .unwrap();

    assert_eq!(response.message, "uploaded");
    assert_eq!(response.backup_storage.id, "storage-456");
}

#[test]
fn restore_response_deserializes_status() {
    let response: ResultRestoreResponse = serde_json::from_value(json!({
        "message": "ok",
        "status": true
    }))
    .unwrap();

    assert_eq!(response.message, "ok");
    assert!(response.status);
}

#[test]
fn ping_result_deserializes_and_normalizes_storage_config_keys() {
    let payload = json!({
        "agent": {
            "id": "agent-1",
            "lastContact": "2026-03-22T10:00:00Z"
        },
        "databases": [{
            "dbms": "postgres",
            "generatedId": "db-1",
            "storages": [{
                "id": "storage-1",
                "provider": "s3",
                "config": {
                    "bucketName": "agent-backups",
                    "nestedConfig": {
                        "regionName": "eu-west-3"
                    },
                    "allowedRegions": [
                        { "regionCode": "eu-west-3" }
                    ]
                }
            }],
            "encrypt": true,
            "data": {
                "backup": {
                    "action": true,
                    "cron": "*/5 * * * *"
                },
                "restore": {
                    "action": false,
                    "file": null,
                    "metaFile": null
                }
            }
        }]
    });

    let result: PingResult = serde_json::from_value(payload).unwrap();
    let storage = &result.databases[0].storages[0];

    assert_eq!(result.agent.id, "agent-1");
    assert_eq!(result.agent.last_contact, "2026-03-22T10:00:00Z");
    assert_eq!(result.databases[0].generated_id, "db-1");
    assert_eq!(storage.provider, "s3");
    assert_eq!(
        storage.config["bucket_name"].as_str(),
        Some("agent-backups")
    );
    assert_eq!(
        storage.config["nested_config"]["region_name"].as_str(),
        Some("eu-west-3")
    );
    assert_eq!(
        storage.config["allowed_regions"][0]["region_code"].as_str(),
        Some("eu-west-3")
    );
    assert_eq!(
        result.databases[0].data.backup.cron.as_deref(),
        Some("*/5 * * * *")
    );
    assert!(result.databases[0].data.backup.action);
    assert!(!result.databases[0].data.restore.action);
    assert!(result.databases[0].data.restore.file.is_none());
    assert!(result.databases[0].data.restore.meta_file.is_none());
}

#[test]
fn database_status_legacy_plaintext_storages() {
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgres",
        "generatedId": "gen-1",
        "storages": [ { "id": "s1", "config": { "bucket": "b" }, "provider": "s3" } ],
        "encrypt": true,
        "data": {
            "backup": { "action": false, "cron": null },
            "restore": { "action": false, "file": null, "metaFile": null, "size": null }
        }
    })).unwrap();

    assert_eq!(status.storages.len(), 1);
    assert_eq!(status.storages_encrypted, None);
    assert!(status.storages_ciphertext.is_none());
}

#[test]
fn database_status_encrypted_envelope() {
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgres",
        "generatedId": "gen-1",
        "storages": [],
        "storages_encrypted": true,
        "storages_ciphertext": "AQIDBA==",
        "encrypt": true,
        "data": {
            "backup": { "action": true, "cron": null },
            "restore": { "action": false, "file": null, "metaFile": null, "size": null }
        }
    })).unwrap();

    assert!(status.storages.is_empty());
    assert_eq!(status.storages_encrypted, Some(true));
    assert_eq!(status.storages_ciphertext.as_deref(), Some("AQIDBA=="));
}

#[test]
fn database_status_defaults_config_fields_absent() {
    let json = r#"{
        "dbms": "postgresql",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": false,
        "data": { "backup": { "action": false, "cron": null },
                  "restore": { "action": false, "file": null, "metaFile": null, "size": null } }
    }"#;
    let status: crate::services::api::models::agent::status::DatabaseStatus =
        serde_json::from_str(json).unwrap();
    assert_eq!(status.config_encrypted, None);
    assert!(status.config_ciphertext.is_none());
    assert!(status.resolved_config.is_none());
}

#[test]
fn resolve_dashboard_config_decrypts_full_entry() {
    use crate::services::status::resolve_dashboard_config;
    use base64::{engine::general_purpose, Engine};

    // 32-byte master key, base64 STANDARD (matches decrypt_json_gcm).
    let master_key_b64 = general_purpose::STANDARD.encode([7u8; 32]);

    // Full agent-entry shape the dashboard encrypts.
    let entry = r#"{
        "name": "Dashboard PG",
        "type": "postgresql",
        "database": "app",
        "username": "postgres",
        "password": "s3cret",
        "port": 5432,
        "host": "10.0.0.10",
        "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
    }"#;
    let ciphertext = encrypt_json_gcm(entry.as_bytes(), &master_key_b64);

    let mut status: crate::services::api::models::agent::status::DatabaseStatus =
        serde_json::from_str(
            r#"{
                "dbms": "postgresql",
                "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
                "encrypt": false,
                "config_encrypted": true,
                "config_ciphertext": "PLACEHOLDER",
                "data": { "backup": { "action": false, "cron": null },
                          "restore": { "action": false, "file": null, "metaFile": null, "size": null } }
            }"#,
        )
        .unwrap();
    status.config_ciphertext = Some(ciphertext);

    resolve_dashboard_config(&mut status, &master_key_b64).unwrap();

    let cfg = status.resolved_config.expect("resolved");
    assert_eq!(cfg.name, "Dashboard PG");
    assert_eq!(cfg.password, "s3cret");
    assert_eq!(cfg.host, "10.0.0.10");
    assert_eq!(cfg.db_type.as_str(), "postgresql");
}

#[test]
fn resolve_dashboard_config_noop_when_not_encrypted() {
    use crate::services::status::resolve_dashboard_config;
    let mut status: crate::services::api::models::agent::status::DatabaseStatus =
        serde_json::from_str(
            r#"{
                "dbms": "postgresql",
                "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
                "encrypt": false,
                "data": { "backup": { "action": false, "cron": null },
                          "restore": { "action": false, "file": null, "metaFile": null, "size": null } }
            }"#,
        )
        .unwrap();
    resolve_dashboard_config(&mut status, "unused").unwrap();
    assert!(status.resolved_config.is_none());
}

#[test]
fn ping_without_engine_fields_defaults_to_none() {
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "files",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": false,
        "data": { "backup": { "action": false, "cron": null },
                  "restore": { "action": false, "file": null, "metaFile": null, "size": null } }
    }))
    .unwrap();
    assert!(status.data.backup.engine.is_none());
    assert!(status.data.restore.engine.is_none());
    assert!(status.data.restore.snapshot_id.is_none());
    assert!(status.data.restore.storage.is_none());
}

#[test]
fn resolve_restore_storage_decrypts_the_snapshot_channel() {
    use crate::services::status::resolve_restore_storage;
    use base64::{engine::general_purpose, Engine};

    let master_key_b64 = general_purpose::STANDARD.encode([7u8; 32]);
    let channel = r#"[{"id":"ch-1","provider":"s3","folderName":"backups","config":{"endPointUrl":"s3.example.com","bucketName":"b"}}]"#;
    let snapshot_id = "ab".repeat(32);

    let mut status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "files",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": false,
        "data": {
            "backup": { "action": false, "cron": "0 * * * *", "engine": "restic" },
            "restore": { "action": true, "file": null, "metaFile": null, "size": null,
                         "engine": "restic", "snapshotId": snapshot_id,
                         "storageCiphertext": encrypt_json_gcm(channel.as_bytes(), &master_key_b64) }
        }
    }))
    .unwrap();

    assert_eq!(status.data.backup.engine.as_deref(), Some("restic"));
    assert_eq!(status.data.restore.snapshot_id.as_deref(), Some(snapshot_id.as_str()));

    resolve_restore_storage(&mut status, &master_key_b64).unwrap();

    let storage = status.data.restore.storage.expect("decrypted");
    assert_eq!(storage.id, "ch-1");
    assert_eq!(storage.provider, "s3");
    assert_eq!(storage.folder_name.as_deref(), Some("backups"));
}

#[test]
fn resolve_restore_storage_rejects_a_bad_ciphertext() {
    use crate::services::status::resolve_restore_storage;
    use base64::{engine::general_purpose, Engine};

    let mut status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "files",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": false,
        "data": { "backup": { "action": false, "cron": null },
                  "restore": { "action": true, "engine": "restic", "storageCiphertext": "bm9wZQ==" } }
    }))
    .unwrap();
    assert!(resolve_restore_storage(&mut status, &general_purpose::STANDARD.encode([7u8; 32])).is_err());
    assert!(status.data.restore.storage.is_none());
}

pub(crate) fn encrypt_json_gcm(plaintext: &[u8], master_key_b64: &str) -> String {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Key, Nonce};
    use base64::{engine::general_purpose, Engine};

    let key_bytes = general_purpose::STANDARD.decode(master_key_b64).unwrap();
    let key = Key::<Aes256Gcm>::try_from(key_bytes.as_slice()).unwrap();
    let cipher = Aes256Gcm::new(&key);
    let nonce_bytes = [0u8; 12];
    let nonce = Nonce::try_from(&nonce_bytes[..]).unwrap();
    let ct = cipher.encrypt(&nonce, plaintext).unwrap();
    let mut data = nonce_bytes.to_vec();
    data.extend_from_slice(&ct);
    general_purpose::STANDARD.encode(data)
}

#[test]
fn ping_payload_sends_method_only_when_set() {
    use crate::services::api::endpoints::status::DatabasePayload;
    let payload = |method: Option<&'static str>| DatabasePayload {
        name: "docs",
        dbms: "files",
        generated_id: "g",
        ping_status: true,
        method,
        pitr: None,
        log_stream: None,
    };
    let with = serde_json::to_value(payload(Some("sync"))).unwrap();
    assert_eq!(with["method"], "sync");
    let without = serde_json::to_value(payload(None)).unwrap();
    assert!(without.get("method").is_none(), "{without}");
}

#[test]
fn ping_payload_reports_pitr_for_local_cluster_only() {
    use crate::services::api::endpoints::status::DatabasePayload;
    use crate::services::config::{build_config, InputDatabaseConfig};
    use crate::services::dashboard_config::local_only_ids;
    use crate::services::status::payload_pitr;
    let build = |db_type: &str| {
        let json = format!(
            r#"{{ "name": "x", "type": "{db_type}", "username": "u", "password": "p", "port": 5432, "host": "h", "database": "d",
                   "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
                   "options": {{ "method": "physical", "pitr": true }} }}"#
        );
        build_config(serde_json::from_str::<InputDatabaseConfig>(&json).unwrap())
    };
    let cluster = build("postgresql-cluster").unwrap();
    let local_ids = local_only_ids(&[cluster.clone()], &[]);
    assert_eq!(payload_pitr(&cluster, &local_ids), Some(true));
    assert_eq!(payload_pitr(&cluster, &Default::default()), None);
    let mysql = build_config(
        serde_json::from_str::<InputDatabaseConfig>(
            r#"{ "name": "m", "type": "mysql", "username": "u", "password": "p", "port": 3306, "host": "h", "database": "d",
                 "generated_id": "26678159-ff7e-4c97-8c83-0adeff214681" }"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(payload_pitr(&mysql, &local_only_ids(&[mysql.clone()], &[])), None);
    let payload = |pitr: Option<bool>| DatabasePayload {
        name: "x",
        dbms: "postgresql-cluster",
        generated_id: "g",
        ping_status: true,
        method: None,
        pitr,
        log_stream: None,
    };
    assert_eq!(serde_json::to_value(payload(Some(true))).unwrap()["pitr"], true);
    assert!(serde_json::to_value(payload(None)).unwrap().get("pitr").is_none());
}

#[test]
fn upload_status_sends_stats_only_when_set() {
    use crate::services::api::endpoints::agent::backup::upload::status::StatusUploadRequest;
    use crate::domain::files::sync::stats::SyncStats;
    let request = |stats: Option<serde_json::Value>| StatusUploadRequest {
        generated_id: "g".into(),
        backup_storage_id: "bs".into(),
        status: "success".into(),
        path: "p".into(),
        size: 3,
        backup_id: "b".into(),
        stats,
        encryption_key: None,
    };
    let sync = SyncStats { transfers: 2, deletes: 1, replica_bytes: Some(8), ..Default::default() };
    let with = serde_json::to_value(request(Some(sync.report()))).unwrap();
    assert_eq!(with["stats"], serde_json::json!({"filesTransferred": 2, "filesDeleted": 1, "replicaBytes": 8}));
    let unmeasured = SyncStats::default().report();
    assert!(unmeasured["replicaBytes"].is_null(), "{unmeasured}");
    let without = serde_json::to_value(request(None)).unwrap();
    assert!(without.get("stats").is_none(), "{without}");
}

#[test]
fn backup_response_without_parent_still_parses() {
    let response: BackupResponse = serde_json::from_value(json!({
        "message": "created",
        "backup": { "id": "backup-123" }
    }))
    .unwrap();

    assert!(response.parent.is_none());
}

#[test]
fn backup_response_parses_parent_offer() {
    let response: BackupResponse = serde_json::from_value(json!({
        "message": "created",
        "backup": { "id": "backup-123" },
        "parent": {
            "backupId": "parent-1",
            "chainStartedAt": "2026-11-09T10:00:00.000Z",
            "manifest": "H4sIAAAA"
        }
    }))
    .unwrap();

    let parent = response.parent.unwrap();
    assert_eq!(parent.backup_id, "parent-1");
    assert_eq!(parent.chain_started_at.to_rfc3339(), "2026-11-09T10:00:00+00:00");
    assert_eq!(parent.manifest, "H4sIAAAA");
    assert!(!parent.scheduled_fulls);
}

#[test]
fn backup_response_parses_scheduled_fulls() {
    let response: BackupResponse = serde_json::from_value(json!({
        "message": "created",
        "backup": { "id": "backup-123" },
        "parent": {
            "backupId": "parent-1",
            "chainStartedAt": "2026-11-09T10:00:00.000Z",
            "manifest": "H4sIAAAA",
            "scheduledFulls": true
        }
    }))
    .unwrap();

    assert!(response.parent.unwrap().scheduled_fulls);
}

fn update_request(physical: Option<&PhysicalOutcome>) -> serde_json::Value {
    serde_json::to_value(BackupUpdateRequest::new(
        "backup-1".to_string(),
        "success".to_string(),
        Some(10),
        "gen-1".to_string(),
        vec![],
        1.0,
        physical,
    ))
    .unwrap()
}

#[test]
fn archive_update_request_has_no_physical_keys() {
    let body = update_request(None);

    assert!(body.get("parentBackupId").is_none());
    assert!(body.get("manifest").is_none());
}

#[test]
fn physical_update_request_serializes_null_parent_for_full() {
    let outcome = PhysicalOutcome {
        parent_backup_id: None,
        manifest: "abc".to_string(),
        log_base: None,
    };
    let body = update_request(Some(&outcome));

    assert!(body.get("parentBackupId").unwrap().is_null());
    assert_eq!(body["manifest"], "abc");
}

#[test]
fn backup_update_serializes_log_base() {
    let mut outcome = PhysicalOutcome {
        parent_backup_id: None,
        manifest: "abc".to_string(),
        log_base: Some(LogBase {
            lineage: "1:1".to_string(),
            start_position: "33554472".to_string(),
            end_position: "33554688".to_string(),
            consistent_at: chrono::Utc::now(),
        }),
    };
    let body = update_request(Some(&outcome));
    assert_eq!(body["logBase"]["startPosition"], "33554472");
    assert_eq!(body["logBase"]["endPosition"], "33554688");
    assert_eq!(body["logBase"]["lineage"], "1:1");
    assert!(body["logBase"]["consistentAt"].is_string());

    outcome.log_base = None;
    assert!(update_request(Some(&outcome)).get("logBase").is_none());
}

#[test]
fn restore_info_parses_physical_files() {
    let info: RestoreInfo = serde_json::from_value(json!({
        "action": true,
        "engine": "physical",
        "files": [{ "url": "https://x/1", "size": 123 }, { "url": "https://x/2", "size": "456" }]
    }))
    .unwrap();

    assert_eq!(info.files.len(), 2);
    assert_eq!(info.files[0].size.as_deref(), Some("123"));
    assert_eq!(info.files[1].size.as_deref(), Some("456"));
}

#[test]
fn resolve_backup_keys_decrypts_the_keys_envelope() {
    use crate::services::status::resolve_backup_keys;
    use base64::{engine::general_purpose, Engine};

    let edge_key_b64 = general_purpose::STANDARD.encode([7u8; 32]);
    let keys = r#"{"backupKey":"ZGI=","resticFallback":["aa","bb"]}"#;
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgresql",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": true,
        "keys_ciphertext": encrypt_json_gcm(keys.as_bytes(), &edge_key_b64),
        "data": { "backup": { "action": false, "cron": null }, "restore": { "action": false } }
    }))
    .unwrap();

    let resolved = resolve_backup_keys(&status, &edge_key_b64).unwrap().expect("keys");
    assert_eq!(resolved.backup_key_b64, "ZGI=");
    assert_eq!(resolved.restic_fallback, vec!["aa".to_string(), "bb".to_string()]);
}

#[test]
fn resolve_backup_keys_is_none_without_the_envelope() {
    use crate::services::status::resolve_backup_keys;
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgresql",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": true,
        "data": { "backup": { "action": false, "cron": null }, "restore": { "action": false } }
    }))
    .unwrap();
    assert!(resolve_backup_keys(&status, "ZWRnZQ==").unwrap().is_none());
}

#[test]
fn resolve_restore_keys_decrypts_archive_and_chain_keys() {
    use crate::services::status::resolve_restore_keys;
    use base64::{engine::general_purpose, Engine};

    let edge_key_b64 = general_purpose::STANDARD.encode([7u8; 32]);
    let wrapped = |key: &str| encrypt_json_gcm(format!("\"{key}\"").as_bytes(), &edge_key_b64);
    let mut status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgresql",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": true,
        "data": {
            "backup": { "action": false, "cron": null },
            "restore": { "action": true, "file": "https://x/a.tar.gz.enc", "keyCiphertext": wrapped("QQ=="),
                         "files": [ { "url": "https://x/1.enc", "size": 1, "keyCiphertext": wrapped("Qg==") },
                                    { "url": "https://x/2.enc", "size": 2 } ] }
        }
    }))
    .unwrap();

    resolve_restore_keys(&mut status, &edge_key_b64).unwrap();
    assert_eq!(status.data.restore.key_b64.as_deref(), Some("QQ=="));
    assert_eq!(status.data.restore.files[0].key_b64.as_deref(), Some("Qg=="));
    assert_eq!(status.data.restore.files[1].key_b64, None);
}

#[test]
fn log_stream_info_deserializes() {
    use crate::services::api::models::agent::log_stream::LogStreamAction;
    let status: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "postgresql-cluster",
        "generatedId": "16678159-ff7e-4c97-8c83-0adeff214681",
        "encrypt": false,
        "data": {
            "backup": { "action": false, "cron": null },
            "restore": { "action": false, "logs": { "restorationId": "r1", "count": 3, "targetAt": "2026-12-11T10:00:00Z" } },
            "logStream": { "action": "stream", "cursor": { "position": "18446744073709551615", "lineage": "7301:1" } }
        }
    }))
    .unwrap();
    let info = status.data.log_stream.unwrap();
    assert_eq!(info.action, LogStreamAction::Stream);
    let cursor = info.cursor.unwrap();
    assert_eq!(cursor.position, "18446744073709551615");
    assert!(cursor.covered_until.is_none());
    assert!(cursor.tail_hash.is_none());

    let covered: crate::services::api::models::agent::log_stream::LogCursor = serde_json::from_value(json!({
        "position": "100", "lineage": "7301:1", "coveredUntil": "2026-12-11T10:00:00.123456Z", "tailHash": "ab".repeat(32)
    }))
    .unwrap();
    assert_eq!(covered.covered_until.unwrap().to_rfc3339(), "2026-12-11T10:00:00.123456+00:00");
    assert_eq!(covered.tail_hash, Some("ab".repeat(32)));
    let logs = status.data.restore.logs.unwrap();
    assert_eq!((logs.count, logs.encryption_required), (3, false));
    assert!(logs.target_at.is_some());

    let without: DatabaseStatus = serde_json::from_value(json!({
        "dbms": "files",
        "generatedId": "g",
        "encrypt": false,
        "data": { "backup": { "action": false, "cron": null }, "restore": { "action": false } }
    }))
    .unwrap();
    assert!(without.data.log_stream.is_none());
    assert!(without.data.restore.logs.is_none());
}

#[test]
fn log_stream_report_serializes() {
    use crate::services::api::models::agent::log_stream::{LogStreamReport, LogStreamState};
    let report = LogStreamReport {
        state: LogStreamState::Streaming,
        position: Some("100".into()),
        lineage: Some("7301:1".into()),
        error: None,
        gap: None,
        health: None,
    };
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        json!({"state": "streaming", "position": "100", "lineage": "7301:1"})
    );
}

#[test]
fn report_without_health_omits_it() {
    use crate::services::api::models::agent::log_stream::{LogStreamReport, LogStreamState};
    let report = LogStreamReport {
        state: LogStreamState::Streaming,
        position: None,
        lineage: None,
        error: None,
        gap: None,
        health: None,
    };
    let value = serde_json::to_value(report).unwrap();
    assert!(value.get("health").is_none(), "{value}");
}

#[test]
fn report_health_serialises_camel_case() {
    use crate::services::api::models::agent::log_stream::{
        LogStreamReport, LogStreamState, SlotHealth, SourceHealth,
    };
    let checked_at = chrono::DateTime::parse_from_rfc3339("2026-12-14T17:31:23Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let report = LogStreamReport {
        state: LogStreamState::Streaming,
        position: None,
        lineage: None,
        error: None,
        gap: None,
        health: Some(SourceHealth {
            checked_at,
            pending_commits: false,
            slot: Some(SlotHealth {
                wal_status: Some("reserved".into()),
                safe_wal_size: Some(2_147_483_648),
                keep_limit: Some(2_147_483_648),
            }),
        }),
    };
    assert_eq!(
        serde_json::to_value(report).unwrap()["health"],
        json!({"checkedAt": "2026-12-14T17:31:23Z", "pendingCommits": false, "slot": {"walStatus": "reserved", "safeWalSize": 2147483648_i64, "keepLimit": 2147483648_i64}})
    );
    let without_slot = SourceHealth {
        checked_at,
        pending_commits: true,
        slot: None,
    };
    assert_eq!(
        serde_json::to_value(without_slot).unwrap(),
        json!({"checkedAt": "2026-12-14T17:31:23Z", "pendingCommits": true})
    );
}

#[test]
fn database_storage_reads_an_optional_path_prefix() {
    let with_prefix: DatabaseStorage = serde_json::from_value(json!({"id": "s", "provider": "s3", "folderName": "backups", "pathPrefix": "acme/orders-1a2b3c4d", "config": {}})).unwrap();
    assert_eq!(with_prefix.path_prefix.as_deref(), Some("acme/orders-1a2b3c4d"));
    let without_prefix: DatabaseStorage = serde_json::from_value(json!({"id": "s", "provider": "s3", "config": {}})).unwrap();
    assert_eq!(without_prefix.path_prefix, None);
    assert!(!serde_json::to_string(&without_prefix).unwrap().contains("pathPrefix"));
}

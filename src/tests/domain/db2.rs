use crate::domain::db2::chain::{
    self, ChainFacts, ChainManifest, Decision, decide, history_timestamps, trackmod_enabled,
};
use crate::domain::db2::instance::{
    Db2Instance, catalog_name, database_not_found, identifier, image_includes_logs,
    image_timestamp, logs_missing, rollforward_pending,
};
use crate::domain::db2::restore::{restore_order, run_chain};
use crate::domain::factory::DatabaseFactory;
use crate::domain::postgres::cluster::physical::manifest;
use crate::services::api::models::agent::backup::ParentOffer;
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
use chrono::{Duration, Utc};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[test]
fn identifiers_reject_shell_characters() {
    assert_eq!(identifier("TESTDB", "database", "db").unwrap(), "TESTDB");
    assert_eq!(
        identifier("db2inst1", "instance", "db").unwrap(),
        "db2inst1"
    );
    for value in ["", "TEST DB", "x;rm -rf /", "a'b", "$(id)", "db-2"] {
        assert!(identifier(value, "database", "db").is_err(), "{value}");
    }
}

#[test]
fn image_timestamp_comes_from_the_backup_file_name() {
    assert_eq!(
        image_timestamp("TESTDB.0.db2inst1.DBPART000.20261202183000.001").unwrap(),
        "20261202183000"
    );
    assert!(image_timestamp("backup.tar").is_err());
    assert!(image_timestamp("TESTDB.0.db2inst1.DBPART000.2026.001").is_err());
}

#[test]
fn image_timestamp_reads_packed_remote_images() {
    assert_eq!(
        image_timestamp("PB1A2B3C.0.db2inst1.DBPART000.20261213105550.001.tar.gz").unwrap(),
        "20261213105550"
    );
}

#[test]
fn image_header_tells_whether_logs_are_included() {
    assert!(image_includes_logs(
        "\tBackup Mode -- 1 (Online)\n\tIncludes Logs                  -- 1 (Yes)\n"
    ));
    assert!(!image_includes_logs(
        "\tBackup Mode -- 0 (Offline)\n\tIncludes Logs                  -- 0 (No)\n"
    ));
}

#[test]
fn logs_missing_reads_sql2581n() {
    assert!(logs_missing("SQL2581N  Restore is unable to extract log files or restore a log directory from the backup image to the specified path. Reason code \"1\"."));
    assert!(!logs_missing("DB20000I  The RESTORE DATABASE command completed successfully."));
    assert!(!logs_missing("SQL2581N  Restore is unable to extract log files or restore a log directory from the backup image to the specified path. Reason code \"2\"."));
}

#[test]
fn database_not_found_reads_remote_and_local_codes() {
    assert!(database_not_found("SQL30061N  The database alias or database name \"PBCOPY  \" was not found at the remote node."));
    assert!(database_not_found("SQL1013N  The database alias name or database name \"NOSUCH\" could not be found."));
    assert!(!database_not_found("SQL1117N  A connection to or activation of database \"TESTDB\" cannot be made because of ROLL-FORWARD PENDING."));
}

#[test]
fn rollforward_pending_reads_the_db_cfg_line() {
    assert!(rollforward_pending(
        " Rollforward pending                                     = DATABASE\n"
    ));
    assert!(!rollforward_pending(
        " Rollforward pending                                     = NO\n"
    ));
    assert!(!rollforward_pending("no such line"));
}

fn base_config(database: &str) -> DatabaseConfig {
    DatabaseConfig {
        name: format!("Db2 {database}"),
        database: database.to_string(),
        db_type: DbType::Db2,
        username: "".to_string(),
        password: "".to_string(),
        port: 0,
        host: "".to_string(),
        generated_id: "5f0c2a64-3b1e-4a8e-9d0f-2f6f1f4b8c21".to_string(),
        path: "".to_string(),
        max_packet_size: "".to_string(),
        volume_name: "".to_string(),
        container_name: None,
        options: std::collections::HashMap::new(),
    }
}

fn db2_config(database: &str) -> DatabaseConfig {
    let password = std::env::var("DB2_TEST_PASSWORD").unwrap_or_default();
    let mut config = base_config(database);
    if !password.is_empty() {
        config.username = "db2inst1".to_string();
        config.password = password;
    }
    if let Ok(host) = std::env::var("DB2_TEST_HOST") {
        config.host = host;
        for (option, variable) in [
            ("bak_server_path", "DB2_TEST_SERVER_PATH"),
            ("bak_agent_path", "DB2_TEST_AGENT_PATH"),
        ] {
            config.options.insert(
                option.into(),
                serde_json::json!(std::env::var(variable).unwrap_or_default()),
            );
        }
    }
    config
}

fn run_db2(database: &str, script: impl Fn(&Db2Instance) -> String) -> String {
    let instance = Db2Instance::new(&db2_config(database)).unwrap();
    instance.run_shell(&script(&instance)).unwrap().1
}

async fn raw_image(image: PathBuf) -> PathBuf {
    if !image.to_string_lossy().ends_with(".tar.gz") {
        return image;
    }
    let unpacked = image.with_extension("unpacked");
    std::fs::create_dir_all(&unpacked).unwrap();
    crate::utils::compress::decompress_large_tar_gz(&image, &unpacked)
        .await
        .unwrap()
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with(".001"))
        .unwrap()
}

fn remote_config(host: &str) -> DatabaseConfig {
    let mut config = base_config("TESTDB");
    config.host = host.to_string();
    config.username = "db2inst1".to_string();
    config.password = "secret".to_string();
    config
        .options
        .insert("bak_server_path".into(), serde_json::json!("/shared"));
    config
        .options
        .insert("bak_agent_path".into(), serde_json::json!("/agent-shared"));
    config
}

#[test]
fn catalog_name_is_short_stable_and_follows_the_server() {
    let name = catalog_name("5f0c2a64", "db-db2", 50000, "TESTDB");
    assert_eq!(name.len(), 8);
    assert!(name.starts_with("PB"));
    assert!(name[2..]
        .chars()
        .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_lowercase()));
    assert_eq!(name, catalog_name("5f0c2a64", "db-db2", 50000, "TESTDB"));
    assert_ne!(name, catalog_name("5f0c2a64", "other-host", 50000, "TESTDB"));
}

#[test]
fn local_instance_keeps_todays_commands() {
    let instance = Db2Instance::new(&base_config("TESTDB")).unwrap();
    assert!(instance.remote.is_none());
    assert_eq!(instance.alias(), "TESTDB");
    assert_eq!(instance.catalog_script(), "");
    assert_eq!(instance.attach_clause(), "");
    assert_eq!(
        instance.path_arg(Path::new("/tmp/x/5f0c_db2")).unwrap(),
        "'/tmp/x/5f0c_db2'"
    );
}

#[test]
fn remote_instance_catalogs_the_server_and_maps_paths() {
    let instance = Db2Instance::new(&remote_config("db-db2")).unwrap();
    let remote = instance.remote.as_ref().unwrap();
    assert_eq!(remote.port, 50000);
    assert_eq!(instance.alias(), remote.name);
    let script = instance.catalog_script();
    assert!(script.contains("export DB2TCP_CLIENT_CONTIMEOUT=15"));
    assert!(script.contains(&format!(
        "db2 catalog tcpip node {} remote db-db2 server 50000",
        remote.name
    )));
    assert!(script.contains(&format!(
        "db2 catalog db TESTDB as {} at node {}",
        remote.name, remote.name
    )));
    assert!(instance.attach_clause().contains(&format!(
        "db2 attach to {} user db2inst1 using \"$DB2_PASSWORD\"",
        remote.name
    )));
    let work_dir = instance.work_dir(Path::new("/tmp/ignored"));
    assert_eq!(work_dir, Path::new("/agent-shared").join(&instance.work_name));
    assert_eq!(
        instance.path_arg(&work_dir.join("logs")).unwrap(),
        format!("'/shared/{}/logs'", instance.work_name)
    );
    assert!(instance.path_arg(Path::new("/elsewhere")).is_err());
}

#[test]
fn remote_paths_keep_windows_separators() {
    let mut config = remote_config("db-db2");
    config.options.insert(
        "bak_server_path".into(),
        serde_json::json!(r"D:\PortabaseBackups"),
    );
    let instance = Db2Instance::new(&config).unwrap();
    let work_dir = instance.work_dir(Path::new("/tmp"));
    assert_eq!(
        instance.path_arg(&work_dir.join("logs")).unwrap(),
        format!(r"'D:\PortabaseBackups\{}\logs'", instance.work_name)
    );
}

#[test]
fn remote_settings_are_checked() {
    let mut without_username = remote_config("db-db2");
    without_username.username = "".into();
    assert!(Db2Instance::new(&without_username)
        .err()
        .unwrap()
        .to_string()
        .contains("username"));
    let mut without_password = remote_config("db-db2");
    without_password.password = "".into();
    assert!(Db2Instance::new(&without_password)
        .err()
        .unwrap()
        .to_string()
        .contains("password"));
    assert!(Db2Instance::new(&remote_config("db2;reboot")).is_err());
    assert!(Db2Instance::new(&remote_config("db2_server")).is_ok());
    let mut spaced = remote_config("db-db2");
    spaced
        .options
        .insert("bak_agent_path".into(), serde_json::json!("/mnt/my share"));
    assert!(Db2Instance::new(&spaced).is_err());
    let mut missing = remote_config("db-db2");
    missing.options.remove("bak_server_path");
    assert!(Db2Instance::new(&missing)
        .err()
        .unwrap()
        .to_string()
        .contains("bak_server_path"));
}

fn run_sql(database: &str, statement: &str) -> String {
    run_db2(database, |instance| {
        format!(
            "db2 connect to {}{} > /dev/null && db2 -x \"{statement}\"",
            instance.alias(),
            instance.credentials_clause()
        )
    })
}

#[tokio::test]
async fn db2_ping_fails_for_an_unknown_database() {
    if std::env::var("DB2_TEST_DATABASE").is_err() {
        return;
    }
    let database = DatabaseFactory::create_for_backup(db2_config("NOSUCHDB")).await;
    assert!(!database.ping().await.unwrap());
}

#[tokio::test]
async fn db2_ping_fails_with_a_wrong_password() {
    let Ok(database) = std::env::var("DB2_TEST_DATABASE") else {
        return;
    };
    let mut config = db2_config(&database);
    config.username = "db2inst1".to_string();
    config.password = "not-the-password".to_string();
    let database = DatabaseFactory::create_for_backup(config).await;
    assert!(!database.ping().await.unwrap());
}

#[tokio::test]
async fn db2_backup_restores_into_the_same_and_another_database() {
    let Ok(database) = std::env::var("DB2_TEST_DATABASE") else {
        return;
    };
    run_sql(&database, "drop table portabase_probe");
    run_sql(&database, "create table portabase_probe (id int)");
    run_sql(
        &database,
        "insert into portabase_probe values (1), (2), (3)",
    );
    let seeded_customers = run_sql(&database, "select count(*) from customers");

    let source_database = DatabaseFactory::create_for_backup(db2_config(&database)).await;
    assert!(source_database.ping().await.unwrap());
    let backup_directory = tempfile::TempDir::new().unwrap();
    let image = raw_image(
        source_database
            .backup(backup_directory.path(), Arc::new(JobLogger::new()))
            .await
            .unwrap(),
    )
    .await;
    assert!(image.to_string_lossy().ends_with(".001"));

    run_sql(&database, "delete from portabase_probe where id > 1");
    source_database
        .restore(&image, Arc::new(JobLogger::new()))
        .await
        .unwrap();
    assert_eq!(
        run_sql(&database, "select count(*) from portabase_probe"),
        "3"
    );
    assert_eq!(
        run_sql(&database, "select count(*) from customers"),
        seeded_customers
    );

    let copied_database = DatabaseFactory::create_for_restore(db2_config("PBCOPY"), &image).await;
    copied_database
        .restore(&image, Arc::new(JobLogger::new()))
        .await
        .unwrap();
    assert_eq!(
        run_sql("PBCOPY", "select count(*) from portabase_probe"),
        "3"
    );
    assert_eq!(
        run_sql("PBCOPY", "select count(*) from customers"),
        seeded_customers
    );
}

fn chain_manifest(timestamp: &str, kind: &str) -> String {
    let raw = serde_json::to_vec(&ChainManifest {
        timestamp: timestamp.to_string(),
        database: "TESTDB".to_string(),
        kind: kind.to_string(),
    })
    .unwrap();
    manifest::encode(&raw).unwrap()
}

fn offer(
    backup_id: &str,
    encoded_manifest: String,
    age_days: i64,
    scheduled_fulls: bool,
) -> ParentOffer {
    ParentOffer {
        backup_id: backup_id.to_string(),
        chain_started_at: Utc::now() - Duration::days(age_days),
        manifest: encoded_manifest,
        scheduled_fulls,
    }
}

fn facts(trackmod_enabled: bool, latest: Option<&str>) -> ChainFacts {
    ChainFacts {
        trackmod_enabled,
        latest_backup_timestamp: latest.map(str::to_string),
        latest_restore_timestamp: None,
        database: "TESTDB".to_string(),
    }
}

#[test]
fn chain_restarts_when_the_image_name_changes() {
    let mut current = facts(true, Some("20261202183000"));
    current.database = "PB1A2B3C".into();
    let decision = decide(
        Some(&offer(
            "parent-id",
            chain_manifest("20261202183000", "full"),
            0,
            false,
        )),
        Utc::now(),
        7,
        &current,
    );
    assert!(matches!(decision, Decision::Full { ref reason } if reason.contains("PB1A2B3C")));
}

#[test]
fn chain_decision_takes_a_delta_only_on_an_intact_chain() {
    let now = Utc::now();
    let parent = offer(
        "parent-id",
        chain_manifest("20261204120000", "full"),
        1,
        false,
    );
    let intact = facts(true, Some("20261204120000"));
    assert_eq!(
        decide(Some(&parent), now, 7, &intact),
        Decision::Delta {
            parent_backup_id: "parent-id".to_string()
        }
    );
    let is_full = |decision: Decision| matches!(decision, Decision::Full { .. });
    assert!(is_full(decide(None, now, 7, &intact)));
    assert!(is_full(decide(
        Some(&parent),
        now,
        7,
        &facts(false, Some("20261204120000"))
    )));
    assert!(is_full(decide(
        Some(&parent),
        now,
        7,
        &facts(true, Some("20261204130000"))
    )));
    assert!(is_full(decide(Some(&parent), now, 7, &facts(true, None))));
    let mut restored_after_parent = facts(true, Some("20261204120000"));
    restored_after_parent.latest_restore_timestamp = Some("20261204123000".to_string());
    assert!(is_full(decide(
        Some(&parent),
        now,
        7,
        &restored_after_parent
    )));
    let mut restored_before_parent = facts(true, Some("20261204120000"));
    restored_before_parent.latest_restore_timestamp = Some("20261204110000".to_string());
    assert!(!is_full(decide(
        Some(&parent),
        now,
        7,
        &restored_before_parent
    )));
    assert!(is_full(decide(
        Some(&offer("parent-id", "not a manifest".to_string(), 1, false)),
        now,
        7,
        &intact
    )));
    assert!(is_full(decide(
        Some(&offer(
            "parent-id",
            chain_manifest("20261204120000", "full"),
            8,
            false
        )),
        now,
        7,
        &intact
    )));
    assert!(!is_full(decide(
        Some(&offer(
            "parent-id",
            chain_manifest("20261204120000", "full"),
            8,
            true
        )),
        now,
        7,
        &intact
    )));
}

#[test]
fn trackmod_and_history_are_read_from_db2_output() {
    assert!(trackmod_enabled(
        " Track modified pages                    (TRACKMOD) = YES\n"
    ));
    assert!(!trackmod_enabled(
        " Track modified pages                    (TRACKMOD) = NO\n"
    ));
    assert!(!trackmod_enabled("no such line"));
    assert_eq!(
        history_timestamps("  20261204120000  20261204130000 \n"),
        (
            Some("20261204120000".to_string()),
            Some("20261204130000".to_string())
        )
    );
    assert_eq!(
        history_timestamps("20261204120000 -"),
        (Some("20261204120000".to_string()), None)
    );
    assert_eq!(history_timestamps("- -"), (None, None));
}

#[test]
fn chain_restore_starts_and_ends_with_the_target_image() {
    assert_eq!(restore_order(1), vec![0]);
    assert_eq!(restore_order(2), vec![1, 0, 1]);
    assert_eq!(restore_order(4), vec![3, 0, 1, 2, 3]);
}

async fn take_chain_backup(
    database: &str,
    parent: Option<(&str, &chain::ChainBackup)>,
) -> (tempfile::TempDir, chain::ChainBackup) {
    let directory = tempfile::TempDir::new().unwrap();
    let offer = parent.map(|(backup_id, parent)| {
        offer(
            backup_id,
            manifest::encode(&parent.manifest).unwrap(),
            0,
            false,
        )
    });
    let mut backup = chain::take(
        db2_config(database),
        offer,
        7,
        directory.path().to_path_buf(),
        Arc::new(JobLogger::new()),
    )
    .await
    .unwrap();
    backup.image = raw_image(backup.image).await;
    (directory, backup)
}

fn manifest_kind(backup: &chain::ChainBackup) -> String {
    serde_json::from_slice::<ChainManifest>(&backup.manifest)
        .unwrap()
        .kind
}

#[tokio::test]
async fn db2_incremental_chain_restores_any_backup_of_the_chain() {
    let Ok(database) = std::env::var("DB2_TEST_DATABASE") else {
        return;
    };
    run_db2(&database, |instance| {
        format!(
            "{}db2 update db cfg for {} using TRACKMOD YES",
            instance.attach_clause(),
            instance.alias()
        )
    });
    run_sql(&database, "drop table portabase_chain");
    run_sql(&database, "create table portabase_chain (id int)");
    run_sql(&database, "insert into portabase_chain values (1)");
    let (_full_directory, full) = take_chain_backup(&database, None).await;
    assert_eq!(manifest_kind(&full), "full");

    run_sql(&database, "insert into portabase_chain values (2)");
    let (_first_directory, first_delta) =
        take_chain_backup(&database, Some(("full-id", &full))).await;
    assert_eq!(
        (
            manifest_kind(&first_delta),
            first_delta.parent_backup_id.as_deref()
        ),
        ("delta".to_string(), Some("full-id"))
    );

    run_sql(&database, "insert into portabase_chain values (3)");
    let (_second_directory, second_delta) =
        take_chain_backup(&database, Some(("first-delta-id", &first_delta))).await;
    assert_eq!(manifest_kind(&second_delta), "delta");

    run_chain(
        db2_config(&database),
        vec![full.image.clone(), first_delta.image.clone()],
        Arc::new(JobLogger::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        run_sql(&database, "select count(*) from portabase_chain"),
        "2"
    );

    let whole_chain = vec![
        full.image.clone(),
        first_delta.image.clone(),
        second_delta.image.clone(),
    ];
    run_chain(
        db2_config(&database),
        whole_chain.clone(),
        Arc::new(JobLogger::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        run_sql(&database, "select count(*) from portabase_chain"),
        "3"
    );
    run_chain(
        db2_config("PBCOPY"),
        whole_chain,
        Arc::new(JobLogger::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        run_sql("PBCOPY", "select count(*) from portabase_chain"),
        "3"
    );

    let (_restart_directory, after_restore) =
        take_chain_backup(&database, Some(("second-delta-id", &second_delta))).await;
    assert_eq!(
        manifest_kind(&after_restore),
        "full",
        "a restore moves the incremental base, so the chain restarts"
    );

    let (_next_directory, next_delta) =
        take_chain_backup(&database, Some(("restart-id", &after_restore))).await;
    assert_eq!(manifest_kind(&next_delta), "delta");
    run_db2(&database, |instance| {
        let outside = instance.work_dir(Path::new("/tmp")).with_file_name("outside");
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        let (alias, credentials, attach) = (
            instance.alias(),
            instance.credentials_clause(),
            instance.attach_clause(),
        );
        let target = instance.path_arg(&outside).unwrap();
        format!("db2 backup db {alias}{credentials} online to {target} compress include logs without prompting || ({attach}db2 force application all; db2 deactivate db {alias}{credentials}; db2 backup db {alias}{credentials} to {target} compress without prompting)")
    });
    let (_outside_directory, after_outside_backup) =
        take_chain_backup(&database, Some(("next-delta-id", &next_delta))).await;
    assert_eq!(
        manifest_kind(&after_outside_backup),
        "full",
        "a backup taken outside Portabase breaks the chain"
    );
}

#[tokio::test]
async fn a_db2_source_with_bad_settings_is_unreachable_without_failing_the_status_cycle() {
    let mut config = remote_config("db-db2");
    config
        .options
        .insert("bak_agent_path".into(), serde_json::json!("/mnt/my share"));
    assert!(!crate::services::status::reachable(&config).await);
}

#[tokio::test]
async fn restore_refuses_image_names_with_shell_characters() {
    let directory = tempfile::TempDir::new().unwrap();
    let image = directory
        .path()
        .join("TESTDB.0.db2$(true)inst.DBPART000.20261213105550.001");
    let error = crate::domain::db2::restore::run(
        base_config("TESTDB"),
        image,
        Arc::new(JobLogger::new()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("backup image"), "{error:#}");
}

#[test]
fn quoted_paths_refuse_single_quotes() {
    let instance = Db2Instance::new(&base_config("TESTDB")).unwrap();
    assert!(instance.path_arg(Path::new("/tmp/x'$(id)'y")).is_err());
}

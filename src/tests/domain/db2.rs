use crate::domain::db2::command_line::{
    identifier, image_includes_logs, image_timestamp, rollforward_pending,
};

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
fn image_header_tells_whether_logs_are_included() {
    assert!(image_includes_logs(
        "\tBackup Mode -- 1 (Online)\n\tIncludes Logs                  -- 1 (Yes)\n"
    ));
    assert!(!image_includes_logs(
        "\tBackup Mode -- 0 (Offline)\n\tIncludes Logs                  -- 0 (No)\n"
    ));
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

#[tokio::test]
async fn db2_backup_restores_into_the_same_and_another_database() {
    let Ok(database) = std::env::var("DB2_TEST_DATABASE") else {
        return;
    };
    use crate::domain::factory::DatabaseFactory;
    use crate::services::backup::logger::JobLogger;
    use crate::services::config::{DatabaseConfig, DbType};
    use std::sync::Arc;

    let config = |name: &str| DatabaseConfig {
        name: format!("Db2 {name}"),
        database: name.to_string(),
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
    };
    let run_sql = |statement: String| {
        let output = std::process::Command::new("su")
            .args([
                "-",
                "db2inst1",
                "-c",
                &format!("db2 connect to {database} > /dev/null && db2 -x \"{statement}\""),
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run_sql("drop table portabase_probe".into());
    run_sql("create table portabase_probe (id int)".into());
    run_sql("insert into portabase_probe values (1), (2), (3)".into());

    let source_database = DatabaseFactory::create_for_backup(config(&database)).await;
    assert!(source_database.ping().await.unwrap());
    let backup_dir = tempfile::TempDir::new().unwrap();
    let image = source_database
        .backup(backup_dir.path(), Arc::new(JobLogger::new()))
        .await
        .unwrap();
    assert!(image.is_file());

    run_sql("delete from portabase_probe where id > 1".into());
    source_database
        .restore(&image, Arc::new(JobLogger::new()))
        .await
        .unwrap();
    assert_eq!(run_sql("select count(*) from portabase_probe".into()), "3");

    let copied_database = DatabaseFactory::create_for_restore(config("PBCOPY"), &image).await;
    copied_database
        .restore(&image, Arc::new(JobLogger::new()))
        .await
        .unwrap();
    let output = std::process::Command::new("su")
        .args([
            "-",
            "db2inst1",
            "-c",
            "db2 connect to PBCOPY > /dev/null && db2 -x \"select count(*) from portabase_probe\"",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "3");
}

use crate::domain::db2::instance::{
    identifier, image_includes_logs, image_timestamp, rollforward_pending,
};
use crate::domain::factory::DatabaseFactory;
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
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

fn db2_config(database: &str) -> DatabaseConfig {
    let password = std::env::var("DB2_TEST_PASSWORD").unwrap_or_default();
    DatabaseConfig {
        name: format!("Db2 {database}"),
        database: database.to_string(),
        db_type: DbType::Db2,
        username: if password.is_empty() {
            "".to_string()
        } else {
            "db2inst1".to_string()
        },
        password,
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

fn run_sql(database: &str, statement: &str) -> String {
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
    let image = source_database
        .backup(backup_directory.path(), Arc::new(JobLogger::new()))
        .await
        .unwrap();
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

use crate::core::context::Context;
use crate::services::api::ApiClient;
use crate::services::config::ConfigService;
use crate::services::config::{DatabasesConfig, InputDatabaseConfig, build_config, files_method};
use crate::services::config::{cluster_method, full_every_days, log_ship_seconds, pitr_enabled, validate_cluster_options};
use crate::utils::edge_key::EdgeKey;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use tempfile::NamedTempFile;

fn test_context() -> Arc<Context> {
    Arc::new(Context {
        edge_key: EdgeKey {
            server_url: String::new(),
            agent_id: "agent-1".to_string(),
            master_key_b64: String::new(),
        },
        api: ApiClient::new(String::new()),
        backup_keys: Default::default(),
    })
}

fn write_json(contents: &str) -> NamedTempFile {
    let mut file = NamedTempFile::with_suffix(".json").unwrap();
    file.write_all(contents.as_bytes()).unwrap();
    file
}

#[test]
fn parses_postgresql_cluster_type() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "cluster1",
                    "type": "postgresql-cluster",
                    "username": "postgres",
                    "password": "p",
                    "port": 5432,
                    "host": "localhost",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    assert_eq!(cfg.databases[0].db_type.as_str(), "postgresql-cluster");
    // `database` is optional for cluster entries and defaults to "postgres".
    assert_eq!(cfg.databases[0].database, "postgres");
}

#[test]
fn postgresql_cluster_respects_explicit_database() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "cluster1",
                    "type": "postgresql-cluster",
                    "database": "maintenance",
                    "username": "postgres",
                    "password": "p",
                    "port": 5432,
                    "host": "localhost",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    assert_eq!(cfg.databases[0].database, "maintenance");
}

#[test]
fn postgresql_options_keep_ownership_parses() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "db1",
                    "type": "postgresql",
                    "username": "u",
                    "password": "p",
                    "port": 5432,
                    "host": "localhost",
                    "database": "mydb",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
                    "options": {
                        "keep_ownership": true
                    }
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    let keep = cfg.databases[0]
        .options
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    assert!(keep);
}

#[test]
fn postgresql_options_absent_defaults_to_empty() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "db1",
                    "type": "postgresql",
                    "username": "u",
                    "password": "p",
                    "port": 5432,
                    "host": "localhost",
                    "database": "mydb",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    assert!(cfg.databases[0].options.is_empty());
}

#[test]
fn postgresql_options_non_bool_keep_ownership_falls_back_to_false() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "db1",
                    "type": "postgresql",
                    "username": "u",
                    "password": "p",
                    "port": 5432,
                    "host": "localhost",
                    "database": "mydb",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
                    "options": {
                        "keep_ownership": "yes"
                    }
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    let keep = cfg.databases[0]
        .options
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    assert!(!keep);
}

#[test]
fn keep_ownership_extraction_logic() {
    use serde_json::Value;
    use std::collections::HashMap;

    // true → keep ownership
    let mut opts: HashMap<String, Value> = HashMap::new();
    opts.insert("keep_ownership".to_string(), Value::Bool(true));
    let keep = opts
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    assert!(keep, "should keep ownership when flag is true");

    // false → strip
    let mut opts2: HashMap<String, Value> = HashMap::new();
    opts2.insert("keep_ownership".to_string(), Value::Bool(false));
    let keep2 = opts2
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    assert!(!keep2, "should strip when flag is false");

    // missing → strip
    let opts3: HashMap<String, Value> = HashMap::new();
    let keep3 = opts3
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    assert!(!keep3, "should strip when key absent");

    // wrong type → strip
    let mut opts4: HashMap<String, Value> = HashMap::new();
    opts4.insert(
        "keep_ownership".to_string(),
        Value::String("yes".to_string()),
    );
    let keep4 = opts4
        .get("keep_ownership")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    assert!(!keep4, "should strip when value is not bool");
}

#[test]
fn parses_docker_volume_type() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "uploads",
                    "type": "docker-volume",
                    "volume_name": "myapp_uploads",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
                    "container_name": "myapp"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    assert_eq!(cfg.databases[0].db_type.as_str(), "docker-volume");
    assert_eq!(cfg.databases[0].volume_name, "myapp_uploads");
    assert_eq!(cfg.databases[0].container_name.as_deref(), Some("myapp"));
}

#[test]
fn docker_volume_container_name_optional() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "uploads",
                    "type": "docker-volume",
                    "volume_name": "myapp_uploads",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let cfg = service.load(Some(file.path().to_str().unwrap())).unwrap();

    assert_eq!(cfg.databases[0].volume_name, "myapp_uploads");
    assert!(cfg.databases[0].container_name.is_none());
}

#[test]
fn docker_volume_requires_volume_name() {
    let file = write_json(
        r#"{
            "databases": [
                {
                    "name": "uploads",
                    "type": "docker-volume",
                    "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
                }
            ]
        }"#,
    );

    let service = ConfigService::new(test_context());
    let err = service
        .load(Some(file.path().to_str().unwrap()))
        .unwrap_err();
    assert!(err.contains("volume_name"), "error was: {err}");
}

#[test]
fn build_config_applies_type_defaults() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "cluster1",
            "type": "postgresql-cluster",
            "username": "postgres",
            "password": "p",
            "port": 5432,
            "host": "localhost",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
        }"#,
    )
    .unwrap();

    let cfg = build_config(input).unwrap();
    assert_eq!(cfg.db_type.as_str(), "postgresql-cluster");
    assert_eq!(cfg.database, "postgres"); // cluster default
}

#[test]
fn build_config_rejects_missing_required_field() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "mysql",
            "type": "mysql",
            "username": "root",
            "port": 3306,
            "host": "localhost",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
        }"#,
    )
    .unwrap();

    let err = build_config(input).unwrap_err();
    assert!(err.contains("password"), "unexpected error: {err}");
}

#[test]
fn build_config_db2_needs_only_the_database() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "db2",
            "type": "db2",
            "database": "TESTDB",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
            "options": {"instance": "db2inst1"}
        }"#,
    )
    .unwrap();
    let cfg = build_config(input).unwrap();
    assert_eq!(cfg.db_type.as_str(), "db2");
    assert_eq!(cfg.database, "TESTDB");

    let missing_database: InputDatabaseConfig = serde_json::from_str(
        r#"{"name": "db2", "type": "db2", "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"}"#,
    )
    .unwrap();
    assert!(build_config(missing_database).unwrap_err().contains("database"));
}

#[test]
fn build_config_supabase_defaults_to_the_postgres_database_and_needs_a_password() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "supabase",
            "type": "supabase",
            "username": "postgres.abcdefghijklmnop",
            "password": "secret",
            "host": "aws-0-eu-west-3.pooler.supabase.com",
            "port": 5432,
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
        }"#,
    )
    .unwrap();
    let cfg = build_config(input).unwrap();
    assert_eq!(cfg.db_type.as_str(), "supabase");
    assert_eq!(cfg.database, "postgres");

    let without_password: InputDatabaseConfig = serde_json::from_str(
        r#"{"name": "supabase", "type": "supabase", "username": "postgres", "host": "db", "port": 5432, "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"}"#,
    )
    .unwrap();
    assert!(build_config(without_password).unwrap_err().contains("password"));
}

#[test]
fn build_config_allows_postgres_without_password() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "pg",
            "type": "postgresql",
            "username": "certuser",
            "database": "app",
            "port": 5432,
            "host": "localhost",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
            "options": {"ssl_mode": "verify-full", "ssl_root_cert": "/certs/ca.crt", "ssl_cert": "/certs/client.crt", "ssl_key": "/certs/client.key"}
        }"#,
    )
    .unwrap();

    let cfg = build_config(input).unwrap();
    assert_eq!(cfg.password, "");
    assert_eq!(cfg.options["ssl_mode"], "verify-full");
}

#[test]
fn load_optional_returns_empty_when_file_missing() {
    let service = ConfigService::new(test_context());
    let cfg = service.load_optional(Some("/nonexistent/path/does-not-exist.json"));
    assert!(cfg.databases.is_empty());
}

#[test]
fn databases_config_roundtrips_through_serde() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "pg",
            "type": "postgresql",
            "database": "app",
            "username": "postgres",
            "password": "secret",
            "port": 5432,
            "host": "localhost",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"
        }"#,
    )
    .unwrap();
    let cfg = build_config(input).unwrap();
    let wrapped = DatabasesConfig {
        databases: vec![cfg],
    };

    let json = serde_json::to_string(&wrapped).unwrap();
    let back: DatabasesConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(back.databases[0].name, "pg");
    assert_eq!(back.databases[0].db_type.as_str(), "postgresql");
    assert_eq!(back.databases[0].password, "secret");
}

#[test]
fn files_type_parses_with_options() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{
            "name": "shared",
            "type": "files",
            "path": "/data/files",
            "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681",
            "options": { "exclude": ["node_modules", "/cache"], "one_file_system": true }
        }"#,
    )
    .unwrap();

    let cfg = build_config(input).unwrap();
    assert_eq!(cfg.db_type.as_str(), "files");
    assert_eq!(cfg.path, "/data/files");
    assert_eq!(
        cfg.options["exclude"],
        serde_json::json!(["node_modules", "/cache"])
    );
    assert_eq!(cfg.options["one_file_system"], serde_json::json!(true));
}

#[test]
fn files_type_requires_path() {
    let input: InputDatabaseConfig = serde_json::from_str(
        r#"{ "name": "shared", "type": "files", "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681" }"#,
    )
    .unwrap();
    let err = build_config(input).unwrap_err();
    assert!(err.contains("path"), "unexpected error: {err}");
}

#[test]
fn files_type_rejects_relative_and_root_paths() {
    for bad in ["data/files", "/", "//"] {
        let json = format!(
            r#"{{ "name": "shared", "type": "files", "path": "{bad}", "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681" }}"#
        );
        let input: InputDatabaseConfig = serde_json::from_str(&json).unwrap();
        let err = build_config(input).unwrap_err();
        assert!(err.contains("absolute"), "path {bad:?} gave: {err}");
    }
}

fn files_input(options: &str) -> InputDatabaseConfig {
    serde_json::from_str(&format!(
        r#"{{ "name": "docs", "type": "files", "path": "/data/files",
               "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"{options} }}"#
    ))
    .unwrap()
}

#[test]
fn files_method_defaults_to_archive() {
    let cfg = build_config(files_input("")).unwrap();
    assert_eq!(files_method(&cfg), "archive");
}

#[test]
fn files_method_reads_snapshot_and_sync() {
    let snap = build_config(files_input(r#", "options": { "method": "snapshot" }"#)).unwrap();
    assert_eq!(files_method(&snap), "snapshot");
    let sync = build_config(files_input(r#", "options": { "method": "sync" }"#)).unwrap();
    assert_eq!(files_method(&sync), "sync");
}

#[test]
fn files_method_reads_copy() {
    let copy = build_config(files_input(r#", "options": { "method": "copy" }"#)).unwrap();
    assert_eq!(files_method(&copy), "copy");
}

#[test]
fn delete_limits_are_accepted() {
    for options in [r#"{ "max_delete": 0 }"#, r#"{ "max_delete": 100, "max_delete_size": "10G" }"#, r#"{ "max_delete_size": "1.5g" }"#, r#"{ "max_delete_size": "512" }"#] {
        assert!(build_config(files_input(&format!(r#", "options": {options}"#))).is_ok(), "{options}");
    }
}

#[test]
fn invalid_delete_limits_refuse_the_source() {
    for options in [r#"{ "max_delete": -1 }"#, r#"{ "max_delete": 1.5 }"#, r#"{ "max_delete": "100" }"#, r#"{ "max_delete_size": "10X" }"#, r#"{ "max_delete_size": "1." }"#, r#"{ "max_delete_size": 10 }"#] {
        let error = build_config(files_input(&format!(r#", "options": {options}"#))).unwrap_err();
        assert!(error.contains("Invalid max_delete") && error.contains("docs"), "{options}: {error}");
    }
}

#[test]
fn unknown_files_method_refuses_the_source() {
    let err = build_config(files_input(r#", "options": { "method": "mirror" }"#)).unwrap_err();
    assert!(err.contains("Unknown method"), "{err}");
    assert!(err.contains("docs"), "{err}");
}

fn cluster_input(options: &str) -> InputDatabaseConfig {
    serde_json::from_str(&format!(
        r#"{{ "name": "x", "type": "postgresql-cluster", "username": "postgres", "password": "p",
               "port": 5432, "host": "localhost",
               "generated_id": "16678159-ff7e-4c97-8c83-0adeff214681"{options} }}"#
    ))
    .unwrap()
}

fn options_map(json: &str) -> HashMap<String, serde_json::Value> {
    serde_json::from_str(json).unwrap()
}

#[test]
fn cluster_method_defaults_to_archive() {
    let default_cfg = build_config(cluster_input("")).unwrap();
    assert_eq!(cluster_method(&default_cfg), "archive");
    let physical_cfg = build_config(cluster_input(r#", "options": { "method": "physical" }"#)).unwrap();
    assert_eq!(cluster_method(&physical_cfg), "physical");
}

#[test]
fn full_every_days_defaults_to_seven() {
    let default_cfg = build_config(cluster_input("")).unwrap();
    assert_eq!(full_every_days(&default_cfg), 7);
    let custom_cfg = build_config(cluster_input(r#", "options": { "full_every_days": 3 }"#)).unwrap();
    assert_eq!(full_every_days(&custom_cfg), 3);
}

#[test]
fn validate_cluster_options_rejects_unknown_method() {
    let options = options_map(r#"{ "method": "incremental" }"#);
    let message = validate_cluster_options("postgresql-cluster", "x", Some(&options)).unwrap_err();
    assert!(
        message.contains(r#"Unknown method "incremental" for postgresql-cluster source 'x' (expected archive or physical)"#),
        "{message}"
    );
}

#[test]
fn validate_cluster_options_rejects_bad_full_every_days() {
    for value in ["0", "-1", r#""7""#] {
        let options = options_map(&format!(r#"{{ "full_every_days": {value} }}"#));
        let message = validate_cluster_options("postgresql-cluster", "x", Some(&options)).unwrap_err();
        assert!(message.contains("Invalid full_every_days"), "{value}: {message}");
    }
    assert!(validate_cluster_options("postgresql-cluster", "x", None).is_ok());
}

#[test]
fn cluster_source_with_bad_method_is_refused_by_build_config() {
    let message = build_config(cluster_input(r#", "options": { "method": "incremental" }"#)).unwrap_err();
    assert!(message.contains("Unknown method"), "{message}");
}

fn cluster_cfg(options: serde_json::Value) -> crate::services::config::DatabaseConfig {
    build_config(cluster_input(&format!(r#", "options": {options}"#))).unwrap()
}

#[test]
fn pitr_options_are_validated() {
    let opts = |value: serde_json::Value| value.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
    use serde_json::json;
    assert!(validate_cluster_options("postgresql-cluster", "db", Some(&opts(json!({"method": "physical", "pitr": true, "log_ship_seconds": 60})))).is_ok());
    assert_eq!(
        validate_cluster_options("postgresql-cluster", "db", Some(&opts(json!({"pitr": true})))).unwrap_err(),
        "pitr needs method physical for postgresql-cluster source 'db'"
    );
    assert_eq!(
        validate_cluster_options("db2", "db", Some(&opts(json!({"method": "physical", "pitr": true})))).unwrap_err(),
        "pitr is only available for postgresql-cluster sources ('db')"
    );
    assert!(validate_cluster_options("postgresql-cluster", "db", Some(&opts(json!({"method": "physical", "pitr": "yes"})))).is_err());
    for seconds in [9, 3601] {
        assert!(validate_cluster_options("postgresql-cluster", "db", Some(&opts(json!({"method": "physical", "log_ship_seconds": seconds})))).is_err());
    }
}

#[test]
fn pitr_defaults() {
    use serde_json::json;
    assert!(!pitr_enabled(&cluster_cfg(json!({"method": "physical"}))));
    assert!(pitr_enabled(&cluster_cfg(json!({"method": "physical", "pitr": true}))));
    assert_eq!(log_ship_seconds(&cluster_cfg(json!({"method": "physical"}))), 60);
    assert_eq!(log_ship_seconds(&cluster_cfg(json!({"method": "physical", "log_ship_seconds": 30}))), 30);
}

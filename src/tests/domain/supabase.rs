use crate::domain::factory::DatabaseFactory;
use crate::domain::postgres::connection::connect;
use crate::domain::supabase::connection::{remote_url_without_password, without_password_export};
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
use std::sync::Arc;
use std::time::Duration;
use testcontainers::core::IntoContainerPort;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

fn supabase_config(host: &str, port: u16, password: &str) -> DatabaseConfig {
    DatabaseConfig {
        name: "Supabase project".to_string(),
        database: "postgres".to_string(),
        db_type: DbType::Supabase,
        username: "postgres".to_string(),
        password: password.to_string(),
        port,
        host: host.to_string(),
        generated_id: "1d8f3f62-7c3e-4b8f-a0a5-0f9c51b8e7d2".to_string(),
        path: "".to_string(),
        max_packet_size: "".to_string(),
        volume_name: "".to_string(),
        container_name: None,
        options: std::collections::HashMap::new(),
    }
}

#[test]
fn remote_url_never_carries_the_password() {
    let config = supabase_config("aws-0-eu-west-3.pooler.supabase.com", 5432, "p@ss:word/");
    let mut pooler_config = config.clone();
    pooler_config.username = "postgres.abcdefghijklmnop".to_string();
    assert_eq!(
        remote_url_without_password(&pooler_config),
        "postgresql://postgres%2Eabcdefghijklmnop@aws-0-eu-west-3.pooler.supabase.com:5432/postgres"
    );
    assert!(!remote_url_without_password(&config).contains("p@ss"));
}

#[test]
fn dump_script_loses_its_password_export() {
    let script =
        "#!/usr/bin/env bash\nexport PGHOST=\"db\"\nexport PGPASSWORD=\"\"\npg_dump --schema-only";
    assert_eq!(
        without_password_export(script),
        "#!/usr/bin/env bash\nexport PGHOST=\"db\"\npg_dump --schema-only"
    );
}

async fn start_supabase_postgres(database: &str) -> (ContainerAsync<GenericImage>, DatabaseConfig) {
    let container = GenericImage::new("supabase/postgres", "17.6.1.054")
        .with_exposed_port(5432.tcp())
        .with_env_var("POSTGRES_PASSWORD", "supasecret")
        .with_env_var("POSTGRES_DB", database)
        .start()
        .await
        .unwrap();
    let host = container.get_host().await.unwrap().to_string();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let mut config = supabase_config(&host, port, "supasecret");
    config.database = database.to_string();
    for _ in 0..120 {
        if let Ok(client) = connect(&config).await {
            if client
                .query_one(
                    "select count(*) from pg_namespace where nspname = 'auth'",
                    &[],
                )
                .await
                .is_ok_and(|row| row.get::<_, i64>(0) == 1)
            {
                if database != "postgres" {
                    let mut administrator = config.clone();
                    administrator.username = "supabase_admin".to_string();
                    connect(&administrator)
                        .await
                        .unwrap()
                        .batch_execute(&format!("alter database {database} owner to postgres"))
                        .await
                        .unwrap();
                }
                return (container, config);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("supabase/postgres never became ready");
}

#[tokio::test]
async fn supabase_backup_restores_into_a_new_project() {
    let cli = std::env::var("SUPABASE_CLI").unwrap_or_else(|_| "supabase".to_string());
    if std::process::Command::new(&cli)
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let ((_source_container, source_config), (_target_container, target_config)) = tokio::join!(
        start_supabase_postgres("postgres"),
        start_supabase_postgres("postgres")
    );

    connect(&source_config)
        .await
        .unwrap()
        .batch_execute(
            "create table public.todos (id bigint generated always as identity primary key, title text not null, owner uuid references auth.users(id));
             insert into auth.users (instance_id, id, aud, role, email) values ('00000000-0000-0000-0000-000000000000', gen_random_uuid(), 'authenticated', 'authenticated', 'alice@example.com');
             insert into public.todos (title, owner) select title, (select id from auth.users limit 1) from unnest(array['one', 'two', 'three']) as title;
             create role app_reader login password 'readerpw';
             alter table public.todos enable row level security;
             create policy owner_reads on public.todos for select using (auth.uid() = owner);",
        )
        .await
        .unwrap();

    let backup_directory = tempfile::TempDir::new().unwrap();
    let source = DatabaseFactory::create_for_backup(source_config).await;
    assert!(source.ping().await.unwrap());
    let archive = source
        .backup(backup_directory.path(), Arc::new(JobLogger::new()))
        .await
        .unwrap();
    assert!(archive.to_string_lossy().ends_with(".tar.gz"));

    let target = DatabaseFactory::create_for_restore(target_config.clone(), &archive).await;
    target
        .restore(&archive, Arc::new(JobLogger::new()))
        .await
        .unwrap();

    let restore_again = target
        .restore(&archive, Arc::new(JobLogger::new()))
        .await
        .unwrap_err();
    assert!(format!("{restore_again:#}").contains("new, empty Supabase project"));

    let client = connect(&target_config).await.unwrap();
    let todos: i64 = client
        .query_one("select count(*) from public.todos", &[])
        .await
        .unwrap()
        .get(0);
    let email: String = client
        .query_one("select email from auth.users", &[])
        .await
        .unwrap()
        .get(0);
    let role: i64 = client
        .query_one(
            "select count(*) from pg_roles where rolname = 'app_reader'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let policy: i64 = client
        .query_one(
            "select count(*) from pg_policy where polname = 'owner_reads'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        (todos, email.as_str(), role, policy),
        (3, "alice@example.com", 1, 1)
    );
}

const SEED: &str = "create table public.todos (id bigint generated always as identity primary key, title text not null, owner uuid references auth.users(id));
     insert into auth.users (instance_id, id, aud, role, email) values ('00000000-0000-0000-0000-000000000000', gen_random_uuid(), 'authenticated', 'authenticated', 'alice@example.com');
     insert into public.todos (title, owner) select title, (select id from auth.users limit 1) from unnest(array['one', 'two', 'three']) as title;";

#[tokio::test]
async fn supabase_migrates_into_a_project_with_another_database_name() {
    let cli = std::env::var("SUPABASE_CLI").unwrap_or_else(|_| "supabase".to_string());
    if std::process::Command::new(&cli)
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let ((_source_container, source_config), (_target_container, target_config)) = tokio::join!(
        start_supabase_postgres("postgres"),
        start_supabase_postgres("appdb")
    );
    connect(&source_config)
        .await
        .unwrap()
        .batch_execute(SEED)
        .await
        .unwrap();

    let backup_directory = tempfile::TempDir::new().unwrap();
    let source = DatabaseFactory::create_for_backup(source_config).await;
    let archive = source
        .backup(backup_directory.path(), Arc::new(JobLogger::new()))
        .await
        .unwrap();

    let target = DatabaseFactory::create_for_restore(target_config.clone(), &archive).await;
    target
        .restore(&archive, Arc::new(JobLogger::new()))
        .await
        .unwrap();
    let client = connect(&target_config).await.unwrap();
    let todos: i64 = client
        .query_one("select count(*) from public.todos", &[])
        .await
        .unwrap()
        .get(0);
    let email: String = client
        .query_one("select email from auth.users", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!((todos, email.as_str()), (3, "alice@example.com"));

    client
        .batch_execute("create database plain_postgres")
        .await
        .unwrap();
    let mut plain_config = target_config.clone();
    plain_config.database = "plain_postgres".to_string();
    let plain = DatabaseFactory::create_for_restore(plain_config.clone(), &archive).await;
    let refused = plain
        .restore(&archive, Arc::new(JobLogger::new()))
        .await
        .unwrap_err();
    assert!(format!("{refused:#}").contains("new, empty Supabase project"));
    let leftovers: i64 = connect(&plain_config)
        .await
        .unwrap()
        .query_one(
            "select count(*) from pg_tables where schemaname = 'public'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(leftovers, 0);
}

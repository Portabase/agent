use crate::domain::factory::DatabaseFactory;
use crate::domain::postgres::connection::connect;
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
use crate::tests::init_tracing_for_test;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use testcontainers::core::{ExecCommand, IntoContainerPort};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const SERVER_SCRIPT: &str = r#"
until [ -f /certs/ready ]; do sleep 0.2; done
mkdir -p /ssl && cp /certs/* /ssl/ && chown -R postgres /ssl && chmod 600 /ssl/server.key
gosu postgres initdb -D /tmp/pgdata -U postgres --auth=trust >/dev/null
gosu postgres pg_ctl -D /tmp/pgdata -l /tmp/init.log -o "-c listen_addresses=''" -w start
gosu postgres psql -v ON_ERROR_STOP=1 -U postgres -c "create role testuser login password 'changeme'" -c "create role certuser login" -c "create database testdb owner testuser"
gosu postgres pg_ctl -D /tmp/pgdata -m fast -w stop
exec gosu postgres postgres -D /tmp/pgdata -c listen_addresses=* -c ssl=on -c ssl_cert_file=/ssl/server.crt -c ssl_key_file=/ssl/server.key -c ssl_ca_file=/ssl/ca.crt -c hba_file=/ssl/pg_hba.conf
"#;

const PG_HBA: &str = "local all all trust
hostnossl all all all reject
hostssl all certuser all cert
hostssl all all all scram-sha-256
";

fn openssl(directory: &Path, arguments: &[&str]) {
    let output = Command::new("openssl")
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "openssl {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn issue(directory: &Path, name: &str, common_name: &str, extensions: Option<&str>) {
    let key = format!("{name}.key");
    let request = format!("{name}.csr");
    let certificate = format!("{name}.crt");
    let extensions_file = format!("{name}.ext");
    let subject = format!("/CN={common_name}");
    openssl(
        directory,
        &[
            "req", "-newkey", "rsa:2048", "-nodes", "-keyout", &key, "-out", &request, "-subj",
            &subject,
        ],
    );
    let mut arguments = vec![
        "x509",
        "-req",
        "-in",
        &request,
        "-CA",
        "ca.crt",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-days",
        "2",
        "-out",
        &certificate,
    ];
    if let Some(extensions) = extensions {
        std::fs::write(directory.join(&extensions_file), extensions).unwrap();
        arguments.extend(["-extfile", &extensions_file]);
    }
    openssl(directory, &arguments);
    std::fs::set_permissions(
        directory.join(&key),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
}

fn generate_certificates(directory: &Path, host: &str) {
    openssl(
        directory,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
            "-days",
            "2",
            "-subj",
            "/CN=portabase-test-ca",
        ],
    );
    let alternative_name = if host.parse::<IpAddr>().is_ok() {
        format!("IP:{host}")
    } else {
        format!("DNS:{host}")
    };
    issue(
        directory,
        "server",
        "postgres-tls-test",
        Some(&format!("subjectAltName={alternative_name}\n")),
    );
    issue(directory, "client", "certuser", None);
    openssl(
        directory,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "other-ca.key",
            "-out",
            "other-ca.crt",
            "-days",
            "2",
            "-subj",
            "/CN=unrelated-ca",
        ],
    );
}

async fn push(container: &ContainerAsync<GenericImage>, path: &str, content: &str) {
    container
        .exec(ExecCommand::new([
            "sh",
            "-c",
            "mkdir -p /certs && printf '%s' \"$1\" > \"$2\"",
            "sh",
            content,
            path,
        ]))
        .await
        .unwrap();
}

struct TlsServer {
    _container: ContainerAsync<GenericImage>,
    _certificates: TempDir,
    certificates_path: String,
    host: String,
    port: u16,
}

impl TlsServer {
    fn config(&self, username: &str, password: &str, options: &[(&str, &str)]) -> DatabaseConfig {
        DatabaseConfig {
            name: "Postgres TLS".to_string(),
            database: "testdb".to_string(),
            db_type: DbType::Postgresql,
            username: username.to_string(),
            password: password.to_string(),
            port: self.port,
            host: self.host.clone(),
            generated_id: "9c4a3f39-07a4-4f37-9a0e-6f2d3c1f5a11".to_string(),
            path: "".to_string(),
            max_packet_size: "".to_string(),
            volume_name: "".to_string(),
            container_name: None,
            options: options
                .iter()
                .map(|(key, value)| {
                    (
                        key.to_string(),
                        json!(value.replace("{certs}", &self.certificates_path)),
                    )
                })
                .collect::<HashMap<_, _>>(),
        }
    }
}

async fn start_tls_server() -> TlsServer {
    let container = GenericImage::new("postgres", "17")
        .with_exposed_port(5432.tcp())
        .with_entrypoint("sh")
        .with_cmd(["-c", SERVER_SCRIPT])
        .start()
        .await
        .unwrap();
    let host = container.get_host().await.unwrap().to_string();
    let port = container.get_host_port_ipv4(5432).await.unwrap();

    let certificates = TempDir::new().unwrap();
    generate_certificates(certificates.path(), &host);
    for file in ["ca.crt", "server.crt", "server.key"] {
        let content = std::fs::read_to_string(certificates.path().join(file)).unwrap();
        push(&container, &format!("/certs/{file}"), &content).await;
    }
    push(&container, "/certs/pg_hba.conf", PG_HBA).await;
    push(&container, "/certs/ready", "").await;

    let server = TlsServer {
        _container: container,
        certificates_path: certificates.path().display().to_string(),
        _certificates: certificates,
        host,
        port,
    };
    let probe = server.config("testuser", "changeme", &[("ssl_mode", "require")]);
    for _ in 0..120 {
        if connect(&probe).await.is_ok() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("TLS postgres never became ready");
}

#[tokio::test]
async fn postgres_tls_modes_follow_libpq() {
    init_tracing_for_test();
    let server = start_tls_server().await;

    let plain = server.config("testuser", "changeme", &[]);
    assert!(
        connect(&plain).await.is_err(),
        "hostnossl is rejected, so plain TCP must fail"
    );

    for mode in ["prefer", "require"] {
        let config = server.config("testuser", "changeme", &[("ssl_mode", mode)]);
        assert!(
            connect(&config).await.is_ok(),
            "{mode} without a CA must not verify the server"
        );
    }

    for mode in ["verify-ca", "verify-full"] {
        let trusted = server.config(
            "testuser",
            "changeme",
            &[("ssl_mode", mode), ("ssl_root_cert", "{certs}/ca.crt")],
        );
        assert!(connect(&trusted).await.is_ok(), "{mode} with the right CA");
        let untrusted = server.config(
            "testuser",
            "changeme",
            &[
                ("ssl_mode", mode),
                ("ssl_root_cert", "{certs}/other-ca.crt"),
            ],
        );
        assert!(
            connect(&untrusted).await.is_err(),
            "{mode} with an unrelated CA"
        );
        let missing = server.config("testuser", "changeme", &[("ssl_mode", mode)]);
        assert!(
            connect(&missing).await.is_err(),
            "{mode} without ssl_root_cert"
        );
    }

    let typo = server.config("testuser", "changeme", &[("ssl_mode", "verify_full")]);
    assert!(
        connect(&typo).await.is_err(),
        "an unknown ssl_mode never falls back to plain TCP"
    );

    let certificate_auth = server.config(
        "certuser",
        "",
        &[
            ("ssl_mode", "verify-full"),
            ("ssl_root_cert", "{certs}/ca.crt"),
            ("ssl_cert", "{certs}/client.crt"),
            ("ssl_key", "{certs}/client.key"),
        ],
    );
    assert!(
        connect(&certificate_auth).await.is_ok(),
        "client certificate without password"
    );
    let without_certificate = server.config(
        "certuser",
        "",
        &[
            ("ssl_mode", "verify-full"),
            ("ssl_root_cert", "{certs}/ca.crt"),
        ],
    );
    assert!(
        connect(&without_certificate).await.is_err(),
        "cert auth needs the client certificate"
    );
    let half = server.config(
        "certuser",
        "",
        &[("ssl_mode", "require"), ("ssl_cert", "{certs}/client.crt")],
    );
    assert!(connect(&half).await.is_err(), "ssl_cert without ssl_key");

    let backup_dir = TempDir::new().unwrap();
    for config in [
        server.config(
            "testuser",
            "changeme",
            &[
                ("ssl_mode", "verify-full"),
                ("ssl_root_cert", "{certs}/ca.crt"),
            ],
        ),
        certificate_auth.clone(),
    ] {
        let database = DatabaseFactory::create_for_backup(config.clone()).await;
        let dump = database
            .backup(backup_dir.path(), Arc::new(JobLogger::new()))
            .await;
        assert!(
            dump.is_ok_and(|path| path.is_file()),
            "pg_dump over TLS as {}",
            config.username
        );
    }
}

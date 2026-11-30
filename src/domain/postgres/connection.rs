use crate::domain::postgres::format::PostgresDumpFormat;
use crate::services::config::DatabaseConfig;
use crate::settings::CONFIG;
use anyhow::{Context, Result};
use std::io::Cursor;
use std::path::Path;
use tokio_postgres::{Client, Config, config::SslMode};
use tracing::{debug, error, info};

use rustls::ClientConfig;
use rustls_tokio_postgres::MakeRustlsConnect;

pub async fn connect(cfg: &DatabaseConfig) -> Result<Client> {
    info!("Connecting to postgres database {}:{}", cfg.host, cfg.port);
    debug!("postgres::connection::connect: cfg {:?}", cfg);

    let mut config = Config::new();
    config
        .host(&cfg.host)
        .port(cfg.port)
        .user(&cfg.username)
        .password(&cfg.password)
        .dbname(&cfg.database);

    if cfg.use_tls {
        if let Some(mode_str) = &cfg.ssl_mode {
            debug!("postgres::connection::connect: mode_str {}", mode_str);
            let ssl_mode = match mode_str.as_str() {
                "prefer" => SslMode::Prefer,
                "require" => SslMode::Require,
                _ => SslMode::Disable,
            };
            debug!("postgres::connection::connect: ssl_mode {:?}", ssl_mode);
            config.ssl_mode(ssl_mode);
        }

        debug!(
            "postgres::connection::connect: About to load root certs from {:?}",
            cfg.ca_path
        );
        let root_store = load_root_certs(cfg.ca_path.as_deref()).await?;
        debug!("postgres::connection::connect: Root certs loaded");

        debug!(
            "postgres::connection::connect: About to load client certs from {:?} and key from {:?}",
            cfg.tls_cert_path, cfg.tls_key_path
        );
        let (client_certs, client_key) =
            load_client_certs_and_key(cfg.tls_cert_path.as_deref(), cfg.tls_key_path.as_deref())
                .await?;
        debug!("postgres::connection::connect: Client certs and key loaded");

        debug!(
            "postgres::connection::connect: Creating MakeRustlsConnect with {} root certs",
            root_store.len()
        );
        debug!(
            "postgres::connection::connect: Client certs count: {}",
            client_certs.len()
        );
        debug!(
            "postgres::connection::connect: About to connect to {}:{}",
            cfg.host, cfg.port
        );

        let client_config = ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_client_auth_cert(client_certs, client_key)?;

        let tls = MakeRustlsConnect::new(client_config);

        debug!("postgres::connection::connect: Attempting connection with timeout (10s)");

        match tokio::time::timeout(std::time::Duration::from_secs(10), config.connect(tls)).await {
            Ok(Ok((client, connection))) => {
                debug!("postgres::connection::connect: Connection successful");
                tokio::spawn(async move {
                    if let Err(e) = connection.await {
                        error!("Postgres connection error: {}", e);
                    }
                });
                Ok(client)
            }
            Ok(Err(e)) => {
                error!(
                    "postgres::connection::connect: TLS connection failed: {:?}",
                    e
                );
                Err(anyhow::anyhow!("Failed to connect to PostgreSQL: {}", e))
            }
            Err(elapsed) => {
                error!(
                    "postgres::connection::connect: Connection timeout after 10s: {}",
                    elapsed
                );
                Err(anyhow::anyhow!("PostgreSQL connection timeout"))
            }
        }
    } else {
        use tokio_postgres::NoTls;
        let (client, connection) = config.connect(NoTls).await?;

        tokio::spawn(async move {
            if let Err(e) = connection.await {
                error!("Postgres connection error: {}", e);
            }
        });

        Ok(client)
    }
}

async fn load_root_certs(ca_path: Option<&str>) -> Result<rustls::RootCertStore> {
    let mut root_store = rustls::RootCertStore::empty();

    if let Some(path) = ca_path {
        debug!(
            "postgres::connection::load_root_certs: Reading CA from {}",
            path
        );

        // Add a timeout to catch hangs
        let ca_file = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::fs::read(path),
        )
        .await
        {
            Ok(Ok(data)) => {
                debug!(
                    "postgres::connection::load_root_certs: CA file read successfully, {} bytes",
                    data.len()
                );
                data
            }
            Ok(Err(e)) => {
                error!(
                    "postgres::connection::load_root_certs: Failed to read CA file: {}",
                    e
                );
                return Err(anyhow::anyhow!("Failed to read CA certificate file: {}", e));
            }
            Err(_) => {
                error!(
                    "postgres::connection::load_root_certs: Timeout reading CA file after 5 seconds"
                );
                return Err(anyhow::anyhow!("Timeout reading CA certificate file"));
            }
        };

        debug!(
            "postgres::connection::load_root_certs: About to parse {} bytes",
            ca_file.len()
        );

        let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(&ca_file))
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to parse CA certificate")?;

        debug!(
            "postgres::connection::load_root_certs: Parsed {} CA certificates",
            certs.len()
        );

        for cert in &certs {
            root_store
                .add(cert.clone())
                .context("Failed to add CA certificate to root store")?;
        }

        debug!(
            "postgres::connection::load_root_certs: All {} certificates added to root store",
            certs.len()
        );
    }

    debug!("postgres::connection::load_root_certs: Returning root store");
    Ok(root_store)
}

async fn load_client_certs_and_key(
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> Result<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
)> {
    let cert_path =
        cert_path.ok_or_else(|| anyhow::anyhow!("Client certificate path is required"))?;
    let key_path = key_path.ok_or_else(|| anyhow::anyhow!("Client key path is required"))?;

    debug!(
        "postgres::connection::load_client_certs_and_key: Reading cert from {}",
        cert_path
    );
    let cert_file = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::fs::read(cert_path),
    )
    .await
    {
        Ok(Ok(data)) => {
            debug!(
                "postgres::connection::load_client_certs_and_key: Cert file read, {} bytes",
                data.len()
            );
            data
        }
        Ok(Err(e)) => {
            error!(
                "postgres::connection::load_client_certs_and_key: Failed to read cert file: {}",
                e
            );
            return Err(anyhow::anyhow!(
                "Failed to read client certificate file: {}",
                e
            ));
        }
        Err(_) => {
            error!("postgres::connection::load_client_certs_and_key: Timeout reading cert file");
            return Err(anyhow::anyhow!("Timeout reading client certificate file"));
        }
    };

    debug!(
        "postgres::connection::load_client_certs_and_key: Reading key from {}",
        key_path
    );
    let key_file =
        match tokio::time::timeout(std::time::Duration::from_secs(5), tokio::fs::read(key_path))
            .await
        {
            Ok(Ok(data)) => {
                debug!(
                    "postgres::connection::load_client_certs_and_key: Key file read, {} bytes",
                    data.len()
                );
                data
            }
            Ok(Err(e)) => {
                error!(
                    "postgres::connection::load_client_certs_and_key: Failed to read key file: {}",
                    e
                );
                return Err(anyhow::anyhow!("Failed to read client key file: {}", e));
            }
            Err(_) => {
                error!("postgres::connection::load_client_certs_and_key: Timeout reading key file");
                return Err(anyhow::anyhow!("Timeout reading client key file"));
            }
        };

    debug!("postgres::connection::load_client_certs_and_key: Parsing certificates");
    let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(&cert_file))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to parse client certificate")?;

    debug!(
        "postgres::connection::load_client_certs_and_key: Parsed {} certs, loading key",
        certs.len()
    );

    let key = load_private_key(&key_file)?;

    debug!("postgres::connection::load_client_certs_and_key: Successfully loaded cert and key");

    Ok((certs, key))
}

fn load_private_key(key_data: &[u8]) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let key_str = String::from_utf8_lossy(key_data);

    if key_str.contains("-----BEGIN PRIVATE KEY-----") {
        // PKCS#8 format
        let keys = rustls_pemfile::pkcs8_private_keys(&mut Cursor::new(key_data))
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to parse PKCS#8 private key")?;

        keys.into_iter()
            .next()
            .map(|k| k.into())
            .ok_or_else(|| anyhow::anyhow!("No PKCS#8 private key found"))
    } else if key_str.contains("-----BEGIN EC PRIVATE KEY-----") {
        // SEC1/EC format
        let keys = rustls_pemfile::ec_private_keys(&mut Cursor::new(key_data))
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to parse EC private key")?;

        keys.into_iter()
            .next()
            .map(|k| k.into())
            .ok_or_else(|| anyhow::anyhow!("No EC private key found"))
    } else if key_str.contains("-----BEGIN RSA PRIVATE KEY-----") {
        // Traditional RSA format (PKCS#1)
        let keys = rustls_pemfile::rsa_private_keys(&mut Cursor::new(key_data))
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to parse RSA private key")?;

        keys.into_iter()
            .next()
            .map(|k| k.into())
            .ok_or_else(|| anyhow::anyhow!("No RSA private key found"))
    } else {
        Err(anyhow::anyhow!("Unsupported private key format"))
    }
}

pub async fn server_version(cfg: &DatabaseConfig) -> Result<String> {
    let client = connect(cfg).await?;
    let version: String = client.query_one("SHOW server_version;", &[]).await?.get(0);

    Ok(version)
}

pub async fn server_version_major(cfg: &DatabaseConfig) -> Result<u32> {
    let v = server_version(cfg).await?;
    Ok(v.split(['.', ' '])
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(17))
}

pub async fn is_superuser(cfg: &DatabaseConfig) -> Result<bool> {
    let client = connect(cfg).await?;
    let is_super: bool = client
        .query_one("SELECT current_setting('is_superuser') = 'on';", &[])
        .await?
        .get(0);

    Ok(is_super)
}

pub async fn can_drop_database(cfg: &DatabaseConfig) -> Result<bool> {
    let client = connect(cfg).await?;
    let row = client
        .query_one(
            "SELECT r.rolsuper OR (r.rolcreatedb AND pg_catalog.pg_has_role(current_user, d.datdba, 'USAGE')) \
             FROM pg_roles r, pg_database d \
             WHERE r.rolname = current_user AND d.datname = current_database()",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

pub fn select_pg_path(version: &str) -> std::path::PathBuf {
    select_pg_path_with(version, &CONFIG.pg_bin_dir)
}

pub(crate) fn select_pg_path_with(version: &str, pg_bin_dir: &str) -> std::path::PathBuf {
    let major = version.split('.').next().unwrap_or("17");

    if !pg_bin_dir.is_empty() {
        return pg_bin_dir.into();
    }

    let candidates: Vec<std::path::PathBuf> = if cfg!(target_os = "windows") {
        vec![
            // Default install path used by the official EDB Windows installer
            format!(r"C:\Program Files\PostgreSQL\{major}\bin").into(),
            format!(r"C:\Program Files (x86)\PostgreSQL\{major}\bin").into(),
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            // Homebrew on Apple Silicon
            format!("/opt/homebrew/opt/postgresql@{major}/bin").into(),
            // Homebrew on Intel
            format!("/usr/local/opt/postgresql@{major}/bin").into(),
            // Postgres.app
            format!("/Applications/Postgres.app/Contents/Versions/{major}/bin").into(),
        ]
    } else {
        vec![
            // Debian/Ubuntu packages
            format!("/usr/lib/postgresql/{major}/bin").into(),
            // Common RPM-based distro layout
            format!("/usr/pgsql-{major}/bin").into(),
        ]
    };

    if let Some(found) = candidates.into_iter().find(|p| pg_dump_exists_in(p)) {
        return found;
    }

    if let Some(dir) = find_pg_dump_in_path() {
        return dir;
    }

    format!("/usr/lib/postgresql/{}/bin", major).into()
}

pub(crate) fn pg_dump_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "pg_dump.exe"
    } else {
        "pg_dump"
    }
}

pub(crate) fn pg_dumpall_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "pg_dumpall.exe"
    } else {
        "pg_dumpall"
    }
}

pub(crate) fn psql_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "psql.exe"
    } else {
        "psql"
    }
}

pub(crate) fn pg_restore_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "pg_restore.exe"
    } else {
        "pg_restore"
    }
}

pub(crate) fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub(crate) fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub(crate) fn pg_dump_exists_in(dir: &std::path::Path) -> bool {
    dir.join(pg_dump_binary_name()).is_file()
}

fn find_pg_dump_in_path() -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).find(|dir| pg_dump_exists_in(dir))
}

pub async fn terminate_connections(cfg: &DatabaseConfig) -> Result<()> {
    let mut admin = cfg.clone();
    admin.database = "postgres".to_string().into();

    let client = connect(&admin).await?;

    client
        .execute(
            r#"
            SELECT pg_terminate_backend(pid)
            FROM pg_stat_activity
            WHERE datname = $1
              AND pid <> pg_backend_pid();
            "#,
            &[&cfg.database],
        )
        .await?;

    Ok(())
}

pub async fn terminate_all_connections(cfg: &DatabaseConfig) -> Result<()> {
    let mut admin = cfg.clone();
    admin.database = "postgres".to_string().into();

    let client = connect(&admin).await?;

    client
        .execute(
            r#"
            SELECT pg_terminate_backend(pid)
            FROM pg_stat_activity
            WHERE datname NOT IN ('postgres', 'template0', 'template1')
              AND pid <> pg_backend_pid();
            "#,
            &[],
        )
        .await?;

    Ok(())
}

pub async fn drop_and_recreate_database(cfg: &DatabaseConfig) -> Result<()> {
    let mut admin_cfg = cfg.clone();
    admin_cfg.database = "postgres".to_string();
    let admin = connect(&admin_cfg).await?;

    let row = admin
        .query_opt(
            r#"
            SELECT pg_encoding_to_char(encoding), datcollate, datctype,
                   pg_get_userbyid(datdba), datistemplate
            FROM pg_database WHERE datname = $1
            "#,
            &[&cfg.database],
        )
        .await?;

    let (encoding, collate, ctype, owner) = match &row {
        Some(r) => (
            r.get::<_, String>(0),
            r.get::<_, String>(1),
            r.get::<_, String>(2),
            r.get::<_, String>(3),
        ),
        None => ("UTF8".into(), "C".into(), "C".into(), cfg.username.clone()),
    };

    if let Some(r) = &row {
        if r.get::<_, bool>(4) {
            anyhow::bail!("Refusing to drop template database {}", cfg.database);
        }
    }

    let db = quote_ident(&cfg.database);

    if let Err(e) = admin
        .batch_execute(&format!("ALTER DATABASE {db} WITH ALLOW_CONNECTIONS false"))
        .await
    {
        tracing::warn!("ALLOW_CONNECTIONS false failed for {}: {e}", cfg.database);
    }

    let major = server_version_major(&admin_cfg).await?;
    let drop_stmt = if major >= 13 {
        format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")
    } else {
        format!("DROP DATABASE IF EXISTS {db}")
    };

    let mut last_err = None;
    let mut dropped = false;
    for _ in 0..3 {
        let _ = terminate_connections(cfg).await;
        match admin.batch_execute(&drop_stmt).await {
            Ok(()) => {
                dropped = true;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }

    if !dropped {
        let _ = admin
            .batch_execute(&format!("ALTER DATABASE {db} WITH ALLOW_CONNECTIONS true"))
            .await;
        return Err(last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("DROP DATABASE {} failed", cfg.database)));
    }

    admin
        .batch_execute(&format!(
            "CREATE DATABASE {db} OWNER {} TEMPLATE template0 ENCODING {} LC_COLLATE {} LC_CTYPE {}",
            quote_ident(&owner),
            quote_literal(&encoding),
            quote_literal(&collate),
            quote_literal(&ctype),
        ))
        .await?;

    Ok(())
}

pub fn sniff_format(restore_file: &Path) -> Result<PostgresDumpFormat> {
    use std::io::Read;
    let mut f = std::fs::File::open(restore_file)?;
    let mut magic = [0u8; 5];
    let n = f.read(&mut magic)?;
    let head = &magic[..n];
    if head.starts_with(b"PGDMP") {
        Ok(PostgresDumpFormat::Fc)
    } else if head.starts_with(&[0x1f, 0x8b]) {
        Ok(PostgresDumpFormat::Fd)
    } else {
        anyhow::bail!("Unrecognized dump format for {:?}", restore_file)
    }
}

pub fn detect_format_from_file(restore_file: &Path) -> PostgresDumpFormat {
    match restore_file.extension().and_then(|e| e.to_str()) {
        Some("dump") => PostgresDumpFormat::Fc,
        Some("gz") => PostgresDumpFormat::Fd,
        // Some("tar.gz") => PostgresDumpFormat::Fd,
        _ => PostgresDumpFormat::Fc,
    }
}

pub async fn drop_all_schemas(cfg: &DatabaseConfig) -> Result<Vec<String>> {
    let client = connect(cfg).await?;
    let rows = client
        .query(
            r#"
            SELECT nspname FROM pg_namespace
            WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
              AND nspname NOT LIKE 'pg\_temp\_%'
              AND nspname NOT LIKE 'pg\_toast\_temp\_%'
            ORDER BY nspname
            "#,
            &[],
        )
        .await?;
    let schemas: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
    for s in &schemas {
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(s)))
            .await?;
    }
    client
        .batch_execute("SELECT lo_unlink(oid) FROM pg_largeobject_metadata")
        .await
        .ok();
    Ok(schemas)
}

pub async fn recreate_public_schema(cfg: &DatabaseConfig, owner: &str) -> Result<()> {
    let client = connect(cfg).await?;
    client
        .batch_execute(&format!(
            "CREATE SCHEMA IF NOT EXISTS public AUTHORIZATION {}; GRANT USAGE ON SCHEMA public TO PUBLIC;",
            quote_ident(owner)
        ))
        .await?;
    Ok(())
}

pub async fn detect_format_from_size(cfg: &DatabaseConfig) -> PostgresDumpFormat {
    info!(
        "Detecting database format {:?} - {:?}",
        cfg.name, cfg.generated_id
    );

    let client = match connect(cfg).await {
        Ok(c) => c,
        Err(_) => return PostgresDumpFormat::Fc,
    };

    let row = match client
        .query_one("SELECT pg_database_size(current_database());", &[])
        .await
    {
        Ok(r) => r,
        Err(_) => return PostgresDumpFormat::Fc,
    };

    let size_bytes: i64 = row.get(0);
    info!("Size of database is {} bytes", size_bytes);

    // > 1 Go
    if size_bytes > 1_000_000_000 {
        info!("Using -Fd format");
        PostgresDumpFormat::Fd
    } else {
        info!("Using -Fc format");
        PostgresDumpFormat::Fc
    }
}

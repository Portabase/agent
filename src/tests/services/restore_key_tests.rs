use crate::core::context::Context;
use crate::services::api::ApiClient;
use crate::services::api::models::agent::status::RestoreFile;
use crate::services::backup::logger::JobLogger;
use crate::services::config::DbType;
use crate::services::restore::RestoreService;
use crate::utils::edge_key::{EdgeKey, EncryptionKey};
use crate::utils::file::encrypt_file_stream_gcm;
use base64::{Engine as _, engine::general_purpose};
use futures::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PLAINTEXT: &[u8] = b"restore key payload";

fn service_with_edge_key(edge_key_b64: String) -> RestoreService {
    RestoreService::new(Arc::new(Context {
        edge_key: EdgeKey { server_url: String::new(), agent_id: "agent-1".to_string(), master_key_b64: edge_key_b64 },
        api: ApiClient::new(String::new()),
        backup_keys: Default::default(),
    }))
}

async fn encrypted_bytes(dir: &Path, key_b64: &str) -> Vec<u8> {
    let plain = dir.join("plain");
    tokio::fs::write(&plain, PLAINTEXT).await.unwrap();
    let mut stream = encrypt_file_stream_gcm(plain, EncryptionKey { key_b64: key_b64.to_string(), kid: None }).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    bytes
}

async fn encrypted_archive(dir: &Path, key_b64: &str) -> PathBuf {
    let archive = dir.join("backup.tar.gz.enc");
    tokio::fs::write(&archive, encrypted_bytes(dir, key_b64).await).await.unwrap();
    archive
}

#[tokio::test]
async fn archive_restore_uses_the_key_sent_by_the_dashboard() {
    let tmp = TempDir::new().unwrap();
    let dashboard_key = general_purpose::STANDARD.encode([11u8; 32]);
    let archive = encrypted_archive(tmp.path(), &dashboard_key).await;
    let service = service_with_edge_key(general_purpose::STANDARD.encode([12u8; 32]));

    let prepared = service
        .prepare_archive(archive, tmp.path(), &DbType::Files, Arc::new(JobLogger::new()), Some(dashboard_key))
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(prepared).await.unwrap(), PLAINTEXT);
}

#[tokio::test]
async fn archive_restore_without_dashboard_key_uses_the_edge_key() {
    let tmp = TempDir::new().unwrap();
    let archive = encrypted_archive(tmp.path(), &general_purpose::STANDARD.encode([11u8; 32])).await;
    let service = service_with_edge_key(general_purpose::STANDARD.encode([12u8; 32]));

    let error = service
        .prepare_archive(archive, tmp.path(), &DbType::Files, Arc::new(JobLogger::new()), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("AES-GCM decryption failed"));
}

#[tokio::test]
async fn chain_files_use_their_own_key() {
    let tmp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let file_key = general_purpose::STANDARD.encode([13u8; 32]);
    Mock::given(method("GET"))
        .and(path("/chain/0.tar.gz.enc"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(encrypted_bytes(tmp.path(), &file_key).await))
        .mount(&server)
        .await;

    let service = service_with_edge_key(general_purpose::STANDARD.encode([14u8; 32]));
    let files = vec![RestoreFile {
        url: format!("{}/chain/0.tar.gz.enc", server.uri()),
        size: None,
        key_ciphertext: None,
        key_b64: Some(file_key),
    }];
    let download_dir = TempDir::new().unwrap();
    let bundles = service.download_chain(files, download_dir.path(), Arc::new(JobLogger::new())).await.unwrap();
    assert_eq!(tokio::fs::read(&bundles[0]).await.unwrap(), PLAINTEXT);
}

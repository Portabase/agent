use crate::core::context::Context;
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::backup::models::{BackupResult, UploadResult};
use crate::services::storage::StorageProvider;
use crate::utils::common::BackupMethod;
use crate::utils::edge_key::{EncryptionKey, derive_key};
use crate::utils::file::{full_file_name, full_file_path};
use crate::utils::stream::build_stream;
use crate::utils::tus::upload_to_tus_stream_with_headers;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue};
use std::sync::Arc;
use tokio::fs;
use tracing::error;

pub const LOCAL_STORAGE_USER: &str = "portabase";

pub fn local_storage_password(master_key_b64: &str) -> Result<String> {
    Ok(hex::encode(derive_key(master_key_b64, b"portabase/local-storage/v1")?))
}

pub struct LocalProvider;

#[async_trait]
impl StorageProvider for LocalProvider {
    async fn upload(
        &self,
        ctx: Arc<Context>,
        result: BackupResult,
        method: BackupMethod,
        storage: &DatabaseStorage,
        encryption: Option<EncryptionKey>,
        backup_storage_id: &str,
    ) -> UploadResult {
        let Some(file_path) = result.backup_file else {
            return UploadResult {
                storage_id: storage.id.clone(),
                success: false,
                error: Some("File path error".to_string()),
                remote_file_path: None,
                total_size: None,
            };
        };

        let encrypt = encryption.is_some();

        let file_name = full_file_name(encrypt);
        let remote_file_path = full_file_path(&file_name, storage.folder_name.as_deref(), storage.path_prefix.as_deref());

        let total_size = match fs::metadata(&file_path).await {
            Ok(meta) => meta.len(),
            Err(e) => {
                error!("Failed to get file size: {}", e);
                return UploadResult {
                    storage_id: storage.id.clone(),
                    success: false,
                    error: Some(e.to_string()),
                    remote_file_path: None,
                    total_size: None,
                };
            }
        };

        let upload = match build_stream(&file_path, encryption.as_ref()).await {
            Ok(u) => u,
            Err(e) => {
                error!("Stream build failed: {}", e);
                return UploadResult {
                    storage_id: storage.id.clone(),
                    success: false,
                    error: Some(e.to_string()),
                    remote_file_path: None,
                    total_size: None,
                };
            }
        };

        let mut extra_headers = HeaderMap::new();

        extra_headers.insert("X-File-Name", HeaderValue::from_str(&file_name).unwrap());
        extra_headers.insert(
            "X-File-Size",
            HeaderValue::from_str(&total_size.to_string()).unwrap(),
        );
        extra_headers.insert(
            "X-File-Path",
            HeaderValue::from_str(&remote_file_path).unwrap(),
        );
        extra_headers.insert(
            "X-Generated-Id",
            HeaderValue::from_str(&result.generated_id).unwrap(),
        );
        extra_headers.insert(
            "X-Backup-Storage-Id",
            HeaderValue::from_str(backup_storage_id).unwrap(),
        );
        extra_headers.insert("X-Status", HeaderValue::from_str(&result.status).unwrap());
        extra_headers.insert(
            "X-Method",
            HeaderValue::from_str(&method.to_string()).unwrap(),
        );

        let tus_endpoint = format!("{}/tus/files", ctx.edge_key.server_url);

        match upload_to_tus_stream_with_headers(
            upload.stream,
            &tus_endpoint,
            extra_headers,
            total_size,
        )
        .await
        {
            Ok(_) => UploadResult {
                storage_id: storage.id.clone(),
                success: true,
                error: None,
                remote_file_path: Some(remote_file_path),
                total_size: Some(total_size),
            },
            Err(e) => {
                error!("Local upload failed: {}", e);
                UploadResult {
                    storage_id: storage.id.clone(),
                    success: false,
                    error: Some(e.to_string()),
                    remote_file_path: None,
                    total_size: None,
                }
            }
        }
    }
}

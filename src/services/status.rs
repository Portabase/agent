#![allow(dead_code)]

use crate::core::context::Context;
use crate::domain::factory::DatabaseFactory;
use crate::services::api::endpoints::status::DatabasePayload;
use crate::services::api::models::agent::log_stream::{LogStreamReport, RestoreLogPage};
use crate::services::api::models::agent::status::DatabaseStatus;
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::api::models::agent::status::PingResult;
use crate::services::config::{build_config, cluster_method, files_method, pitr_enabled, DatabaseConfig, DbType, InputDatabaseConfig};
use crate::settings::CONFIG;
use crate::utils::edge_key::BackupKeys;
use crate::utils::file::decrypt_json_gcm;
use futures::future::try_join_all;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;
use tracing::{error, info};

pub fn resolve_dashboard_config(
    status: &mut DatabaseStatus,
    master_key_b64: &str,
) -> Result<(), String> {
    if status.config_encrypted != Some(true) {
        return Ok(());
    }
    let ciphertext = status
        .config_ciphertext
        .as_deref()
        .ok_or("config_encrypted set but config_ciphertext missing")?;

    let plaintext = decrypt_json_gcm(ciphertext, master_key_b64)
        .map_err(|e| format!("Failed to decrypt config: {e}"))?;
    let input: InputDatabaseConfig = serde_json::from_slice(&plaintext)
        .map_err(|e| format!("Failed to parse decrypted config: {e}"))?;
    status.resolved_config = Some(build_config(input)?);
    Ok(())
}

fn decrypt_storage(ciphertext: &str, master_key_b64: &str, what: &str) -> Result<Option<DatabaseStorage>, String> {
    let plaintext = decrypt_json_gcm(ciphertext, master_key_b64)
        .map_err(|e| format!("Failed to decrypt {what} storage: {e}"))?;
    let storages: Vec<DatabaseStorage> = serde_json::from_slice(&plaintext)
        .map_err(|e| format!("Failed to parse {what} storage: {e}"))?;
    Ok(storages.into_iter().next())
}

pub fn resolve_restore_storage(status: &mut DatabaseStatus, master_key_b64: &str) -> Result<(), String> {
    if let Some(ciphertext) = status.data.restore.storage_ciphertext.clone() {
        status.data.restore.storage = decrypt_storage(&ciphertext, master_key_b64, "restore")?;
    }
    Ok(())
}

pub fn resolve_backup_keys(status: &DatabaseStatus, edge_key_b64: &str) -> Result<Option<BackupKeys>, String> {
    let Some(ciphertext) = status.keys_ciphertext.as_deref() else {
        return Ok(None);
    };
    let plaintext = decrypt_json_gcm(ciphertext, edge_key_b64).map_err(|e| format!("Failed to decrypt backup keys: {e}"))?;
    serde_json::from_slice(&plaintext).map(Some).map_err(|e| format!("Failed to parse backup keys: {e}"))
}

pub(crate) fn decrypt_key(ciphertext: &str, edge_key_b64: &str) -> Result<String, String> {
    let plaintext = decrypt_json_gcm(ciphertext, edge_key_b64).map_err(|e| format!("Failed to decrypt restore key: {e}"))?;
    serde_json::from_slice(&plaintext).map_err(|e| format!("Failed to parse restore key: {e}"))
}

pub fn resolve_restore_keys(status: &mut DatabaseStatus, edge_key_b64: &str) -> Result<(), String> {
    let restore = &mut status.data.restore;
    if let Some(ciphertext) = restore.key_ciphertext.as_deref() {
        restore.key_b64 = Some(decrypt_key(ciphertext, edge_key_b64)?);
    }
    for file in restore.files.iter_mut() {
        if let Some(ciphertext) = file.key_ciphertext.as_deref() {
            file.key_b64 = Some(decrypt_key(ciphertext, edge_key_b64)?);
        }
    }
    Ok(())
}

pub(crate) fn resolve_log_page_keys(page: &mut RestoreLogPage, edge_key_b64: &str) -> Result<(), String> {
    for file in page.files.iter_mut() {
        if let Some(ciphertext) = file.key_ciphertext.as_deref() {
            file.key_b64 = Some(decrypt_key(ciphertext, edge_key_b64)?);
        }
    }
    Ok(())
}

pub fn payload_method(db: &DatabaseConfig, local_ids: &HashSet<String>) -> Option<&'static str> {
    match db.db_type {
        DbType::Files => local_ids.contains(&db.generated_id).then(|| files_method(db)),
        DbType::PostgresqlCluster | DbType::Db2 => local_ids.contains(&db.generated_id).then(|| cluster_method(db)),
        _ => None,
    }
}

pub fn payload_pitr(db: &DatabaseConfig, local_ids: &HashSet<String>) -> Option<bool> {
    match db.db_type {
        DbType::PostgresqlCluster => local_ids.contains(&db.generated_id).then(|| pitr_enabled(db)),
        _ => None,
    }
}

pub(crate) async fn reachable(db: &DatabaseConfig) -> bool {
    let db_engine = DatabaseFactory::create_for_backup(db.clone()).await;
    match db_engine.ping().await {
        Ok(reachable) => reachable,
        Err(error) => {
            error!("Ping {} failed: {error:#}", db.name);
            false
        }
    }
}

pub struct StatusService {
    ctx: Arc<Context>,
    client: Client,
}

impl StatusService {
    pub fn new(ctx: Arc<Context>) -> Self {
        StatusService {
            ctx,
            client: Client::new(),
        }
    }

    pub async fn ping(
        &self,
        databases: &[DatabaseConfig],
        local_ids: &HashSet<String>,
        log_reports: &HashMap<String, LogStreamReport>,
    ) -> Result<PingResult, Box<dyn Error>> {
        let edge_key = &self.ctx.edge_key;

        let databases_payload: Vec<DatabasePayload> =
            try_join_all(databases.into_iter().map(|db| async move {
                let reachable = reachable(db).await;
                info!("Ping {} => {:?}", db.name, reachable);

                Ok::<DatabasePayload, anyhow::Error>(DatabasePayload {
                    name: &db.name,
                    dbms: &db.db_type.as_str(),
                    generated_id: &db.generated_id,
                    ping_status: reachable,
                    method: payload_method(db, local_ids),
                    pitr: payload_pitr(db, local_ids),
                    log_stream: log_reports.get(&db.generated_id).cloned(),
                })
            }))
            .await?;

        let version_str = CONFIG.app_version.as_str();
        let mut result = self
            .ctx
            .api
            .agent_status(
                &edge_key.agent_id,
                &version_str,
                CONFIG.reported_timezone.as_deref(),
                databases_payload,
            )
            .await?
            .unwrap();

        for db in result.databases.iter_mut() {
            if db.storages_encrypted == Some(true) {
                let ciphertext = db
                    .storages_ciphertext
                    .as_deref()
                    .ok_or("storages_encrypted set but storages_ciphertext missing")?;

                let plaintext = decrypt_json_gcm(ciphertext, &edge_key.master_key_b64)
                    .map_err(|e| format!("Failed to decrypt storages: {e}"))?;

                db.storages = serde_json::from_slice::<Vec<DatabaseStorage>>(&plaintext)
                    .map_err(|e| format!("Failed to parse decrypted storages: {e}"))?;
            }

            if let Err(e) = resolve_dashboard_config(db, &edge_key.master_key_b64) {
                tracing::warn!("Skipping dashboard config for {}: {e}", db.generated_id);
            }
            if let Err(e) = resolve_restore_storage(db, &edge_key.master_key_b64) {
                tracing::warn!("Snapshot restore storage unreadable for {}: {e}", db.generated_id);
            }
            if let Err(e) = resolve_restore_keys(db, &edge_key.master_key_b64) {
                tracing::warn!("Restore keys unreadable for {}: {e}", db.generated_id);
            }
            match resolve_backup_keys(db, &edge_key.master_key_b64) {
                Ok(Some(keys)) => self.ctx.store_backup_keys(db.generated_id.clone(), keys),
                Ok(None) => {}
                Err(e) => tracing::warn!("Backup keys unreadable for {}: {e}", db.generated_id),
            }
        }
        self.ctx.mark_status_received();
        Ok(result)
    }
}

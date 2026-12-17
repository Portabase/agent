use crate::services::api::ApiClient;
use crate::settings::CONFIG;
use crate::utils::edge_key::{BackupKeys, EdgeKey, EdgeKeyError, EncryptionKey, decode_edge_key};
use std::collections::HashMap;
use std::sync::RwLock;
use tracing::{debug, error, info};

#[derive(Debug)]
pub struct Context {
    #[allow(dead_code)]
    pub edge_key: EdgeKey,
    pub api: ApiClient,
    pub backup_keys: RwLock<Option<HashMap<String, BackupKeys>>>,
}

impl Context {
    pub fn new() -> Self {
        let key = &CONFIG.edge_key;

        if key.is_empty() {
            error!("EDGE_KEY missing");
            panic!("EDGE_KEY missing");
        }

        let edge_key = match decode_edge_key(key) {
            Ok(k) => {
                debug!("EDGE_KEY decoded successfully");
                info!("EDGE_KEY server_url: {}", k.server_url);
                info!("EDGE_KEY agent_id: {}", k.agent_id);
                k
            }
            Err(e) => {
                match e {
                    EdgeKeyError::Base64Error(_) => error!("Base64 decoding error"),
                    EdgeKeyError::JsonError(_) => error!("JSON parsing error"),
                    EdgeKeyError::InvalidKey => error!("Invalid EDGE_KEY"),
                }
                panic!("Cannot initialize AgentContext due to invalid EDGE_KEY");
            }
        };

        let server_url = format!("{}/api", edge_key.server_url);
        let api_client = ApiClient::new(server_url)
            .with_agent_auth(&edge_key.agent_id, &edge_key.master_key_b64);

        Context {
            edge_key: edge_key,
            api: api_client,
            backup_keys: RwLock::default(),
        }
    }

    pub fn backup_keys_for(&self, generated_id: &str) -> Option<BackupKeys> {
        self.backup_keys.read().ok()?.as_ref()?.get(generated_id).cloned()
    }

    pub fn store_backup_keys(&self, generated_id: String, keys: BackupKeys) {
        if let Ok(mut map) = self.backup_keys.write() {
            map.get_or_insert_with(HashMap::new).insert(generated_id, keys);
        }
    }

    pub fn mark_status_received(&self) {
        if let Ok(mut map) = self.backup_keys.write() {
            map.get_or_insert_with(HashMap::new);
        }
    }

    pub fn status_received(&self) -> bool {
        self.backup_keys.read().map(|map| map.is_some()).unwrap_or(false)
    }

    pub fn encryption_key_for(&self, generated_id: &str) -> EncryptionKey {
        match self.backup_keys_for(generated_id) {
            Some(keys) => EncryptionKey { key_b64: keys.backup_key_b64, kid: Some(format!("db:{generated_id}")) },
            None => EncryptionKey { key_b64: self.edge_key.master_key_b64.clone(), kid: None },
        }
    }
}

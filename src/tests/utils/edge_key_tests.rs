use crate::utils::edge_key::{EdgeKeyError, decode_edge_key};
use base64::{Engine as _, engine::general_purpose};
use serde_json::json;

#[test]
fn decode_valid_edge_key() {
    let edge_key_b64 = "eyJzZXJ2ZXJVcmwiOiJodHRwOi8vbG9jYWxob3N0Ojg4ODciLCJhZ2VudElkIjoiNjI1MDQzY2YtN2MwMC00M2M4LWJjYzktZDM1MTk5ODk2ZGNkIiwibWFzdGVyS2V5QjY0IjoiQlhWM1hvbEM2NTZTVjdkTmdjV1BHUWxrKytycExJNmxHRGk3Q1BCNWllbz0ifQ==";
    let decoded = decode_edge_key(edge_key_b64).unwrap();

    assert_eq!(decoded.server_url, "http://localhost:8887");
    assert_eq!(decoded.agent_id, "625043cf-7c00-43c8-bcc9-d35199896dcd");
    assert_eq!(
        decoded.master_key_b64,
        "BXV3XolC656SV7dNgcWPGQlk++rpLI6lGDi7CPB5ieo="
    );
}

#[test]
fn decode_edge_key_missing_field() {
    let incomplete_json = json!({
        "serverUrl": "http://localhost:8887",
        "agentId": "123"
        // masterKeyB64 is missing
    })
    .to_string();

    let b64 = general_purpose::URL_SAFE.encode(incomplete_json);
    let result = decode_edge_key(&b64);

    match result {
        Err(EdgeKeyError::InvalidKey) => {}
        _ => panic!("Expected InvalidKey error"),
    }
}

#[test]
fn decode_edge_key_invalid_base64() {
    let invalid_b64 = "!!!notbase64!!!";
    let result = decode_edge_key(invalid_b64);

    match result {
        Err(EdgeKeyError::Base64Error(_)) => {}
        _ => panic!("Expected Base64Error"),
    }
}

#[test]
fn decode_edge_key_invalid_json() {
    let invalid_json_b64 = general_purpose::URL_SAFE.encode("not a json string");
    let result = decode_edge_key(&invalid_json_b64);

    match result {
        Err(EdgeKeyError::JsonError(_)) => {}
        _ => panic!("Expected JsonError"),
    }
}

const ROOT: [u8; 32] = [1u8; 32];
const AGENT: &str = "00000000-0000-4000-8000-000000000001";
const GID: &str = "11111111-1111-4111-8111-111111111111";

fn b64(bytes: &[u8]) -> String {
    general_purpose::STANDARD.encode(bytes)
}

#[test]
fn derivations_match_the_dashboard_vectors() {
    use crate::domain::files::restic::password::derive_password;
    use crate::services::storage::providers::local::local_storage_password;
    use crate::utils::edge_key::hkdf_sha256_32;

    let agent_key = hkdf_sha256_32(&ROOT, format!("portabase/agent-key/v1:{AGENT}:1").as_bytes());
    assert_eq!(b64(&agent_key), "MucuqpGgIl+FsiA/qWK2m+vU6lhpJJ7gBgDiy5hiDYg=");
    let backup_root = hkdf_sha256_32(&ROOT, b"portabase/backup-root/v1");
    assert_eq!(b64(&backup_root), "77OqcP7KerIHqCPEyPHx5kxvvP0Zh1E8EHAQ8TyNu2w=");
    let database_key = hkdf_sha256_32(&backup_root, format!("portabase/backup-key/v1:{GID}").as_bytes());
    assert_eq!(b64(&database_key), "GcFaXhnGO972sfnabLSuwI16//7hU636idRrbCvlgA0=");
    assert_eq!(
        derive_password(&b64(&database_key), GID).unwrap(),
        "eb7a6c8cf154943774aff5fd18088e6f5f063a415495f80f65cc2dc8517ddf64"
    );
    assert_eq!(
        local_storage_password(&b64(&agent_key)).unwrap(),
        "f891241a8bee87107784ce1ff07f04973c2c77f9458349ba8da1f517965cd8af"
    );
}

fn context_with_edge_key(edge_key_b64: &str) -> crate::core::context::Context {
    crate::core::context::Context {
        edge_key: crate::utils::edge_key::EdgeKey {
            server_url: String::new(),
            agent_id: AGENT.to_string(),
            master_key_b64: edge_key_b64.to_string(),
        },
        api: crate::services::api::ApiClient::new(String::new()),
        backup_keys: Default::default(),
    }
}

#[test]
fn encryption_key_falls_back_to_the_edge_key_without_backup_keys() {
    let ctx = context_with_edge_key("ZWRnZQ==");
    let key = ctx.encryption_key_for(GID);
    assert_eq!(key.key_b64, "ZWRnZQ==");
    assert_eq!(key.kid, None);
    assert!(ctx.backup_keys_for(GID).is_none());
}

#[test]
fn encryption_key_uses_the_database_backup_key_when_known() {
    use crate::utils::edge_key::BackupKeys;
    let ctx = context_with_edge_key("ZWRnZQ==");
    ctx.backup_keys.write().unwrap().insert(
        GID.to_string(),
        BackupKeys { backup_key_b64: "ZGI=".to_string(), restic_fallback: vec!["aa".to_string()] },
    );
    let key = ctx.encryption_key_for(GID);
    assert_eq!(key.key_b64, "ZGI=");
    assert_eq!(key.kid.as_deref(), Some(format!("db:{GID}").as_str()));
    assert_eq!(ctx.encryption_key_for("other").kid, None);
    assert_eq!(ctx.backup_keys_for(GID).unwrap().restic_fallback, vec!["aa".to_string()]);
}

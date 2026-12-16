use anyhow::Result;
use base64::{Engine as _, engine::general_purpose};
use futures::StreamExt;
use serde_json::Value;
use tempfile::tempdir;
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::utils::file::{
    decrypt_file_stream_gcm, encrypt_file_stream_gcm, full_extension, full_file_name,
    full_file_path,
};

#[test]
fn full_extension_returns_everything_after_first_dot() {
    assert_eq!(
        full_extension(std::path::Path::new("archive.tar.gz")),
        ".tar.gz"
    );
    assert_eq!(full_extension(std::path::Path::new("README")), "");
}

#[test]
fn full_file_name_matches_expected_suffix() {
    let unencrypted = full_file_name(false);
    let encrypted = full_file_name(true);

    assert!(unencrypted.ends_with(".tar.gz"));
    assert!(encrypted.ends_with(".tar.gz.enc"));
}

#[test]
fn full_file_path_uses_default_or_configured_folder_name() {
    let file_name = "backup.tar.gz".to_string();

    let default_path = full_file_path(&file_name, None, None);
    assert!(default_path.starts_with("backups/"));
    assert!(default_path.ends_with("/backup.tar.gz"));

    let configured_path = full_file_path(&file_name, Some("/portabase/"), None);
    assert!(configured_path.starts_with("portabase/"));
    assert!(configured_path.ends_with("/backup.tar.gz"));
}

#[test]
fn full_file_path_inserts_a_valid_prefix_before_the_date() {
    let path = full_file_path(&"f.tar.gz".to_string(), Some("backups"), Some("acme-prod/orders-1a2b3c4d"));
    let segments: Vec<&str> = path.split('/').collect();
    assert_eq!(segments.len(), 5);
    assert_eq!(segments[..3], ["backups", "acme-prod", "orders-1a2b3c4d"]);
    assert_eq!(segments[3].len(), "2026-12-16".len());
    assert_eq!(segments[4], "f.tar.gz");
}

#[test]
fn full_file_path_ignores_an_invalid_prefix() {
    for prefix in ["", "acme", "acme/orders/extra", "../orders", "acme/..", "/acme/orders", "acme/orders/", "Acme/orders", "acme/or ders", "acme//orders"] {
        let path = full_file_path(&"f.tar.gz".to_string(), None, Some(prefix));
        assert_eq!(path.split('/').count(), 3, "prefix {prefix:?} must be ignored");
        assert!(path.starts_with("backups/"));
    }
}

#[tokio::test]
async fn encrypt_and_decrypt_round_trip_restores_original_bytes() -> Result<()> {
    let tmp = tempdir()?;
    let input_path = tmp.path().join("plain.txt");
    let encrypted_path = tmp.path().join("cipher.bin");
    let decrypted_path = tmp.path().join("plain.out.txt");
    let original = b"encryption round-trip payload";

    fs::write(&input_path, original).await?;

    let key = general_purpose::STANDARD.encode([7u8; 32]);
    let mut encrypted_stream = encrypt_file_stream_gcm(input_path.clone(), crate::utils::edge_key::EncryptionKey { key_b64: key.clone(), kid: None }).await?;
    let mut encrypted_file = fs::File::create(&encrypted_path).await?;

    while let Some(chunk) = encrypted_stream.next().await {
        encrypted_file.write_all(&chunk?).await?;
    }

    decrypt_file_stream_gcm(encrypted_path, decrypted_path.clone(), key).await?;

    let decrypted = fs::read(decrypted_path).await?;
    assert_eq!(decrypted, original);

    Ok(())
}

#[tokio::test]
async fn encrypt_stream_starts_with_json_header_line() -> Result<()> {
    let tmp = tempdir()?;
    let input_path = tmp.path().join("plain.txt");
    fs::write(&input_path, b"header test").await?;

    let key = general_purpose::STANDARD.encode([9u8; 32]);
    let mut encrypted_stream = encrypt_file_stream_gcm(input_path, crate::utils::edge_key::EncryptionKey { key_b64: key, kid: None }).await?;
    let first_chunk = encrypted_stream.next().await.unwrap()?;

    let header_end = first_chunk
        .iter()
        .position(|byte| *byte == b'\n')
        .expect("missing header newline");
    let header: Value = serde_json::from_slice(&first_chunk[..header_end])?;

    assert_eq!(header["version"], 1);
    assert_eq!(header["cipher"], "AES-256-GCM");
    assert_eq!(header["chunk_size"], 16 * 1024 * 1024);

    Ok(())
}

use crate::utils::file::decrypt_json_gcm;

const VECTOR_KEY_B64: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
const VECTOR_ENVELOPE_B64: &str = "AQIDBAUGBwgJCgsM4AfK9w7I2A7UDzMvpJaScfnUYAGDZgPWT5Chrp1pdzMPPQVpNjb6ZEiFea9YdWVFv1UEo9RGmmf+zYUv4I3gE4SU/SBrMwkCHEpJGJOzJtK3tSpJmzLVX3+7EeUNwp4qjZheL8p0pe1x6dRUtx3JmLjz1W/RhWd6zuReDItv6+0jg4CaPOHvFXBreaGNCTRslxbImD+lFBoEOvw8lsbH";
const VECTOR_PLAINTEXT: &str = "[{\"id\":\"11111111-1111-1111-1111-111111111111\",\"config\":{\"bucket\":\"my-bucket\",\"accessKeyId\":\"AKIA\",\"secretAccessKey\":\"s3cr3t\"},\"provider\":\"s3\"}]";

#[test]
fn decrypt_json_gcm_decrypts_node_vector() {
    let plaintext = decrypt_json_gcm(VECTOR_ENVELOPE_B64, VECTOR_KEY_B64).unwrap();
    assert_eq!(String::from_utf8(plaintext).unwrap(), VECTOR_PLAINTEXT);
}

#[test]
fn decrypt_json_gcm_rejects_wrong_key() {
    let wrong_key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    assert!(decrypt_json_gcm(VECTOR_ENVELOPE_B64, wrong_key).is_err());
}

#[test]
fn decrypt_json_gcm_rejects_short_input() {
    // 8 bytes base64 -> shorter than nonce(12)+tag(16)
    assert!(decrypt_json_gcm("AAAAAAAAAAA=", VECTOR_KEY_B64).is_err());
}

#[tokio::test]
async fn encrypt_stream_header_carries_the_key_id() -> Result<()> {
    use crate::utils::edge_key::EncryptionKey;
    let tmp = tempdir()?;
    let input_path = tmp.path().join("plain.txt");
    let encrypted_path = tmp.path().join("plain.txt.enc");
    let decrypted_path = tmp.path().join("decrypted.txt");
    fs::write(&input_path, b"kid test").await?;

    let key = EncryptionKey { key_b64: general_purpose::STANDARD.encode([5u8; 32]), kid: Some("db:G".to_string()) };
    let mut encrypted_stream = encrypt_file_stream_gcm(input_path, key.clone()).await?;
    let mut encrypted = Vec::new();
    while let Some(chunk) = encrypted_stream.next().await {
        encrypted.extend_from_slice(&chunk?);
    }
    let header_end = encrypted.iter().position(|byte| *byte == b'\n').unwrap();
    let header: Value = serde_json::from_slice(&encrypted[..header_end])?;
    assert_eq!(header["kid"], "db:G");

    fs::write(&encrypted_path, &encrypted).await?;
    decrypt_file_stream_gcm(encrypted_path, decrypted_path.clone(), key.key_b64).await?;
    assert_eq!(fs::read(decrypted_path).await?, b"kid test");
    Ok(())
}

#[tokio::test]
async fn encrypt_stream_header_without_key_id_keeps_the_legacy_prefix() -> Result<()> {
    use crate::utils::edge_key::EncryptionKey;
    let tmp = tempdir()?;
    let input_path = tmp.path().join("plain.txt");
    fs::write(&input_path, b"legacy").await?;

    let key = EncryptionKey { key_b64: general_purpose::STANDARD.encode([5u8; 32]), kid: None };
    let mut encrypted_stream = encrypt_file_stream_gcm(input_path, key).await?;
    let first_chunk = encrypted_stream.next().await.unwrap()?;
    let header_end = first_chunk.iter().position(|byte| *byte == b'\n').unwrap();
    let header = std::str::from_utf8(&first_chunk[..header_end])?;
    assert!(header.starts_with(r#"{"version":1,"cipher":"AES-256-GCM","chunk_size":"#));
    assert!(!header.contains("kid"));
    Ok(())
}

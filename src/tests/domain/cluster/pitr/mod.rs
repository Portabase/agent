use crate::utils::edge_key::EncryptionKey;
use crate::utils::file::encrypt_file_stream_gcm;
use base64::Engine;
use futures::StreamExt;
use std::path::PathBuf;

const SECRET: &str = "secret-signature";

fn master_key() -> String {
    base64::engine::general_purpose::STANDARD.encode([7u8; 32])
}

async fn encrypted_bytes(file: PathBuf, key_b64: String) -> Vec<u8> {
    encrypt_file_stream_gcm(file, EncryptionKey { key_b64, kid: None })
        .await
        .unwrap()
        .map(|chunk| chunk.unwrap().to_vec())
        .collect::<Vec<_>>()
        .await
        .concat()
}

mod containers;
mod unit;

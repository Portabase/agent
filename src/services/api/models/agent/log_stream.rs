#![allow(dead_code)]

use crate::utils::deserializer::string_or_number_to_string;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStreamAction {
    Stream,
    Stop,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LogCursor {
    pub position: String,
    pub lineage: String,
    #[serde(default, rename = "coveredUntil")]
    pub covered_until: Option<DateTime<Utc>>,
    #[serde(default, rename = "tailHash")]
    pub tail_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogStreamInfo {
    pub action: LogStreamAction,
    #[serde(default)]
    pub cursor: Option<LogCursor>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RestoreLogs {
    #[serde(rename = "restorationId")]
    pub restoration_id: String,
    pub count: u64,
    #[serde(default, rename = "targetAt")]
    pub target_at: Option<DateTime<Utc>>,
    #[serde(default, rename = "encryptionRequired")]
    pub encryption_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStreamState {
    Starting,
    Streaming,
    Stalled,
    Broken,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LogGap {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogStreamReport {
    pub state: LogStreamState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<LogGap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<SourceHealth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceHealth {
    #[serde(rename = "checkedAt")]
    pub checked_at: DateTime<Utc>,
    #[serde(rename = "pendingCommits")]
    pub pending_commits: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotHealth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotHealth {
    #[serde(rename = "walStatus")]
    pub wal_status: Option<String>,
    #[serde(rename = "safeWalSize")]
    pub safe_wal_size: Option<i64>,
    #[serde(rename = "keepLimit")]
    pub keep_limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogArchiveDeclare {
    #[serde(rename = "generatedId")]
    pub generated_id: String,
    pub lineage: String,
    #[serde(rename = "startPosition")]
    pub start_position: String,
    #[serde(rename = "endPosition")]
    pub end_position: String,
    #[serde(rename = "coveredUntil")]
    pub covered_until: DateTime<Utc>,
    #[serde(rename = "lastCommitAt")]
    pub last_commit_at: Option<DateTime<Utc>>,
    pub gap: bool,
    #[serde(rename = "tailHash")]
    pub tail_hash: String,
    pub meta: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogArchiveCopyRef {
    #[serde(rename = "storageChannelId")]
    pub storage_channel_id: String,
    #[serde(rename = "copyId")]
    pub copy_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogArchiveDeclared {
    #[serde(rename = "archiveId")]
    pub archive_id: String,
    pub copies: Vec<LogArchiveCopyRef>,
}

#[derive(Debug, Clone)]
pub enum DeclareOutcome {
    Declared(LogArchiveDeclared),
    Conflict(Option<LogCursor>),
}

#[derive(Debug, Clone, Serialize)]
pub struct LogArchiveCopyUpdate {
    #[serde(rename = "generatedId")]
    pub generated_id: String,
    #[serde(rename = "copyId")]
    pub copy_id: String,
    pub status: String,
    pub path: String,
    pub size: u64,
    #[serde(rename = "encryptionKey", skip_serializing_if = "Option::is_none")]
    pub encryption_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogArchiveFinish {
    #[serde(rename = "generatedId")]
    pub generated_id: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogArchiveFinished {
    pub accepted: bool,
    #[serde(default)]
    pub cursor: Option<LogCursor>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RestoreLogFile {
    pub url: String,
    #[serde(default, deserialize_with = "string_or_number_to_string")]
    pub size: Option<String>,
    #[serde(default, rename = "keyCiphertext")]
    pub key_ciphertext: Option<String>,
    #[serde(rename = "startPosition")]
    pub start_position: String,
    #[serde(rename = "endPosition")]
    pub end_position: String,
    #[serde(skip)]
    pub key_b64: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RestoreLogPage {
    pub files: Vec<RestoreLogFile>,
}

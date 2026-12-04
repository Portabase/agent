use super::logger::JobLogEntry;
use super::models::{BackupResult, UploadResult};
use super::service::BackupService;
use crate::services::api::ApiError;
use crate::services::api::endpoints::agent::backup::PhysicalOutcome;
use crate::services::api::models::agent::backup::BackupResponse;
use anyhow::Result;
use tracing::error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Success,
    Failed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Success => "success",
            JobStatus::Failed => "failed",
        }
    }
}

pub fn job_status(upload_results: &[UploadResult]) -> JobStatus {
    if upload_results.iter().any(|r| r.success) {
        JobStatus::Success
    } else {
        JobStatus::Failed
    }
}

impl BackupService {
    pub async fn send_result(
        &self,
        result: BackupResult,
        upload_results: Vec<UploadResult>,
        backup_id: &String,
        logs: Vec<JobLogEntry>,
        duration_ms: f64,
        physical: Option<&PhysicalOutcome>,
    ) -> Result<Option<BackupResponse>, ApiError> {
        let status = job_status(&upload_results).as_str();

        let sizes: Vec<u64> = upload_results.iter().filter_map(|r| r.total_size).collect();
        let file_size = (!sizes.is_empty()).then(|| sizes.iter().sum::<u64>() / sizes.len() as u64);

        self.ctx
            .api
            .backup_update(
                self.ctx.edge_key.agent_id.clone(),
                backup_id,
                status,
                file_size,
                &result.generated_id,
                logs,
                duration_ms,
                physical,
            )
            .await
            .map_err(|e| {
                error!(
                    "backup_update failed (generated_id={}, backup_id={}): {}",
                    result.generated_id, backup_id, e
                );
                e.into()
            })
    }
}

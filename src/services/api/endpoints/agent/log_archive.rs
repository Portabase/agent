use crate::services::api::models::agent::log_stream::{
    DeclareOutcome, LogArchiveCopyUpdate, LogArchiveDeclare, LogArchiveDeclared, LogArchiveFinish,
    LogArchiveFinished, LogCursor, RestoreLogPage,
};
use crate::services::api::{ApiClient, ApiError};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

#[derive(Deserialize)]
struct ConflictBody {
    cursor: Option<LogCursor>,
}

impl ApiClient {
    pub async fn log_archive_declare(
        &self,
        agent_id: &str,
        body: &LogArchiveDeclare,
    ) -> Result<DeclareOutcome, ApiError> {
        let path = format!("/agent/{agent_id}/log-archive");
        match self.request_with_body::<LogArchiveDeclared, _>(Method::POST, &path, body).await {
            Ok(Some(declared)) => Ok(DeclareOutcome::Declared(declared)),
            Ok(None) => Err(ApiError::UnexpectedResponse),
            Err(ApiError::HttpResponse { status, body }) if status == StatusCode::CONFLICT => {
                let cursor = serde_json::from_str::<ConflictBody>(&body)
                    .ok()
                    .and_then(|conflict| conflict.cursor);
                Ok(DeclareOutcome::Conflict(cursor))
            }
            Err(error) => Err(error),
        }
    }

    pub async fn log_archive_copy(
        &self,
        agent_id: &str,
        archive_id: &str,
        body: &LogArchiveCopyUpdate,
    ) -> Result<(), ApiError> {
        let path = format!("/agent/{agent_id}/log-archive/{archive_id}/storage");
        self.request_with_body::<serde_json::Value, _>(Method::PATCH, &path, body)
            .await?;
        Ok(())
    }

    pub async fn log_archive_finish(
        &self,
        agent_id: &str,
        archive_id: &str,
        body: &LogArchiveFinish,
    ) -> Result<LogArchiveFinished, ApiError> {
        let path = format!("/agent/{agent_id}/log-archive/{archive_id}");
        self.request_with_body(Method::PATCH, &path, body)
            .await?
            .ok_or(ApiError::UnexpectedResponse)
    }

    pub async fn restore_log_page(
        &self,
        agent_id: &str,
        restoration_id: &str,
        offset: u64,
        limit: u64,
    ) -> Result<RestoreLogPage, ApiError> {
        let path = format!(
            "/agent/{agent_id}/restore/{restoration_id}/log-archives?offset={offset}&limit={limit}"
        );
        self.request(Method::GET, &path)
            .await?
            .ok_or(ApiError::UnexpectedResponse)
    }
}

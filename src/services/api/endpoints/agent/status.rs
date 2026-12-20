use crate::services::api::models::agent;
use crate::services::api::{ApiClient, ApiError};
use agent::log_stream::LogStreamReport;
use agent::status::PingResult;
use anyhow::Result;
use reqwest::Method;
use serde::Serialize;

#[derive(Serialize)]
pub struct DatabasePayload<'a> {
    pub name: &'a str,
    pub dbms: &'a str,
    #[serde(rename = "generatedId")]
    pub generated_id: &'a str,
    #[serde(rename = "pingStatus")]
    pub ping_status: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pitr: Option<bool>,
    #[serde(rename = "logStream", skip_serializing_if = "Option::is_none")]
    pub log_stream: Option<LogStreamReport>,
}

#[derive(Serialize)]
pub struct StatusRequest<'a> {
    pub version: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<&'a str>,
    pub databases: Vec<DatabasePayload<'a>>,
}

impl ApiClient {
    pub async fn agent_status<'a>(
        &self,
        agent_id: impl Into<String>,
        version: &'a str,
        timezone: Option<&'a str>,
        databases: Vec<DatabasePayload<'a>>,
    ) -> Result<Option<PingResult>, ApiError> {
        let body = StatusRequest {
            version,
            timezone,
            databases,
        };

        let agent_id = agent_id.into();
        let path = format!("/agent/{}/status", agent_id);

        self.request_with_body(Method::POST, path.as_str(), &body)
            .await
    }
}

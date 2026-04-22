//! HTTP client for Jira Server REST API v2.
//!
//! Handles authentication, request construction, and response parsing.
//! No caching logic — that lives in `cache.rs`.

use reqwest::Client;
use serde_json::Value;

use crate::error::JiraError;

/// HTTP client for a Jira Server instance.
pub struct JiraClient {
    client: Client,
    base_url: String,
}

impl JiraClient {
    /// Create a new client for the given Jira instance.
    pub fn new(base_url: &str, pat: &str) -> Result<Self, JiraError> {
        use reqwest::header::{self, HeaderMap, HeaderValue};

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {pat}")).map_err(|e| {
                JiraError::Config(format!("invalid PAT: {e}"))
            })?,
        );
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));

        let client = Client::builder()
            .default_headers(headers)
            .timeout(std::time::Duration::from_secs(30))
            .build()?;

        let base_url = base_url.trim_end_matches('/').to_string();

        Ok(Self { client, base_url })
    }

    /// Generic GET request, returns parsed JSON.
    async fn get(&self, path: &str) -> Result<Value, JiraError> {
        let url = format!("{}{}", self.base_url, path);
        tracing::debug!(url = %url, "GET");

        let resp = self.client.get(&url).send().await?;
        let status = resp.status();

        if status.as_u16() == 429 {
            let retry = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok());
            return Err(JiraError::RateLimited { retry_after: retry });
        }

        if !status.is_success() {
            let code = status.as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(JiraError::ApiError {
                status: code,
                message: body,
            });
        }

        Ok(resp.json().await?)
    }

    /// Search issues with JQL.
    pub async fn search(
        &self,
        jql: &str,
        start_at: u32,
        max_results: u32,
    ) -> Result<Value, JiraError> {
        // URL-encode JQL manually (percent-encode non-ASCII and special chars)
        let encoded: String = jql
            .bytes()
            .flat_map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    vec![b as char]
                }
                b' ' => vec!['+'],
                _ => format!("%{:02X}", b).chars().collect(),
            })
            .collect();
        self.get(&format!(
            "/rest/api/2/search?jql={encoded}&startAt={start_at}&maxResults={max_results}"
        ))
        .await
    }

    /// Search issues with JQL, requesting only specific fields.
    pub async fn search_with_fields(
        &self,
        jql: &str,
        start_at: u32,
        max_results: u32,
        fields: &str,
    ) -> Result<Value, JiraError> {
        let encoded: String = jql
            .bytes()
            .flat_map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    vec![b as char]
                }
                b' ' => vec!['+'],
                _ => format!("%{:02X}", b).chars().collect(),
            })
            .collect();
        let encoded_fields: String = fields
            .bytes()
            .flat_map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b',' => {
                    vec![b as char]
                }
                _ => format!("%{:02X}", b).chars().collect(),
            })
            .collect();
        self.get(&format!(
            "/rest/api/2/search?jql={encoded}&startAt={start_at}&maxResults={max_results}&fields={encoded_fields}"
        ))
        .await
    }

    /// Get a saved filter by ID. Returns the filter object including its JQL.
    pub async fn get_filter(&self, filter_id: u32) -> Result<Value, JiraError> {
        self.get(&format!("/rest/api/2/filter/{filter_id}")).await
    }

    /// Get a single issue by key.
    pub async fn get_issue(&self, key: &str) -> Result<Value, JiraError> {
        self.get(&format!("/rest/api/2/issue/{key}")).await
    }

    /// Get comments on an issue.
    pub async fn get_comments(&self, key: &str) -> Result<Value, JiraError> {
        self.get(&format!("/rest/api/2/issue/{key}/comment")).await
    }

    /// List all visible projects.
    pub async fn list_projects(&self) -> Result<Value, JiraError> {
        self.get("/rest/api/2/project").await
    }

    /// Get a single project by key.
    pub async fn get_project(&self, key: &str) -> Result<Value, JiraError> {
        self.get(&format!("/rest/api/2/project/{key}")).await
    }
}

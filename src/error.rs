//! Unified error types for rmjira.

use std::fmt;

/// Everything that can go wrong in rmjira.
#[derive(Debug)]
pub enum JiraError {
    /// Configuration error (missing URL, PAT, etc.)
    Config(String),
    /// HTTP request failed
    Http(reqwest::Error),
    /// Jira returned non-2xx status
    ApiError { status: u16, message: String },
    /// Rate limited (429)
    RateLimited { retry_after: Option<u64> },
    /// JSON parsing failed
    Parse(String),
    /// Cache database error
    Cache(String),
}

impl fmt::Display for JiraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::ApiError { status, message } => {
                write!(f, "Jira API error ({status}): {message}")
            }
            Self::RateLimited { retry_after } => {
                write!(f, "rate limited")?;
                if let Some(secs) = retry_after {
                    write!(f, " (retry after {secs}s)")?;
                }
                Ok(())
            }
            Self::Parse(msg) => write!(f, "parse error: {msg}"),
            Self::Cache(msg) => write!(f, "cache error: {msg}"),
        }
    }
}

impl std::error::Error for JiraError {}

impl From<reqwest::Error> for JiraError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

impl From<serde_json::Error> for JiraError {
    fn from(e: serde_json::Error) -> Self {
        Self::Parse(e.to_string())
    }
}

impl From<rusqlite::Error> for JiraError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Cache(e.to_string())
    }
}

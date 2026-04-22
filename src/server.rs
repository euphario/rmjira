//! MCP server exposing Jira operations as read-only tools.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Parameters;
use rmcp::model::{CallToolResult, Content, ErrorCode, ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::cache::CachedJira;
use crate::datastore::DataStore;
use crate::error::JiraError;
use crate::format;

// ---------------------------------------------------------------------------
// Helper: deserialize u32 from either a number or a string
// ---------------------------------------------------------------------------

fn deserialize_u32_lenient<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;

    struct U32Visitor;
    impl<'de> de::Visitor<'de> for U32Visitor {
        type Value = Option<u32>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a u32 or a string containing a u32")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v as u32))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as u32))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            v.parse::<u32>().map(Some).map_err(de::Error::custom)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(U32Visitor)
        }
    }

    deserializer.deserialize_any(U32Visitor)
}

// ---------------------------------------------------------------------------
// Request parameter structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchIssuesRequest {
    /// JQL query string (e.g. "project = PROJ AND status = Open").
    pub jql: String,
    /// Starting index for pagination (default: 0).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub start_at: Option<u32>,
    /// Maximum results to return (default: 20, max: 50).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub max_results: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadIssueRequest {
    /// Jira issue key (e.g. "PROJ-123").
    pub key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadCommentsRequest {
    /// Jira issue key (e.g. "PROJ-123").
    pub key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadProjectRequest {
    /// Jira project key (e.g. "PROJ").
    pub key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CacheRefreshRequest {
    /// Issue key to refresh (e.g. "PROJ-123"). If omitted, clears entire cache.
    pub key: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryIssuesRequest {
    /// Filter by status name (e.g. "In Progress"). If omitted, returns all.
    pub status: Option<String>,
    /// Filter by component name (e.g. "tmm"). If omitted, returns all.
    pub component: Option<String>,
    /// Maximum results (default: 50).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IssueChangelogRequest {
    /// Start date (YYYY-MM-DD).
    pub since: String,
    /// End date (YYYY-MM-DD). If omitted, returns through today.
    pub until: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IssueHistoryRequest {
    /// Jira issue key (e.g. "PROJ-123").
    pub key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchByFilterRequest {
    /// Jira saved filter ID (numeric). The filter's JQL will be fetched and executed.
    #[serde(deserialize_with = "deserialize_u32_lenient")]
    pub filter_id: Option<u32>,
    /// Starting index for pagination (default: 0).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub start_at: Option<u32>,
    /// Maximum results to return (default: 20, max: 50).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub max_results: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchLiveRequest {
    /// JQL query string. Hits the Jira API directly, bypassing cache and local datastore.
    pub jql: String,
    /// Starting index for pagination (default: 0).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub start_at: Option<u32>,
    /// Maximum results to return (default: 20, max: 50).
    #[serde(default, deserialize_with = "deserialize_u32_lenient")]
    pub max_results: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RawQueryRequest {
    /// SQL SELECT query against the datastore. Tables: 'issues', 'issue_history'. Use json_extract(data, '$.key') or json_extract(data, '$.fields.summary') etc.
    pub sql: String,
}

// ---------------------------------------------------------------------------
// MCP Server
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RmjiraServer {
    jira: Arc<CachedJira>,
    ds: Arc<Mutex<DataStore>>,
    default_project: Option<String>,
    tool_router: ToolRouter<Self>,
}

impl RmjiraServer {
    pub fn new(jira: CachedJira, ds: DataStore, default_project: Option<String>) -> Self {
        Self {
            jira: Arc::new(jira),
            ds: Arc::new(Mutex::new(ds)),
            default_project,
            tool_router: Self::tool_router(),
        }
    }

    /// Prepend project filter to JQL if default project(s) set
    /// and the query doesn't already mention "project".
    fn scoped_jql(&self, jql: &str) -> String {
        if let Some(ref proj) = self.default_project {
            if !jql.to_lowercase().contains("project") {
                let projects: Vec<&str> = proj.split(',').map(|s| s.trim()).collect();
                if projects.len() == 1 {
                    return format!("project = {} AND {}", projects[0], jql);
                } else {
                    let list = projects.join(", ");
                    return format!("project IN ({}) AND {}", list, jql);
                }
            }
        }
        jql.to_string()
    }
}

impl std::fmt::Debug for RmjiraServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RmjiraServer").finish()
    }
}

#[tool_router]
impl RmjiraServer {
    #[tool(description = "Search Jira issues using JQL. Returns key, summary, status, and assignee for matching issues.")]
    async fn search_issues(
        &self,
        Parameters(req): Parameters<SearchIssuesRequest>,
    ) -> Result<CallToolResult, McpError> {
        let start = req.start_at.unwrap_or(0);
        let max = req.max_results.unwrap_or(20).min(50);
        let jql = self.scoped_jql(&req.jql);
        let fields = "summary,status,priority,assignee,reporter,issuetype,labels,components,fixVersions,created,updated";
        let data = self.jira.search_with_fields(&jql, start, max, fields).await.map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_search_results(&data),
        )]))
    }

    #[tool(description = "Read full details of a Jira issue by its key (e.g. PROJ-123). Shows summary, status, priority, assignee, labels, components, fix versions, and description.")]
    async fn read_issue(
        &self,
        Parameters(req): Parameters<ReadIssueRequest>,
    ) -> Result<CallToolResult, McpError> {
        let data = self.jira.get_issue(&req.key).await.map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_issue(&data),
        )]))
    }

    #[tool(description = "Read all comments on a Jira issue.")]
    async fn read_comments(
        &self,
        Parameters(req): Parameters<ReadCommentsRequest>,
    ) -> Result<CallToolResult, McpError> {
        let data = self
            .jira
            .get_comments(&req.key)
            .await
            .map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_comments(&data, &req.key),
        )]))
    }

    #[tool(description = "List all Jira projects visible to your account.")]
    async fn list_projects(&self) -> Result<CallToolResult, McpError> {
        let data = self.jira.list_projects().await.map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_projects(&data),
        )]))
    }

    #[tool(description = "Read details of a specific Jira project by its key.")]
    async fn read_project(
        &self,
        Parameters(req): Parameters<ReadProjectRequest>,
    ) -> Result<CallToolResult, McpError> {
        let data = self.jira.get_project(&req.key).await.map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_project(&data),
        )]))
    }

    #[tool(description = "Search Jira issues using a saved filter ID. Fetches the filter's JQL from Jira, then executes the search.")]
    async fn search_by_filter(
        &self,
        Parameters(req): Parameters<SearchByFilterRequest>,
    ) -> Result<CallToolResult, McpError> {
        let filter_id = req.filter_id.ok_or_else(|| McpError {
            code: ErrorCode(-32602),
            message: "filter_id is required".into(),
            data: None,
        })?;
        let filter = self.jira.get_filter(filter_id).await.map_err(jira_err)?;
        let jql = filter["jql"].as_str().ok_or_else(|| McpError {
            code: ErrorCode(-32002),
            message: format!("Filter {filter_id} has no JQL field").into(),
            data: None,
        })?;
        let start = req.start_at.unwrap_or(0);
        let max = req.max_results.unwrap_or(20).min(50);
        let fields = "summary,status,priority,assignee,reporter,issuetype,labels,components,fixVersions,created,updated";
        let data = self.jira.search_with_fields(jql, start, max, fields).await.map_err(jira_err)?;
        let filter_name = filter["name"].as_str().unwrap_or("unknown");
        let header = format!("Filter: {} ({})\nJQL: {}\n\n", filter_name, filter_id, jql);
        Ok(CallToolResult::success(vec![Content::text(
            format!("{}{}", header, format::format_search_results(&data)),
        )]))
    }

    #[tool(description = "Search Jira issues using JQL, bypassing the local cache entirely. Always hits the Jira API for fresh results.")]
    async fn search_issues_live(
        &self,
        Parameters(req): Parameters<SearchLiveRequest>,
    ) -> Result<CallToolResult, McpError> {
        let start = req.start_at.unwrap_or(0);
        let max = req.max_results.unwrap_or(20).min(50);
        let jql = self.scoped_jql(&req.jql);
        let fields = "summary,status,priority,assignee,reporter,issuetype,labels,components,fixVersions,created,updated";
        let data = self.jira.search_live(&jql, start, max, fields).await.map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_search_results(&data),
        )]))
    }

    // -----------------------------------------------------------------------
    // Datastore tools (query local data, no API calls)
    // -----------------------------------------------------------------------

    #[tool(description = "Count issues by status from the local datastore. Requires prior sync. Zero API calls.")]
    async fn issue_status_counts(&self) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let counts = ds.count_by_status().map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_status_counts(&counts),
        )]))
    }

    #[tool(description = "Query issues from local datastore, optionally filtered by status and/or component. Zero API calls. Requires prior sync.")]
    async fn query_issues(
        &self,
        Parameters(req): Parameters<QueryIssuesRequest>,
    ) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let limit = req.limit.unwrap_or(50);
        let issues = ds
            .query_issues(req.status.as_deref(), req.component.as_deref(), limit)
            .map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_issue_rows(&issues),
        )]))
    }

    #[tool(description = "Show what issues changed since a given date (YYYY-MM-DD). Reads from local history, zero API calls.")]
    async fn issue_changelog(
        &self,
        Parameters(req): Parameters<IssueChangelogRequest>,
    ) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let entries = ds.changelog(&req.since, req.until.as_deref()).map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_changelog(&entries),
        )]))
    }

    #[tool(description = "Show all historical snapshots for a specific Jira issue. Tracks status changes over time.")]
    async fn issue_history(
        &self,
        Parameters(req): Parameters<IssueHistoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let entries = ds.issue_history(&req.key).map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_issue_history(&req.key, &entries),
        )]))
    }

    #[tool(description = "Show datastore sync status: total issues, history entries, last sync date.")]
    async fn sync_status(&self) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let status = ds.sync_status().map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_sync_status(&status),
        )]))
    }

    #[tool(description = "Run a raw SQL query against the local issues datastore. Read-only (SELECT only). Tables: 'issues' and 'issue_history'. Use json_extract(data, '$.key') or json_extract(data, '$.fields.summary') for JSON fields. Zero API calls.")]
    async fn raw_query(
        &self,
        Parameters(req): Parameters<RawQueryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let ds = self.ds.lock().unwrap();
        let result = ds.raw_query(&req.sql).map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(result)]))
    }

    // -----------------------------------------------------------------------
    // Cache tools
    // -----------------------------------------------------------------------

    #[tool(description = "Show cache statistics: number of entries, freshness, and database size.")]
    async fn cache_status(&self) -> Result<CallToolResult, McpError> {
        let stats = self.jira.cache_stats().map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(
            format::format_cache_stats(&stats),
        )]))
    }

    #[tool(description = "Invalidate cached data. Provide an issue key to clear that issue and its comments, or omit to clear the entire cache. Next request will fetch fresh data from Jira.")]
    async fn cache_refresh(
        &self,
        Parameters(req): Parameters<CacheRefreshRequest>,
    ) -> Result<CallToolResult, McpError> {
        let msg = self
            .jira
            .cache_invalidate(req.key.as_deref())
            .map_err(jira_err)?;
        Ok(CallToolResult::success(vec![Content::text(msg)]))
    }
}

#[tool_handler]
impl ServerHandler for RmjiraServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            ..Default::default()
        }
    }
}

/// Convert a JiraError into an MCP error response.
fn jira_err(e: JiraError) -> McpError {
    McpError {
        code: match &e {
            JiraError::Config(_) => ErrorCode(-32001),
            JiraError::ApiError { .. } => ErrorCode(-32002),
            JiraError::RateLimited { .. } => ErrorCode(-32003),
            JiraError::Http(_) => ErrorCode(-32004),
            JiraError::Parse(_) => ErrorCode(-32005),
            JiraError::Cache(_) => ErrorCode(-32006),
        },
        message: e.to_string().into(),
        data: None,
    }
}

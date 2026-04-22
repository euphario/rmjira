//! Normalized local datastore for Jira issues with history tracking.
//!
//! Two tables:
//! - `issues` — always-current state, one row per issue
//! - `issue_history` — changelog, one row per issue per day it changed

use std::path::Path;

use rusqlite::Connection;
use serde_json::Value;

use crate::error::JiraError;
use crate::jira::JiraClient;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const SYNC_FIELDS: &str = "summary,status,priority,assignee,reporter,issuetype,labels,components,fixVersions,created,updated,description,resolution,resolutiondate";

/// Fields to keep when stripping an issue to reduce storage size.
const KEEP_FIELDS: &[&str] = &[
    "summary",
    "status",
    "priority",
    "assignee",
    "reporter",
    "issuetype",
    "labels",
    "components",
    "fixVersions",
    "created",
    "updated",
    "description",
    "resolution",
    "resolutiondate",
];

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

pub struct SyncStats {
    pub fetched: u64,
    pub new: u64,
    pub updated: u64,
}

pub struct IssueRow {
    pub key: String,
    pub summary: String,
    pub status: String,
    pub updated_at: String,
}

pub struct ChangeEntry {
    pub key: String,
    pub summary: String,
    pub status: String,
    pub snapshot_date: String,
}

pub struct HistoryEntry {
    pub snapshot_date: String,
    pub status: String,
    pub summary: String,
}

pub struct SyncStatus {
    pub total_issues: u64,
    pub history_entries: u64,
    pub last_sync: Option<String>,
    pub oldest_history: Option<String>,
}

// ---------------------------------------------------------------------------
// DataStore
// ---------------------------------------------------------------------------

pub struct DataStore {
    conn: Connection,
}

impl DataStore {
    pub fn open(path: &Path) -> Result<Self, JiraError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| JiraError::Cache(format!("create datastore dir: {e}")))?;
        }

        let conn = Connection::open(path)?;

        // Migration: add project column if missing
        let has_project = conn
            .prepare("SELECT project FROM issues LIMIT 0")
            .is_ok();
        if !has_project {
            let _ = conn.execute_batch(
                "ALTER TABLE issues ADD COLUMN project TEXT NOT NULL DEFAULT '';
                 UPDATE issues SET project = substr(key, 1, instr(key, '-') - 1) WHERE project = '';
                 CREATE INDEX IF NOT EXISTS idx_issues_project ON issues(project);"
            );
        }

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS issues (
                key          TEXT PRIMARY KEY,
                project      TEXT NOT NULL DEFAULT '',
                data         TEXT NOT NULL,
                first_seen   TEXT NOT NULL,
                last_updated TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS issue_history (
                key           TEXT NOT NULL,
                snapshot_date TEXT NOT NULL,
                data          TEXT NOT NULL,
                PRIMARY KEY (key, snapshot_date)
            );

            CREATE INDEX IF NOT EXISTS idx_history_date
                ON issue_history(snapshot_date);",
        )?;

        Ok(Self { conn })
    }

    fn today() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format_unix_date(now)
    }

    // -----------------------------------------------------------------------
    // Sync operations
    // -----------------------------------------------------------------------

    /// Full sync: page through all issues (including Done from last 2 years).
    pub async fn sync_full(
        &self,
        client: &JiraClient,
        project: &str,
    ) -> Result<SyncStats, JiraError> {
        let today = Self::today();
        let mut stats = SyncStats {
            fetched: 0,
            new: 0,
            updated: 0,
        };

        // Include Done issues updated in the last 2 years to capture
        // resolved features, closed initiatives, etc.
        let jql = format!(
            "project = {} AND (statusCategory != Done OR updated >= -730d) ORDER BY updated DESC",
            project
        );

        let mut start_at = 0u32;
        let max_results = 100u32;

        loop {
            tracing::info!(start_at, "syncing issues");
            let data = client
                .search_with_fields(&jql, start_at, max_results, SYNC_FIELDS)
                .await?;

            let issues = match data["issues"].as_array() {
                Some(arr) if !arr.is_empty() => arr,
                _ => break,
            };

            for issue in issues {
                let key = match issue["key"].as_str() {
                    Some(k) => k,
                    None => continue,
                };

                let stripped = strip_issue(issue);
                let json = serde_json::to_string(&stripped)?;
                stats.fetched += 1;

                let existed = self.upsert_issue(key, &json, &today)?;
                if existed {
                    stats.updated += 1;
                } else {
                    stats.new += 1;
                }

                // Always insert history on full sync
                self.insert_history(key, &json, &today)?;
            }

            let total = data["total"].as_u64().unwrap_or(0);
            start_at += issues.len() as u32;
            if start_at as u64 >= total {
                break;
            }
        }

        Ok(stats)
    }

    /// Incremental sync: fetch issues updated since last sync date.
    pub async fn sync_incremental(
        &self,
        client: &JiraClient,
        project: &str,
    ) -> Result<SyncStats, JiraError> {
        let today = Self::today();

        // Find last sync date from the most recent history entry
        let since = self.last_sync_date()?.unwrap_or_else(|| today.clone());

        tracing::info!(since = %since, "incremental sync since");

        let mut stats = SyncStats {
            fetched: 0,
            new: 0,
            updated: 0,
        };

        let jql = format!(
            "project = {} AND updated >= \"{}\" ORDER BY updated DESC",
            project, since
        );

        let mut start_at = 0u32;
        let max_results = 100u32;

        loop {
            let data = client
                .search_with_fields(&jql, start_at, max_results, SYNC_FIELDS)
                .await?;

            let issues = match data["issues"].as_array() {
                Some(arr) if !arr.is_empty() => arr,
                _ => break,
            };

            for issue in issues {
                let key = match issue["key"].as_str() {
                    Some(k) => k,
                    None => continue,
                };

                let stripped = strip_issue(issue);
                let json = serde_json::to_string(&stripped)?;
                stats.fetched += 1;

                // Check if data actually changed
                let current = self.get_current_data(key)?;
                let changed = current.as_deref() != Some(&json);

                let existed = self.upsert_issue(key, &json, &today)?;
                if existed {
                    stats.updated += 1;
                } else {
                    stats.new += 1;
                }

                // Only record history if something actually changed
                if changed {
                    self.insert_history(key, &json, &today)?;
                }
            }

            let total = data["total"].as_u64().unwrap_or(0);
            start_at += issues.len() as u32;
            if start_at as u64 >= total {
                break;
            }
        }

        Ok(stats)
    }

    /// Prune history entries older than N days.
    pub fn prune(&self, days: u32) -> Result<u64, JiraError> {
        let rows = self.conn.execute(
            "DELETE FROM issue_history WHERE snapshot_date < date('now', ?1)",
            [format!("-{days} days")],
        )?;
        Ok(rows as u64)
    }

    // -----------------------------------------------------------------------
    // Query operations (for MCP tools)
    // -----------------------------------------------------------------------

    /// Count issues grouped by status.
    pub fn count_by_status(&self) -> Result<Vec<(String, u64)>, JiraError> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(data, '$.fields.status.name') as status, COUNT(*)
             FROM issues
             GROUP BY status
             ORDER BY COUNT(*) DESC",
        )?;

        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0).unwrap_or_else(|_| "Unknown".into()),
                    row.get::<_, u64>(1)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        Ok(rows)
    }

    /// List issues, optionally filtered by status and/or component.
    pub fn query_issues(
        &self,
        status: Option<&str>,
        component: Option<&str>,
        limit: u32,
    ) -> Result<Vec<IssueRow>, JiraError> {
        let mut sql = String::from(
            "SELECT DISTINCT i.key,
                    json_extract(i.data, '$.fields.summary'),
                    json_extract(i.data, '$.fields.status.name'),
                    json_extract(i.data, '$.fields.updated')
             FROM issues i",
        );

        if component.is_some() {
            sql.push_str(", json_each(json_extract(i.data, '$.fields.components')) comp");
        }

        let mut conditions = Vec::new();
        if status.is_some() {
            conditions.push("json_extract(i.data, '$.fields.status.name') = ?");
        }
        if component.is_some() {
            conditions.push("json_extract(comp.value, '$.name') = ?");
        }

        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }

        sql.push_str(" ORDER BY json_extract(i.data, '$.fields.updated') DESC LIMIT ?");

        let mut stmt = self.conn.prepare(&sql)?;

        // Bind parameters in order
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(s) = status {
            params.push(Box::new(s.to_string()));
        }
        if let Some(c) = component {
            params.push(Box::new(c.to_string()));
        }
        params.push(Box::new(limit));

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let rows: Vec<IssueRow> = stmt
            .query_map(param_refs.as_slice(), row_to_issue)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// Get changelog: issues that changed since a given date.
    pub fn changelog(
        &self,
        since: &str,
        until: Option<&str>,
    ) -> Result<Vec<ChangeEntry>, JiraError> {
        if let Some(u) = until {
            let mut stmt = self.conn.prepare(
                "SELECT key, snapshot_date,
                        json_extract(data, '$.fields.summary'),
                        json_extract(data, '$.fields.status.name')
                 FROM issue_history
                 WHERE snapshot_date >= ?1 AND snapshot_date <= ?2
                 ORDER BY snapshot_date DESC, key",
            )?;
            let rows: Vec<ChangeEntry> = stmt
                .query_map(rusqlite::params![since, u], row_to_change)?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT key, snapshot_date,
                        json_extract(data, '$.fields.summary'),
                        json_extract(data, '$.fields.status.name')
                 FROM issue_history
                 WHERE snapshot_date >= ?1
                 ORDER BY snapshot_date DESC, key",
            )?;
            let rows: Vec<ChangeEntry> = stmt
                .query_map([since], row_to_change)?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        }
    }

    /// Get all history entries for a specific issue.
    pub fn issue_history(&self, key: &str) -> Result<Vec<HistoryEntry>, JiraError> {
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_date,
                    json_extract(data, '$.fields.status.name'),
                    json_extract(data, '$.fields.summary')
             FROM issue_history
             WHERE key = ?1
             ORDER BY snapshot_date DESC",
        )?;

        let rows = stmt
            .query_map([key], |row| {
                Ok(HistoryEntry {
                    snapshot_date: row.get(0)?,
                    status: row.get::<_, String>(1).unwrap_or_else(|_| "Unknown".into()),
                    summary: row.get::<_, String>(2).unwrap_or_else(|_| "(unknown)".into()),
                })
            })?
            .filter_map(|r| r.ok())
            .collect();

        Ok(rows)
    }

    /// Get sync status info.
    pub fn sync_status(&self) -> Result<SyncStatus, JiraError> {
        let total_issues: u64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM issues", [], |r| r.get(0))?;

        let history_entries: u64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM issue_history", [], |r| r.get(0))?;

        let last_sync: Option<String> = self
            .conn
            .query_row("SELECT MAX(last_updated) FROM issues", [], |r| r.get(0))
            .ok();

        let oldest_history: Option<String> = self
            .conn
            .query_row(
                "SELECT MIN(snapshot_date) FROM issue_history",
                [],
                |r| r.get(0),
            )
            .ok();

        Ok(SyncStatus {
            total_issues,
            history_entries,
            last_sync,
            oldest_history,
        })
    }

    /// Run a raw SQL SELECT query against the datastore. Returns formatted text.
    pub fn raw_query(&self, sql: &str) -> Result<String, JiraError> {
        // Safety: only allow SELECT statements
        let trimmed = sql.trim().to_uppercase();
        if !trimmed.starts_with("SELECT") {
            return Err(JiraError::Cache(
                "only SELECT queries are allowed".to_string(),
            ));
        }

        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| JiraError::Cache(format!("SQL error: {e}")))?;

        let col_count = stmt.column_count();
        let col_names: Vec<String> = (0..col_count)
            .map(|i| stmt.column_name(i).unwrap_or("?").to_string())
            .collect();

        let mut rows_out: Vec<Vec<String>> = Vec::new();
        let mut rows_iter = stmt
            .query([])
            .map_err(|e| JiraError::Cache(format!("query error: {e}")))?;

        while let Some(row) = rows_iter
            .next()
            .map_err(|e| JiraError::Cache(format!("row error: {e}")))?
        {
            let mut vals = Vec::new();
            for i in 0..col_count {
                let val: String = row
                    .get::<_, String>(i)
                    .or_else(|_| row.get::<_, i64>(i).map(|v| v.to_string()))
                    .or_else(|_| row.get::<_, f64>(i).map(|v| v.to_string()))
                    .unwrap_or_else(|_| "NULL".to_string());
                vals.push(val);
            }
            rows_out.push(vals);
        }

        // Format as table
        let mut col_widths: Vec<usize> = col_names.iter().map(|n| n.len()).collect();
        for row in &rows_out {
            for (i, val) in row.iter().enumerate() {
                if i < col_widths.len() {
                    col_widths[i] = col_widths[i].max(val.len().min(60));
                }
            }
        }

        let mut out = String::new();

        // Header
        let header: Vec<String> = col_names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("{:<width$}", n, width = col_widths[i]))
            .collect();
        out.push_str(&header.join("  "));
        out.push('\n');

        let sep: Vec<String> = col_widths.iter().map(|w| "-".repeat(*w)).collect();
        out.push_str(&sep.join("  "));
        out.push('\n');

        // Rows
        for row in &rows_out {
            let formatted: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let w = col_widths.get(i).copied().unwrap_or(20);
                    let truncated = if v.len() > 60 {
                        format!("{}...", &v[..57])
                    } else {
                        v.clone()
                    };
                    format!("{:<width$}", truncated, width = w)
                })
                .collect();
            out.push_str(&formatted.join("  "));
            out.push('\n');
        }

        out.push_str(&format!("\n({} rows)", rows_out.len()));

        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Upsert an issue. Returns true if the issue already existed.
    fn upsert_issue(&self, key: &str, json: &str, date: &str) -> Result<bool, JiraError> {
        let project = key.split('-').next().unwrap_or("");
        let exists: bool = self.conn.query_row(
            "SELECT COUNT(*) > 0 FROM issues WHERE key = ?1",
            [key],
            |r| r.get(0),
        )?;

        if exists {
            self.conn.execute(
                "UPDATE issues SET data = ?1, last_updated = ?2, project = ?3 WHERE key = ?4",
                rusqlite::params![json, date, project, key],
            )?;
        } else {
            self.conn.execute(
                "INSERT INTO issues (key, project, data, first_seen, last_updated) VALUES (?1, ?2, ?3, ?4, ?4)",
                rusqlite::params![key, project, json, date],
            )?;
        }

        Ok(exists)
    }

    /// Insert a history entry (INSERT OR REPLACE — one per issue per day).
    fn insert_history(&self, key: &str, json: &str, date: &str) -> Result<(), JiraError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO issue_history (key, snapshot_date, data) VALUES (?1, ?2, ?3)",
            rusqlite::params![key, date, json],
        )?;
        Ok(())
    }

    /// Get the current stored JSON for an issue (for change detection).
    fn get_current_data(&self, key: &str) -> Result<Option<String>, JiraError> {
        let result = self.conn.query_row(
            "SELECT data FROM issues WHERE key = ?1",
            [key],
            |r| r.get::<_, String>(0),
        );

        match result {
            Ok(data) => Ok(Some(data)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Get the most recent sync date from history.
    fn last_sync_date(&self) -> Result<Option<String>, JiraError> {
        let result = self.conn.query_row(
            "SELECT MAX(snapshot_date) FROM issue_history",
            [],
            |r| r.get::<_, Option<String>>(0),
        );

        match result {
            Ok(d) => Ok(d),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Strip issue to useful fields only
// ---------------------------------------------------------------------------

fn strip_issue(issue: &Value) -> Value {
    let mut stripped = serde_json::Map::new();

    // Keep the top-level key
    if let Some(key) = issue.get("key") {
        stripped.insert("key".to_string(), key.clone());
    }

    // Keep only the fields we care about
    if let Some(fields) = issue.get("fields").and_then(|f| f.as_object()) {
        let mut kept_fields = serde_json::Map::new();
        for &field_name in KEEP_FIELDS {
            if let Some(val) = fields.get(field_name) {
                kept_fields.insert(field_name.to_string(), val.clone());
            }
        }
        stripped.insert("fields".to_string(), Value::Object(kept_fields));
    }

    Value::Object(stripped)
}

// ---------------------------------------------------------------------------
// Row mappers
// ---------------------------------------------------------------------------

fn row_to_issue(row: &rusqlite::Row) -> rusqlite::Result<IssueRow> {
    Ok(IssueRow {
        key: row.get(0)?,
        summary: row.get::<_, String>(1).unwrap_or_else(|_| "(unknown)".into()),
        status: row.get::<_, String>(2).unwrap_or_else(|_| "Unknown".into()),
        updated_at: row.get::<_, String>(3).unwrap_or_else(|_| "".into()),
    })
}

fn row_to_change(row: &rusqlite::Row) -> rusqlite::Result<ChangeEntry> {
    Ok(ChangeEntry {
        key: row.get(0)?,
        snapshot_date: row.get(1)?,
        summary: row.get::<_, String>(2).unwrap_or_else(|_| "(unknown)".into()),
        status: row.get::<_, String>(3).unwrap_or_else(|_| "Unknown".into()),
    })
}

/// Format a Unix timestamp as YYYY-MM-DD.
fn format_unix_date(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let mut y = 1970i64;
    let mut remaining = days;

    loop {
        let days_in_year = if is_leap(y) { 366 } else { 365 };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        y += 1;
    }

    let leap = is_leap(y);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31, 30, 31, 30, 31, 31, 30, 31, 30, 31,
    ];

    let mut m = 0usize;
    for (i, &md) in month_days.iter().enumerate() {
        if remaining < md {
            m = i;
            break;
        }
        remaining -= md;
    }

    format!("{:04}-{:02}-{:02}", y, m + 1, remaining + 1)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

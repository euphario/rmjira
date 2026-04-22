//! SQLite cache layer with TTL-based staleness.
//!
//! `CachedJira` wraps `JiraClient` + `Cache`, providing the same API
//! but serving from cache when fresh data is available.

use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::Value;

use crate::error::JiraError;
use crate::jira::JiraClient;

// ---------------------------------------------------------------------------
// Cache stats
// ---------------------------------------------------------------------------

/// Cache statistics for the `cache_status` tool.
pub struct CacheStats {
    pub total_entries: u64,
    pub fresh_entries: u64,
    pub stale_entries: u64,
    pub categories: Vec<(String, u64)>,
    pub db_size_bytes: u64,
}

// ---------------------------------------------------------------------------
// Raw cache
// ---------------------------------------------------------------------------

/// Low-level SQLite cache.
pub struct Cache {
    conn: Connection,
    pub issue_ttl: u64,
    pub project_ttl: u64,
}

impl Cache {
    /// Open or create the cache database.
    pub fn open(path: &Path, issue_ttl: u64, project_ttl: u64) -> Result<Self, JiraError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| JiraError::Cache(format!("create cache dir: {e}")))?;
        }

        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS cache (
                cache_key   TEXT PRIMARY KEY,
                category    TEXT NOT NULL,
                response    TEXT NOT NULL,
                fetched_at  INTEGER NOT NULL,
                ttl_secs    INTEGER NOT NULL
            );",
        )?;

        Ok(Self {
            conn,
            issue_ttl,
            project_ttl,
        })
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Get a cached response if it's still fresh.
    pub fn get(&self, key: &str) -> Result<Option<Value>, JiraError> {
        let mut stmt = self
            .conn
            .prepare("SELECT response, fetched_at, ttl_secs FROM cache WHERE cache_key = ?1")?;

        let result = stmt.query_row([key], |row| {
            let response: String = row.get(0)?;
            let fetched_at: u64 = row.get(1)?;
            let ttl_secs: u64 = row.get(2)?;
            Ok((response, fetched_at, ttl_secs))
        });

        match result {
            Ok((response, fetched_at, ttl_secs)) => {
                if Self::now() - fetched_at < ttl_secs {
                    let value: Value = serde_json::from_str(&response)?;
                    Ok(Some(value))
                } else {
                    Ok(None) // stale
                }
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Store a response in cache.
    pub fn put(
        &self,
        key: &str,
        category: &str,
        response: &Value,
        ttl: u64,
    ) -> Result<(), JiraError> {
        let json = serde_json::to_string(response)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO cache (cache_key, category, response, fetched_at, ttl_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (key, category, &json, Self::now(), ttl),
        )?;
        Ok(())
    }

    /// Invalidate all cache entries. Returns count deleted.
    pub fn invalidate_all(&self) -> Result<u64, JiraError> {
        let rows = self.conn.execute("DELETE FROM cache", [])?;
        Ok(rows as u64)
    }

    /// Invalidate all entries matching an issue key (issue + comments).
    pub fn invalidate_issue(&self, key: &str) -> Result<u64, JiraError> {
        let rows = self.conn.execute(
            "DELETE FROM cache WHERE cache_key LIKE ?1",
            [format!("%{key}%")],
        )?;
        Ok(rows as u64)
    }

    /// Get cache statistics.
    pub fn stats(&self, db_path: &Path) -> Result<CacheStats, JiraError> {
        let now = Self::now();

        let total_entries: u64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM cache", [], |r| r.get(0))?;

        let fresh_entries: u64 = self.conn.query_row(
            "SELECT COUNT(*) FROM cache WHERE (?1 - fetched_at) < ttl_secs",
            [now],
            |r| r.get(0),
        )?;

        let stale_entries = total_entries - fresh_entries;

        let mut stmt = self
            .conn
            .prepare("SELECT category, COUNT(*) FROM cache GROUP BY category ORDER BY category")?;
        let categories: Vec<(String, u64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();

        let db_size_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);

        Ok(CacheStats {
            total_entries,
            fresh_entries,
            stale_entries,
            categories,
            db_size_bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// CachedJira — the main interface used by server.rs
// ---------------------------------------------------------------------------

/// Wraps `JiraClient` + `Cache`. Same API as JiraClient but serves from cache.
/// Cache is behind a Mutex because rusqlite::Connection is not Sync.
pub struct CachedJira {
    client: JiraClient,
    cache: Mutex<Cache>,
    db_path: std::path::PathBuf,
}

impl CachedJira {
    pub fn new(client: JiraClient, cache: Cache, db_path: std::path::PathBuf) -> Self {
        Self {
            client,
            cache: Mutex::new(cache),
            db_path,
        }
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap()
    }

    /// Search issues with JQL (cached).
    pub async fn search(
        &self,
        jql: &str,
        start_at: u32,
        max_results: u32,
    ) -> Result<Value, JiraError> {
        let key = format!("search:{}:{}:{}", jql, start_at, max_results);
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&key)? {
                tracing::debug!(key = %key, "cache hit");
                return Ok(cached);
            }
        }
        let result = self.client.search(jql, start_at, max_results).await?;
        {
            let cache = self.lock_cache();
            cache.put(&key, "search", &result, cache.issue_ttl)?;
        }
        Ok(result)
    }

    /// Search issues with JQL, requesting only specific fields (cached).
    pub async fn search_with_fields(
        &self,
        jql: &str,
        start_at: u32,
        max_results: u32,
        fields: &str,
    ) -> Result<Value, JiraError> {
        let key = format!("search_f:{}:{}:{}:{}", jql, start_at, max_results, fields);
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&key)? {
                tracing::debug!(key = %key, "cache hit");
                return Ok(cached);
            }
        }
        let result = self.client.search_with_fields(jql, start_at, max_results, fields).await?;
        {
            let cache = self.lock_cache();
            cache.put(&key, "search", &result, cache.issue_ttl)?;
        }
        Ok(result)
    }

    /// Get issue by key (cached).
    pub async fn get_issue(&self, issue_key: &str) -> Result<Value, JiraError> {
        let cache_key = format!("issue:{}", issue_key);
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&cache_key)? {
                tracing::debug!(key = %cache_key, "cache hit");
                return Ok(cached);
            }
        }
        let result = self.client.get_issue(issue_key).await?;
        {
            let cache = self.lock_cache();
            cache.put(&cache_key, "issue", &result, cache.issue_ttl)?;
        }
        Ok(result)
    }

    /// Get comments on an issue (cached).
    pub async fn get_comments(&self, issue_key: &str) -> Result<Value, JiraError> {
        let cache_key = format!("comments:{}", issue_key);
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&cache_key)? {
                tracing::debug!(key = %cache_key, "cache hit");
                return Ok(cached);
            }
        }
        let result = self.client.get_comments(issue_key).await?;
        {
            let cache = self.lock_cache();
            cache.put(&cache_key, "comments", &result, cache.issue_ttl)?;
        }
        Ok(result)
    }

    /// List all projects (cached).
    pub async fn list_projects(&self) -> Result<Value, JiraError> {
        let cache_key = "projects";
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(cache_key)? {
                tracing::debug!("cache hit: projects");
                return Ok(cached);
            }
        }
        let result = self.client.list_projects().await?;
        {
            let cache = self.lock_cache();
            cache.put(cache_key, "project", &result, cache.project_ttl)?;
        }
        Ok(result)
    }

    /// Get project by key (cached).
    pub async fn get_project(&self, project_key: &str) -> Result<Value, JiraError> {
        let cache_key = format!("project:{}", project_key);
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&cache_key)? {
                tracing::debug!(key = %cache_key, "cache hit");
                return Ok(cached);
            }
        }
        let result = self.client.get_project(project_key).await?;
        {
            let cache = self.lock_cache();
            cache.put(&cache_key, "project", &result, cache.project_ttl)?;
        }
        Ok(result)
    }

    /// Get a saved filter by ID (cached briefly).
    pub async fn get_filter(&self, filter_id: u32) -> Result<Value, JiraError> {
        let cache_key = format!("filter:{filter_id}");
        {
            let cache = self.lock_cache();
            if let Some(cached) = cache.get(&cache_key)? {
                return Ok(cached);
            }
        }
        let result = self.client.get_filter(filter_id).await?;
        {
            let cache = self.lock_cache();
            // Short TTL for filters — they can be edited
            cache.put(&cache_key, "filter", &result, 300)?; // 5 minutes
        }
        Ok(result)
    }

    /// Search issues bypassing the cache entirely. Hits the Jira API directly.
    pub async fn search_live(
        &self,
        jql: &str,
        start_at: u32,
        max_results: u32,
        fields: &str,
    ) -> Result<Value, JiraError> {
        self.client.search_with_fields(jql, start_at, max_results, fields).await
    }

    /// Get cache statistics.
    pub fn cache_stats(&self) -> Result<CacheStats, JiraError> {
        self.lock_cache().stats(&self.db_path)
    }

    /// Invalidate cache. If key is given, invalidate that issue and its comments.
    /// Otherwise, clear everything.
    pub fn cache_invalidate(&self, key: Option<&str>) -> Result<String, JiraError> {
        let cache = self.lock_cache();
        match key {
            Some(k) => {
                let count = cache.invalidate_issue(k)?;
                Ok(format!("Invalidated {count} cache entries matching '{k}'."))
            }
            None => {
                let count = cache.invalidate_all()?;
                Ok(format!("Cleared entire cache ({count} entries)."))
            }
        }
    }
}

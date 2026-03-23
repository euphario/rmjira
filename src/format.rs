//! Formatting Jira JSON responses into human-readable text.

use serde_json::Value;

use crate::cache::CacheStats;
use crate::datastore;

/// Extract a string from nested JSON, returning "(none)" if missing.
fn str_field(v: &Value, path: &[&str]) -> String {
    let mut current = v;
    for key in path {
        current = &current[key];
    }
    current
        .as_str()
        .unwrap_or("(none)")
        .to_string()
}

/// Format a date string from Jira's ISO format to "YYYY-MM-DD HH:MM".
fn fmt_date(iso: &str) -> String {
    // Jira format: "2025-01-15T10:30:00.000+0000"
    if iso.len() >= 16 {
        format!("{} {}", &iso[..10], &iso[11..16])
    } else {
        iso.to_string()
    }
}

/// Format search results (list of issues).
pub fn format_search_results(data: &Value) -> String {
    let total = data["total"].as_u64().unwrap_or(0);
    let start = data["startAt"].as_u64().unwrap_or(0);
    let issues = match data["issues"].as_array() {
        Some(arr) => arr,
        None => return "No issues found.".to_string(),
    };

    if issues.is_empty() {
        return "No issues found.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "Found {total} issues (showing {}-{}):\n",
        start + 1,
        start + issues.len() as u64
    ));

    for issue in issues {
        let key = str_field(issue, &["key"]);
        let summary = str_field(issue, &["fields", "summary"]);
        let status = str_field(issue, &["fields", "status", "name"]);
        let assignee = str_field(issue, &["fields", "assignee", "displayName"]);
        let fix_versions: Vec<String> = issue["fields"]["fixVersions"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v["name"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        let fv = if fix_versions.is_empty() { String::new() } else { format!(" [{}]", fix_versions.join(", ")) };

        lines.push(format!("{key:<12} {status:<15} {assignee:<20} {summary}{fv}"));
    }

    lines.join("\n")
}

/// Format a single issue in detail.
pub fn format_issue(data: &Value) -> String {
    let f = &data["fields"];
    let key = str_field(data, &["key"]);
    let summary = str_field(f, &["summary"]);
    let status = str_field(f, &["status", "name"]);
    let priority = str_field(f, &["priority", "name"]);
    let assignee = str_field(f, &["assignee", "displayName"]);
    let reporter = str_field(f, &["reporter", "displayName"]);
    let issue_type = str_field(f, &["issuetype", "name"]);

    let labels = f["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let components = f["components"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let fix_versions = f["fixVersions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let created = f["created"]
        .as_str()
        .map(fmt_date)
        .unwrap_or_default();
    let updated = f["updated"]
        .as_str()
        .map(fmt_date)
        .unwrap_or_default();

    let description = f["description"]
        .as_str()
        .unwrap_or("(no description)");

    let mut out = String::new();
    out.push_str(&format!("Key:          {key}\n"));
    out.push_str(&format!("Type:         {issue_type}\n"));
    out.push_str(&format!("Summary:      {summary}\n"));
    out.push_str(&format!("Status:       {status}\n"));
    out.push_str(&format!("Priority:     {priority}\n"));
    out.push_str(&format!("Assignee:     {assignee}\n"));
    out.push_str(&format!("Reporter:     {reporter}\n"));
    if !labels.is_empty() {
        out.push_str(&format!("Labels:       {labels}\n"));
    }
    if !components.is_empty() {
        out.push_str(&format!("Components:   {components}\n"));
    }
    if !fix_versions.is_empty() {
        out.push_str(&format!("Fix Versions: {fix_versions}\n"));
    }
    out.push_str(&format!("Created:      {created}\n"));
    out.push_str(&format!("Updated:      {updated}\n"));
    out.push_str(&format!("\nDescription:\n{description}"));

    out
}

/// Format comments on an issue.
pub fn format_comments(data: &Value, issue_key: &str) -> String {
    let comments = match data["comments"].as_array() {
        Some(arr) => arr,
        None => return format!("No comments on {issue_key}."),
    };

    if comments.is_empty() {
        return format!("No comments on {issue_key}.");
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "Comments on {issue_key} ({} total):\n",
        comments.len()
    ));

    for (i, comment) in comments.iter().enumerate() {
        let author = str_field(comment, &["author", "displayName"]);
        let created = comment["created"]
            .as_str()
            .map(fmt_date)
            .unwrap_or_default();
        let body = comment["body"].as_str().unwrap_or("(empty)");

        lines.push(format!("--- Comment {} by {} ({}) ---", i + 1, author, created));
        lines.push(body.to_string());
        lines.push(String::new());
    }

    lines.join("\n")
}

/// Format project list.
pub fn format_projects(data: &Value) -> String {
    let projects = match data.as_array() {
        Some(arr) => arr,
        None => return "No projects found.".to_string(),
    };

    if projects.is_empty() {
        return "No projects found.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!("{:<12} {:<15} {}", "KEY", "TYPE", "NAME"));
    lines.push(format!("{:<12} {:<15} {}", "---", "----", "----"));

    for proj in projects {
        let key = str_field(proj, &["key"]);
        let name = str_field(proj, &["name"]);
        let ptype = str_field(proj, &["projectTypeKey"]);
        lines.push(format!("{key:<12} {ptype:<15} {name}"));
    }

    lines.join("\n")
}

/// Format a single project.
pub fn format_project(data: &Value) -> String {
    let key = str_field(data, &["key"]);
    let name = str_field(data, &["name"]);
    let ptype = str_field(data, &["projectTypeKey"]);
    let description = data["description"].as_str().unwrap_or("(no description)");
    let lead = str_field(data, &["lead", "displayName"]);

    let mut out = String::new();
    out.push_str(&format!("Key:         {key}\n"));
    out.push_str(&format!("Name:        {name}\n"));
    out.push_str(&format!("Type:        {ptype}\n"));
    out.push_str(&format!("Lead:        {lead}\n"));
    out.push_str(&format!("\nDescription:\n{description}"));

    out
}

// ---------------------------------------------------------------------------
// Datastore formatters
// ---------------------------------------------------------------------------

pub fn format_status_counts(counts: &[(String, u64)]) -> String {
    if counts.is_empty() {
        return "No issues in datastore. Run `rmjira sync full` first.".to_string();
    }

    let total: u64 = counts.iter().map(|(_, c)| c).sum();
    let mut lines = Vec::new();
    lines.push(format!("Issues by status ({total} total):\n"));

    for (status, count) in counts {
        lines.push(format!("{count:>5}  {status}"));
    }

    lines.join("\n")
}

pub fn format_issue_rows(issues: &[datastore::IssueRow]) -> String {
    if issues.is_empty() {
        return "No issues found.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!("{} issues:\n", issues.len()));

    for issue in issues {
        let date = if issue.updated_at.len() >= 10 {
            &issue.updated_at[..10]
        } else {
            &issue.updated_at
        };
        lines.push(format!(
            "{:<15} {:<20} {}  {}",
            issue.key, issue.status, date, issue.summary
        ));
    }

    lines.join("\n")
}

pub fn format_changelog(entries: &[datastore::ChangeEntry]) -> String {
    if entries.is_empty() {
        return "No changes found in that date range.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!("{} changes:\n", entries.len()));

    let mut current_date = String::new();
    for entry in entries {
        if entry.snapshot_date != current_date {
            if !current_date.is_empty() {
                lines.push(String::new());
            }
            current_date = entry.snapshot_date.clone();
            lines.push(format!("--- {} ---", current_date));
        }
        lines.push(format!(
            "  {:<15} {:<20} {}",
            entry.key, entry.status, entry.summary
        ));
    }

    lines.join("\n")
}

pub fn format_issue_history(key: &str, entries: &[datastore::HistoryEntry]) -> String {
    if entries.is_empty() {
        return format!("No history for {key}. Run sync first or check the key.");
    }

    let mut lines = Vec::new();
    lines.push(format!("History for {key}:\n"));

    for entry in entries {
        lines.push(format!(
            "{}  {:<20} {}",
            entry.snapshot_date, entry.status, entry.summary
        ));
    }

    lines.join("\n")
}

pub fn format_sync_status(status: &datastore::SyncStatus) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Issues in datastore: {}", status.total_issues));
    lines.push(format!("History entries:     {}", status.history_entries));
    lines.push(format!(
        "Last sync:           {}",
        status.last_sync.as_deref().unwrap_or("never")
    ));
    lines.push(format!(
        "Oldest history:      {}",
        status.oldest_history.as_deref().unwrap_or("none")
    ));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Cache formatters
// ---------------------------------------------------------------------------

/// Format cache statistics.
pub fn format_cache_stats(stats: &CacheStats) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Cache entries: {} total ({} fresh, {} stale)",
        stats.total_entries, stats.fresh_entries, stats.stale_entries));
    lines.push(format!("Database size: {} KB", stats.db_size_bytes / 1024));

    if !stats.categories.is_empty() {
        lines.push(String::new());
        lines.push("By category:".to_string());
        for (cat, count) in &stats.categories {
            lines.push(format!("  {cat}: {count}"));
        }
    }

    lines.join("\n")
}

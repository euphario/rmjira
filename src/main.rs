//! rmjira — Read-only MCP server for Jira Server.
//!
//! Exposes Jira issues, projects, and comments as read-only MCP tools
//! with a SQLite cache to minimize API calls.

mod cache;
mod datastore;
mod error;
mod format;
mod jira;
mod server;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use rmcp::ServiceExt;
use rmcp::transport::stdio;

use cache::{Cache, CachedJira};
use datastore::DataStore;
use jira::JiraClient;
use server::RmjiraServer;

/// Read-only MCP server for Jira Server
#[derive(Parser)]
#[command(name = "rmjira", version)]
struct Cli {
    /// Jira base URL. Overrides JIRA_URL from .env.
    #[arg(long, env = "JIRA_URL")]
    url: Option<String>,

    /// Jira Personal Access Token. Overrides JIRA_PAT from .env.
    #[arg(long, env = "JIRA_PAT")]
    pat: Option<String>,

    /// Path to additional .env file (optional)
    #[arg(long)]
    env_file: Option<String>,

    /// Directory for SQLite cache database
    #[arg(long, default_value = "~/.cache/rmjira")]
    cache_dir: String,

    /// Jira project key(s). Comma-separated for multiple (e.g. "COREBIP,TMUIM,COREWAF").
    /// Used for sync scope and default JQL project filter.
    #[arg(long, env = "JIRA_PROJECT")]
    project: Option<String>,

    /// Cache TTL for issues/searches in seconds (default: 4 hours)
    #[arg(long, default_value = "14400")]
    issue_ttl: u64,

    /// Cache TTL for projects in seconds (default: 4 hours)
    #[arg(long, default_value = "14400")]
    project_ttl: u64,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sync issues to local datastore
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
}

#[derive(Subcommand)]
enum SyncAction {
    /// Full sync: fetch all non-Done issues and populate datastore
    Full,
    /// Incremental sync: fetch only issues updated since last sync
    Incremental,
    /// Prune history entries older than N days
    Prune {
        /// Number of days to keep (default: 30)
        #[arg(long, default_value = "30")]
        days: u32,
    },
    /// Show sync status
    Status,
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(path)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env from standard locations
    let _ = dotenvy::from_filename(".env");
    let _ = dotenvy::from_path(expand_tilde("~/.config/clio/.env"));

    let cli = Cli::parse();

    // If they specified a custom env file, load that too
    if let Some(ref env_file) = cli.env_file {
        let _ = dotenvy::from_path(expand_tilde(env_file));
    }

    // Tracing goes to stderr — stdout is the MCP transport
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    // Resolve URL and PAT (CLI args take precedence via clap's env support)
    let url = cli
        .url
        .or_else(|| std::env::var("JIRA_URL").ok())
        .ok_or_else(|| anyhow::anyhow!("JIRA_URL not set (use --url or .env file)"))?;

    let pat = cli
        .pat
        .or_else(|| std::env::var("JIRA_PAT").ok())
        .ok_or_else(|| anyhow::anyhow!("JIRA_PAT not set (use --pat or .env file)"))?;

    let cache_dir = expand_tilde(&cli.cache_dir);
    let db_path = cache_dir.join("cache.db");
    let ds_path = cache_dir.join("datastore.db");

    // Handle sync subcommands — no MCP server needed
    if let Some(Command::Sync { action }) = cli.command {
        let project_str = cli
            .project
            .or_else(|| std::env::var("JIRA_PROJECT").ok())
            .ok_or_else(|| anyhow::anyhow!("JIRA_PROJECT not set"))?;
        let projects: Vec<&str> = project_str.split(',').map(|s| s.trim()).collect();

        let ds = DataStore::open(&ds_path)?;

        match action {
            SyncAction::Full => {
                let client = JiraClient::new(&url, &pat)?;
                let mut total = crate::datastore::SyncStats { fetched: 0, new: 0, updated: 0 };
                for project in &projects {
                    eprintln!("Full sync for {project}...");
                    let stats = ds.sync_full(&client, project).await?;
                    eprintln!("  {} fetched, {} new, {} updated", stats.fetched, stats.new, stats.updated);
                    total.fetched += stats.fetched;
                    total.new += stats.new;
                    total.updated += stats.updated;
                }
                eprintln!("Total: {} fetched, {} new, {} updated", total.fetched, total.new, total.updated);
            }
            SyncAction::Incremental => {
                let client = JiraClient::new(&url, &pat)?;
                let mut total = crate::datastore::SyncStats { fetched: 0, new: 0, updated: 0 };
                for project in &projects {
                    eprintln!("Incremental sync for {project}...");
                    let stats = ds.sync_incremental(&client, project).await?;
                    eprintln!("  {} fetched, {} new, {} updated", stats.fetched, stats.new, stats.updated);
                    total.fetched += stats.fetched;
                    total.new += stats.new;
                    total.updated += stats.updated;
                }
                eprintln!("Total: {} fetched, {} new, {} updated", total.fetched, total.new, total.updated);
            }
            SyncAction::Prune { days } => {
                let count = ds.prune(days)?;
                eprintln!("Pruned {count} history entries older than {days} days.");
            }
            SyncAction::Status => {
                let status = ds.sync_status()?;
                eprintln!("Issues in datastore: {}", status.total_issues);
                eprintln!("History entries:     {}", status.history_entries);
                eprintln!(
                    "Last sync:           {}",
                    status.last_sync.as_deref().unwrap_or("never")
                );
                eprintln!(
                    "Oldest history:      {}",
                    status.oldest_history.as_deref().unwrap_or("none")
                );
            }
        }

        return Ok(());
    }

    // Default: MCP server mode
    tracing::info!(url = %url, "starting rmjira");

    let client = JiraClient::new(&url, &pat)?;
    let cache = Cache::open(&db_path, cli.issue_ttl, cli.project_ttl)?;
    let cached_jira = CachedJira::new(client, cache, db_path);
    let ds = DataStore::open(&ds_path)?;

    let server = RmjiraServer::new(cached_jira, ds, cli.project)
        .serve(stdio())
        .await?;

    server.waiting().await?;
    Ok(())
}

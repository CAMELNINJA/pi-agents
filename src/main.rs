mod agents;
mod cli;
mod codemode;
mod config;
mod fork;
mod memory;
mod openrouter;
mod registry;
mod rex;
mod runner;
mod security;
mod server;
mod stats;
mod wfserve;
mod workflow;
mod worktree;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Claude-Code-style subagents for pi.
#[derive(Parser)]
#[command(name = "pi-agents", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// JSON-lines service for the pi extension (started by the extension, not by hand).
    Serve {
        #[arg(long, default_value_t = true)]
        stdio: bool,
    },
    /// List recent agents.
    Ls {
        /// Show every recorded agent, not just the latest 20.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Token and cost totals, grouped by agent type, model, workflow, run or day.
    Stats {
        /// Group by these, comma-separated (e.g. `--by workflow,model`).
        #[arg(long, value_enum, value_delimiter = ',', default_value = "type")]
        by: Vec<stats::Dim>,
        /// Only agents started within this period: 30m, 24h, 7d, 2w.
        #[arg(long)]
        since: Option<String>,
        /// Show at most this many groups.
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Print an agent's log and report.
    Logs { id: String },
    /// Follow an agent's log until it finishes (used by Rex panes).
    Tail {
        id: String,
        /// Seconds to keep showing the output after the agent finishes.
        #[arg(long, default_value_t = 0)]
        linger: u64,
        /// Directory holding the agent's record and log (skips the lookup by id).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Stop a running agent.
    Stop { id: String },
    /// Search and manage local memory (notes, decisions, agent and workflow reports).
    Memory {
        #[command(subcommand)]
        action: MemoryCmd,
    },
    /// Review the current diff (or a plan file) in leaf, beside pi when inside Rex.
    Review {
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Extra arguments for leaf, e.g. `-- --staged`.
        #[arg(last = true)]
        extra: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// Full-text search, best matches first.
    Search {
        /// Words to look for.
        #[arg(required = true)]
        query: Vec<String>,
        #[command(flatten)]
        filter: cli::MemoryFilter,
    },
    /// Newest entries first.
    List {
        #[command(flatten)]
        filter: cli::MemoryFilter,
    },
    /// Print one entry in full.
    Show { id: i64 },
    /// Add an entry; the body is read from stdin.
    Save {
        #[arg(long)]
        title: String,
        /// note, decision, agent or workflow.
        #[arg(long, default_value = "note")]
        kind: String,
    },
    /// Delete an entry.
    Forget { id: i64 },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve { .. } => server::serve().await,
        Command::Ls { all, json } => cli::ls(all, json),
        Command::Stats {
            by,
            since,
            limit,
            json,
        } => stats::run(&by, since.as_deref(), limit, json),
        Command::Logs { id } => cli::logs(&id),
        Command::Tail { id, linger, dir } => {
            tokio::task::spawn_blocking(move || cli::tail(&id, linger, dir))
                .await
                .unwrap_or_else(|e| Err(e.into()))
        }
        Command::Stop { id } => cli::stop(&id),
        Command::Review { plan, extra } => cli::review(plan, extra).await,
        Command::Memory { action } => match action {
            MemoryCmd::Search { query, filter } => cli::memory_search(&query.join(" "), &filter),
            MemoryCmd::List { filter } => cli::memory_list(&filter),
            MemoryCmd::Show { id } => cli::memory_show(id),
            MemoryCmd::Save { title, kind } => cli::memory_save(&title, &kind),
            MemoryCmd::Forget { id } => cli::memory_forget(id),
        },
    };
    if let Err(e) = result {
        eprintln!("pi-agents: {e:#}");
        std::process::exit(1);
    }
}

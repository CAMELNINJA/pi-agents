mod agents;
mod cli;
mod codemode;
mod config;
mod fork;
mod openrouter;
mod registry;
mod rex;
mod runner;
mod security;
mod server;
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
    /// Review the current diff (or a plan file) in leaf, beside pi when inside Rex.
    Review {
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Extra arguments for leaf, e.g. `-- --staged`.
        #[arg(last = true)]
        extra: Vec<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve { .. } => server::serve().await,
        Command::Ls { all, json } => cli::ls(all, json),
        Command::Logs { id } => cli::logs(&id),
        Command::Tail { id, linger, dir } => {
            tokio::task::spawn_blocking(move || cli::tail(&id, linger, dir))
                .await
                .unwrap_or_else(|e| Err(e.into()))
        }
        Command::Stop { id } => cli::stop(&id),
        Command::Review { plan, extra } => cli::review(plan, extra).await,
    };
    if let Err(e) = result {
        eprintln!("pi-agents: {e:#}");
        std::process::exit(1);
    }
}

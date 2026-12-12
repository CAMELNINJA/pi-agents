//! Human-facing commands: ls, logs, tail, stop, review, memory.

use crate::memory::{self, Memory};
use crate::openrouter::{get_openrouter_api_key, OpenRouterClient};
use crate::registry::{self, Record, Status};
use crate::{config, rex, server};
use anyhow::{anyhow, bail, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn age(ms: u64) -> String {
    let secs = config::now_ms().saturating_sub(ms) / 1000;
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// Fetch OpenRouter balance once (synchronous) and update the global cache.
/// Used by `tail` command which runs outside the async server.
fn fetch_openrouter_balance_once() {
    if let Some(api_key) = get_openrouter_api_key() {
        let client = OpenRouterClient::new(api_key);
        // Use a minimal tokio runtime for the async fetch
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok();
        if let Some(rt) = rt {
            rt.block_on(async {
                let balance = client.get_balance().await;
                *server::get_balance_cache().lock().unwrap() = balance;
            });
        }
    }
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        format!(
            "{}…",
            s.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    } else {
        s.to_string()
    }
}

pub fn ls(all: bool, json: bool) -> Result<()> {
    let mut recs: Vec<Record> = registry::load_all().into_iter().map(|(r, _)| r).collect();
    if !all {
        recs.truncate(20);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&recs)?);
        return Ok(());
    }
    if recs.is_empty() {
        println!("no agents yet");
        return Ok(());
    }
    println!(
        "{:<12}  {:<14}  {:<8}  {:>5}  {:>8}  {:<30}  DESCRIPTION",
        "ID", "TYPE", "STATUS", "AGE", "COST", "MODEL"
    );
    for r in recs {
        println!(
            "{:<12}  {:<14}  {:<8}  {:>5}  {:>8}  {:<30}  {}",
            r.id,
            trunc(&r.agent_type, 14),
            r.status.as_str(),
            age(r.started_at),
            format!("${:.4}", r.usage.cost),
            trunc(r.model.as_deref().unwrap_or("-"), 30),
            trunc(&r.description, 60)
        );
    }
    Ok(())
}

fn find(id: &str) -> Result<(Record, PathBuf)> {
    registry::find(id).ok_or_else(|| anyhow!("no agent with id {id} (or the prefix is ambiguous)"))
}

pub fn logs(id: &str) -> Result<()> {
    let (rec, dir) = find(id)?;
    let text = std::fs::read_to_string(registry::log_path(&dir, &rec.id)).unwrap_or_default();
    print!("{text}");
    if let Some(report) = rec.report.as_deref().filter(|_| rec.status.is_final()) {
        if !text.contains(report.trim()) {
            println!("\n{report}");
        }
    }
    Ok(())
}

/// Follow an agent's log until it finishes. Used by Rex panes.
pub fn tail(id: &str, linger: u64, dir: Option<PathBuf>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let lookup = |id: &str| match &dir {
        // Rex starts pane commands with its own environment, so the server passes the
        // record dir explicitly instead of relying on PI_AGENTS_STATE_DIR.
        Some(d) => registry::load(&registry::record_path(d, id)).map(|r| (r, d.clone())),
        None => registry::find(id),
    };
    let (mut rec, dir) = loop {
        match lookup(id) {
            Some(hit) => break hit,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            None => bail!("no agent with id {id}"),
        }
    };
    let log = registry::log_path(&dir, &rec.id);
    let record = registry::record_path(&dir, &rec.id);
    let label = format!("{} · {}", rec.agent_type, rec.description);
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "{}", rex::status_escape("working", &label));

    // Fetch OpenRouter balance once if the agent uses OpenRouter
    let is_openrouter = rec
        .model
        .as_deref()
        .map(|m| m.starts_with("openrouter/"))
        .unwrap_or(false);
    if is_openrouter {
        fetch_openrouter_balance_once();
    }

    let mut pos = 0u64;
    let mut last_status_update = Instant::now();
    loop {
        pos = copy_new(&log, pos, &mut stdout);
        if let Some(r) = registry::load(&record) {
            rec = r;
        }
        if rec.status.is_final() {
            pos = copy_new(&log, pos, &mut stdout);
            let _ = pos;
            let state = if rec.status == Status::Done {
                "done"
            } else {
                "error"
            };
            let _ = write!(stdout, "{}", rex::status_escape(state, &label));
            let _ = stdout.flush();
            std::thread::sleep(Duration::from_secs(linger));
            return Ok(());
        }
        // Send periodic status line updates (every 2 seconds) while agent is running
        if last_status_update.elapsed() >= Duration::from_secs(2) {
            let status = server::status_line(&rec);
            let _ = write!(stdout, "{}", rex::status_escape("working", &status));
            let _ = stdout.flush();
            last_status_update = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn copy_new(path: &Path, pos: u64, out: &mut impl Write) -> u64 {
    let Ok(mut f) = std::fs::File::open(path) else {
        return pos;
    };
    if f.seek(SeekFrom::Start(pos)).is_err() {
        return pos;
    }
    let mut buf = Vec::new();
    let n = f.read_to_end(&mut buf).unwrap_or(0);
    let _ = out.write_all(&buf);
    let _ = out.flush();
    pos + n as u64
}

pub fn stop(id: &str) -> Result<()> {
    let (rec, _) = find(id)?;
    if rec.status != Status::Running {
        bail!("agent {} is not running ({})", rec.id, rec.status.as_str());
    }
    let pid = rec
        .pid
        .ok_or_else(|| anyhow!("agent {} has no process yet; stop it from pi", rec.id))?;
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    println!("sent SIGTERM to agent {} (pid {pid})", rec.id);
    Ok(())
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(bin))
        .find(|p| p.is_file())
}

/// Open leaf (diff or plan review) beside pi in Rex, or inline outside Rex.
pub async fn review(plan: Option<PathBuf>, extra: Vec<String>) -> Result<()> {
    let leaf = which("leaf").ok_or_else(|| {
        anyhow!("leaf is not installed. Install it with `brew install deepanshumishraa/tap/leaf` (see https://leaf.dipxsy.app), then run `leaf agent setup` so review comments reach pi.")
    })?;
    let mut args: Vec<String> = match &plan {
        Some(file) => vec!["plan".into(), file.to_string_lossy().into_owned()],
        None => vec!["diff".into()],
    };
    args.extend(extra);
    let cwd = std::env::current_dir()?;
    if let Some(loc) = rex::location() {
        let mut cmd = vec![
            "/bin/sh".to_string(),
            "-c".into(),
            "cd \"$1\" && shift && exec \"$@\"".into(),
            "sh".into(),
            cwd.to_string_lossy().into_owned(),
            leaf.to_string_lossy().into_owned(),
        ];
        cmd.extend(args);
        let label = if plan.is_some() {
            "plan review"
        } else {
            "diff review"
        };
        match rex::split(&loc, &loc.block, "right", 50, label, true, &cmd).await {
            Some(block) => println!("opened {label} in Rex block {block}"),
            None => bail!("rex split failed"),
        }
        return Ok(());
    }
    let status = std::process::Command::new(leaf).args(&args).status()?;
    if !status.success() {
        bail!("leaf exited with {status}");
    }
    Ok(())
}

/// Which memory entries a CLI search or listing covers.
#[derive(clap::Args)]
pub struct MemoryFilter {
    /// Include every project, not just the one containing the current directory.
    #[arg(long)]
    all_projects: bool,
    /// Only these kinds (note, decision, agent, workflow); repeatable.
    #[arg(long = "kind")]
    kinds: Vec<String>,
    #[arg(long, default_value_t = memory::DEFAULT_LIMIT)]
    limit: usize,
    #[arg(long)]
    json: bool,
}

impl MemoryFilter {
    fn project(&self) -> Result<Option<String>> {
        for k in &self.kinds {
            memory::check_kind(k)?;
        }
        Ok((!self.all_projects)
            .then(|| memory::project_key(&std::env::current_dir().unwrap_or_default())))
    }
}

fn print_hits(hits: &[memory::Hit], json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(hits)?);
    } else if hits.is_empty() {
        println!("No memories found.");
    } else {
        println!("{}", memory::format_hits(hits));
    }
    Ok(())
}

pub fn memory_search(query: &str, f: &MemoryFilter) -> Result<()> {
    let q = memory::Query {
        text: query.to_string(),
        project: f.project()?,
        kinds: f.kinds.clone(),
        limit: f.limit,
    };
    print_hits(&Memory::open_default()?.search(&q)?, f.json)
}

pub fn memory_list(f: &MemoryFilter) -> Result<()> {
    let project = f.project()?;
    let hits = Memory::open_default()?.list(project.as_deref(), &f.kinds, f.limit)?;
    print_hits(&hits, f.json)
}

pub fn memory_show(id: i64) -> Result<()> {
    let e = Memory::open_default()?
        .get(id)?
        .ok_or_else(|| anyhow!("no memory with id {id}"))?;
    println!("# {}\n", e.title);
    println!(
        "{} · {} · {}{}\n",
        e.kind,
        memory::date(e.created_at),
        e.project,
        if e.source.is_empty() {
            String::new()
        } else {
            format!(" · {}", e.source)
        }
    );
    println!("{}", e.body);
    Ok(())
}

pub fn memory_save(title: &str, kind: &str) -> Result<()> {
    let mut body = String::new();
    std::io::stdin().read_to_string(&mut body)?;
    let id = Memory::open_default()?.add(&memory::NewEntry {
        project: memory::project_key(&std::env::current_dir()?),
        kind: kind.to_string(),
        title: title.to_string(),
        body,
        source: String::new(),
    })?;
    println!("saved #{id}");
    Ok(())
}

pub fn memory_forget(id: i64) -> Result<()> {
    if !Memory::open_default()?.forget(id)? {
        bail!("no memory with id {id}");
    }
    println!("forgot #{id}");
    Ok(())
}

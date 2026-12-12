//! `pi-agents serve --stdio`: the JSON-lines service the pi shim talks to.
//!
//! Requests:  {"id": <any>, "method": "...", "params": {...}}
//! Responses: {"id": <same>, "result": ...} | {"id": <same>, "error": {"message": "..."}}
//! Events:    {"event": "progress" | "done", "agent": "<agent id>", ...}
//!
//! `spawn` and `send` return as soon as the agent is started; completion arrives as a
//! `done` event. The shim decides whether to wait (sync tool call) or not (background).
//! When stdin closes (pi exited) every running agent is stopped.

use crate::agents::{self, AgentDef, GENERAL_PURPOSE};
use crate::config::{self, Config};
use crate::openrouter::{get_openrouter_api_key, OpenRouterBalance, OpenRouterClient};
use crate::registry::{self, Record, Status, Usage};
use crate::runner::{self, Progress, SessionArg};
use crate::{fork, memory, rex, security, worktree};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::time::interval;

const SUBAGENT_PREAMBLE: &str = "You are a subagent started by a main agent. You run on your own: do not ask the user questions. \
Your final message is your report and is the only thing the main agent sees, so make it complete but concise: \
what you found or changed, with file:line references, what you verified and how, and anything left unresolved. \
Put the report in that final message itself: never write it to a file, and never answer with just \"done\" or \"report complete\".";

const FORK_PREAMBLE: &str = "[Forked subagent] You are a forked copy of the conversation above, now running as a separate subagent. \
The main agent continues on its own and sees only your final message. Do exactly this task, then finish with a concise report:";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Init {
    pub pi_command: Vec<String>,
    #[serde(default)]
    pub bundled_agents_dir: Option<PathBuf>,
    #[serde(default)]
    pub bundled_workflows_dir: Option<PathBuf>,
    pub parent_session_id: String,
    pub project_cwd: PathBuf,
    #[serde(default)]
    pub project_trusted: bool,
    #[serde(default)]
    pub parent_provider: Option<String>,
    #[serde(default)]
    pub parent_model: Option<String>,
    #[serde(default)]
    pub parent_thinking: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForkParams {
    #[serde(alias = "session_file")]
    session_file: PathBuf,
    #[serde(default, alias = "leaf_id")]
    leaf_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpawnParams {
    #[serde(default)]
    pub description: String,
    pub prompt: String,
    #[serde(default, alias = "subagent_type")]
    pub subagent_type: Option<String>,
    #[serde(default)]
    pub fork: Option<ForkParams>,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Thinking level override (workflow steps only; not exposed to the model).
    #[serde(skip)]
    pub thinking: Option<String>,
}

/// What an internal caller (workflow engine, code mode) gets when an agent run ends.
#[derive(Debug, Clone)]
pub(crate) struct Finished {
    pub rec: Record,
    /// Report text as the main agent would see it (uncapped).
    pub body: String,
    /// Usage of this run only (a record accumulates across `send` runs).
    pub run_usage: Usage,
}

/// Cumulative usage of one run as it progresses: (agent id, usage so far).
pub(crate) type UsageTap = mpsc::UnboundedSender<(String, Usage)>;

/// How a run reports back.
#[derive(Default, Clone)]
pub(crate) struct RunHooks {
    /// Emit the `done` event to the shim (false for runs owned by the core itself).
    pub quiet: bool,
    pub usage_tap: Option<UsageTap>,
    /// Workflow or code run that started the agent (recorded for `pi-agents stats`).
    pub origin: Option<registry::Origin>,
}

#[derive(Debug, Deserialize)]
struct SendParams {
    id: String,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryParams {
    #[serde(default)]
    query: String,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    limit: usize,
    #[serde(default)]
    all_projects: bool,
}

#[derive(Debug, Deserialize)]
struct MemorySaveParams {
    #[serde(default)]
    kind: Option<String>,
    title: String,
    body: String,
}

#[derive(Debug, Deserialize)]
struct MemoryIdParams {
    id: i64,
}

/// Run a memory operation off the async threads (rusqlite is blocking).
pub(crate) async fn with_memory<T: Send + 'static>(
    f: impl FnOnce(memory::Memory) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || f(memory::Memory::open_default()?))
        .await
        .context("memory task panicked")?
}

#[derive(Debug, Deserialize)]
struct IdParams {
    #[serde(default)]
    id: Option<String>,
}

pub(crate) struct Shared {
    pub(crate) out: mpsc::UnboundedSender<Value>,
    pub(crate) config: Config,
    init: Mutex<Option<Init>>,
    running: Mutex<HashMap<String, watch::Sender<bool>>>,
    sem: Arc<Semaphore>,
    panes: tokio::sync::Mutex<rex::Panes>,
    self_exe: PathBuf,
    /// Live workflow runs by run id.
    pub(crate) workflows: Mutex<HashMap<String, Arc<crate::workflow::engine::Ctl>>>,
    /// Running code mode scripts by caller run id → cancel flag.
    pub(crate) code_runs: Mutex<HashMap<String, Arc<crate::codemode::Ops>>>,
}

impl Usage {
    pub(crate) fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.cost += o.cost;
        self.turns += o.turns;
    }
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub(crate) fn cap(text: &str, max: usize, id: &str) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n… [truncated; full log: pi-agents logs {id}]",
        &text[..end]
    )
}

/// `provider/model` → (provider, model). A bare id keeps the provider unset.
fn split_model(spec: &str) -> (Option<String>, Option<String>) {
    match spec.split_once('/') {
        Some((p, m)) if !p.is_empty() && !m.is_empty() => {
            (Some(p.to_string()), Some(m.to_string()))
        }
        _ => (None, Some(spec.to_string())),
    }
}

/// Global cached OpenRouter balance.
static OPENROUTER_BALANCE: OnceLock<Mutex<OpenRouterBalance>> = OnceLock::new();

/// Get or initialize the global OpenRouter balance cache.
pub fn get_balance_cache() -> &'static Mutex<OpenRouterBalance> {
    OPENROUTER_BALANCE.get_or_init(|| Mutex::new(OpenRouterBalance::default()))
}

/// Start a background task to periodically refresh the OpenRouter balance.
/// Returns a handle that can be used to stop the task.
pub fn start_openrouter_balance_refresh() -> Option<tokio::task::JoinHandle<()>> {
    let api_key = get_openrouter_api_key()?;
    let client = OpenRouterClient::new(api_key);

    Some(tokio::spawn(async move {
        let mut interval = interval(Duration::from_secs(300)); // 5 minutes
        loop {
            interval.tick().await;
            let _ = client.refresh_balance().await;
        }
    }))
}

/// Get the current cached OpenRouter balance (synchronous, for use in status_line).
fn get_cached_openrouter_balance() -> OpenRouterBalance {
    get_balance_cache().lock().unwrap().clone()
}

/// Format a concise status line for a running agent (used in Rex panes).
pub fn status_line(rec: &Record) -> String {
    let u = &rec.usage;
    let model = rec.model.as_deref().unwrap_or("default model");
    let mut parts = Vec::new();

    // Agent type and model
    parts.push(format!("{} · {}", rec.agent_type, model));

    // Turns and tokens
    if u.turns > 0 {
        parts.push(format!("{} turns", u.turns));
    }
    if u.input > 0 || u.output > 0 || u.cache_read > 0 || u.cache_write > 0 {
        let mut tok = Vec::new();
        if u.input > 0 || u.cache_read > 0 {
            tok.push(format!("↑{} (R{})", u.input + u.cache_read, u.cache_read));
        }
        if u.output > 0 {
            tok.push(format!("↓{}", u.output));
        }
        if u.cache_write > 0 {
            tok.push(format!("W{}", u.cache_write));
        }
        parts.push(tok.join(" "));
    }

    // Cost
    if u.cost > 0.0 {
        parts.push(format!("${:.4}", u.cost));
    }

    // OpenRouter balance (if model uses OpenRouter)
    let is_openrouter = rec
        .model
        .as_deref()
        .map(|m| m.starts_with("openrouter/"))
        .unwrap_or(false);
    if is_openrouter {
        let balance = get_cached_openrouter_balance();
        if let Some(short) = balance.format_short() {
            parts.push(short);
        }
    }

    // Worktree
    if let Some(wt) = &rec.worktree {
        parts.push(format!("wt: {}", wt.branch));
    }

    parts.join(" · ")
}

pub fn footer(rec: &Record) -> String {
    let u = &rec.usage;
    let mut s = format!(
        "{} · {} · {} · {} turns · ↑{} ↓{} · ${:.4}",
        rec.id,
        rec.agent_type,
        rec.model.as_deref().unwrap_or("default model"),
        u.turns,
        u.input + u.cache_read,
        u.output,
        u.cost
    );
    if let Some(wt) = &rec.worktree {
        if wt.kept {
            s.push_str(&format!(
                "\nworktree kept: {} (branch {}, base {})",
                wt.path.display(),
                wt.branch,
                &wt.base[..wt.base.len().min(12)]
            ));
        } else {
            s.push_str("\nworktree had no changes and was removed");
        }
    }
    s
}

impl Shared {
    fn emit(&self, v: Value) {
        let _ = self.out.send(v);
    }

    pub(crate) fn init(&self) -> Result<Init> {
        self.init
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("not initialized: call init first"))
    }

    pub(crate) fn agents(&self, init: &Init) -> Vec<AgentDef> {
        let user = config::agent_dir().join("agents");
        let project = init.project_trusted.then_some(init.project_cwd.as_path());
        agents::discover(&agents::search_dirs(
            init.bundled_agents_dir.as_deref(),
            &user,
            project,
        ))
    }

    async fn dispatch(self: &Arc<Self>, method: &str, params: Value) -> Result<Value> {
        match method {
            "init" => {
                let init: Init = serde_json::from_value(params).context("invalid init params")?;
                if init.pi_command.is_empty() {
                    bail!("piCommand must not be empty");
                }
                let agents = self.agents(&init);
                *self.init.lock().unwrap() = Some(init);
                Ok(json!({ "version": env!("CARGO_PKG_VERSION"), "agents": agents }))
            }
            "list_agents" => Ok(json!(self.agents(&self.init()?))),
            "spawn" => {
                self.spawn(serde_json::from_value(params).context("invalid spawn params")?)
                    .await
            }
            "send" => {
                self.send(serde_json::from_value(params).context("invalid send params")?)
                    .await
            }
            "status" => {
                self.status(serde_json::from_value(params).unwrap_or(IdParams { id: None }))
            }
            "stop" => {
                let p: IdParams = serde_json::from_value(params)?;
                self.stop(p.id.as_deref().ok_or_else(|| anyhow!("id is required"))?)
            }
            "list_workflows" => self.list_workflows(),
            "run_workflow" => {
                self.run_workflow(
                    serde_json::from_value(params).context("invalid run_workflow params")?,
                )
                .await
            }
            "workflow_status" => self.workflow_status(
                serde_json::from_value(params).context("invalid workflow_status params")?,
            ),
            "workflow_stop" => self.workflow_stop(
                serde_json::from_value(params).context("invalid workflow_stop params")?,
            ),
            "code_run" => {
                self.code_run(serde_json::from_value(params).context("invalid code_run params")?)
                    .await
            }
            "code_stop" => {
                self.code_stop(serde_json::from_value(params).context("invalid code_stop params")?)
            }
            "memory_search" | "memory_list" => {
                let p: MemoryParams =
                    serde_json::from_value(params).context("invalid memory params")?;
                self.memory_query(method == "memory_search", p).await
            }
            "memory_save" => {
                let p: MemorySaveParams =
                    serde_json::from_value(params).context("invalid memory_save params")?;
                let entry = memory::NewEntry {
                    project: memory::project_key(&self.init()?.project_cwd),
                    kind: p.kind.unwrap_or_else(|| "note".into()),
                    title: p.title,
                    body: p.body,
                    source: String::new(),
                };
                let id = with_memory(move |m| m.add(&entry)).await?;
                Ok(json!({ "id": id }))
            }
            "memory_get" => {
                let p: MemoryIdParams = serde_json::from_value(params).context("invalid id")?;
                let e = with_memory(move |m| m.get(p.id)).await?;
                e.map(|e| json!(e))
                    .ok_or_else(|| anyhow!("no memory with id {}", p.id))
            }
            "memory_forget" => {
                let p: MemoryIdParams = serde_json::from_value(params).context("invalid id")?;
                let removed = with_memory(move |m| m.forget(p.id)).await?;
                Ok(json!({ "removed": removed }))
            }
            other => bail!("unknown method: {other}"),
        }
    }

    async fn memory_query(&self, search: bool, p: MemoryParams) -> Result<Value> {
        for k in &p.kinds {
            memory::check_kind(k)?;
        }
        let init = self.init()?;
        // Other projects' memory is only readable from a trusted project, so a prompt
        // injected by an untrusted repo cannot pull it into the conversation.
        if p.all_projects && !init.project_trusted {
            bail!("all_projects needs a trusted project; search this project's memory instead");
        }
        let project = (!p.all_projects).then(|| memory::project_key(&init.project_cwd));
        let hits = with_memory(move |m| {
            if search {
                m.search(&memory::Query {
                    text: p.query,
                    project,
                    kinds: p.kinds,
                    limit: p.limit,
                })
            } else {
                m.list(project.as_deref(), &p.kinds, p.limit)
            }
        })
        .await?;
        Ok(json!({ "hits": hits, "text": memory::format_hits(&hits) }))
    }

    /// Remember a finished top-level agent's report (workflow agents are `quiet`).
    async fn index_report(&self, rec: &Record, hooks: &RunHooks, log: &Path) {
        if hooks.quiet || !self.config.memory_auto_index || rec.status != Status::Done {
            return;
        }
        let (Some(report), Ok(init)) = (rec.report.clone(), self.init()) else {
            return;
        };
        let title = if rec.description.trim().is_empty() {
            format!("{} report", rec.agent_type)
        } else {
            format!("{}: {}", rec.agent_type, rec.description.trim())
        };
        let entry = memory::NewEntry {
            project: memory::project_key(&init.project_cwd),
            kind: "agent".into(),
            title,
            body: report,
            source: rec.id.clone(),
        };
        if let Err(e) = with_memory(move |m| m.add(&entry)).await {
            registry::append_log(log, &format!("✗ memory: {e:#}"));
        }
    }

    fn resolve_model(
        &self,
        init: &Init,
        def: &AgentDef,
        override_spec: Option<&str>,
    ) -> (Option<String>, Option<String>, Option<String>) {
        if let Some(spec) = override_spec.map(str::trim).filter(|s| !s.is_empty()) {
            let (p, m) = split_model(spec);
            return (p, m, def.thinking.clone());
        }
        if def.model.is_some() {
            return (
                def.provider.clone(),
                def.model.clone(),
                def.thinking.clone(),
            );
        }
        (
            init.parent_provider.clone(),
            init.parent_model.clone(),
            def.thinking
                .clone()
                .or_else(|| init.parent_thinking.clone()),
        )
    }

    fn write_system_prompt(dir: &Path, id: &str, def: &AgentDef) -> Result<PathBuf> {
        let path = dir.join(format!("{id}.system.md"));
        let body = if def.system_prompt.trim().is_empty() {
            SUBAGENT_PREAMBLE.to_string()
        } else {
            format!("{SUBAGENT_PREAMBLE}\n\n{}", def.system_prompt.trim())
        };
        std::fs::write(&path, body)?;
        Ok(path)
    }

    pub(crate) fn base_env(&self, init: &Init) -> Vec<(String, String)> {
        let mut env = security::filter_env(std::env::vars(), &self.config.env_allow);
        env.push((
            "PI_SUBAGENT_PARENT_SESSION".into(),
            init.parent_session_id.clone(),
        ));
        env.push(("PI_AGENTS_CHILD".into(), "1".into()));
        env
    }

    async fn spawn(self: &Arc<Self>, p: SpawnParams) -> Result<Value> {
        Ok(self.spawn_agent(p, RunHooks::default()).await?.0)
    }

    pub(crate) async fn spawn_agent(
        self: &Arc<Self>,
        p: SpawnParams,
        hooks: RunHooks,
    ) -> Result<(Value, oneshot::Receiver<Finished>)> {
        let init = self.init()?;
        if p.prompt.trim().is_empty() {
            bail!("prompt must not be empty");
        }
        let defs = self.agents(&init);
        let wanted = p
            .subagent_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(GENERAL_PURPOSE);
        let def = defs
            .iter()
            .find(|d| d.name == wanted)
            .cloned()
            .ok_or_else(|| {
                let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
                anyhow!(
                    "unknown subagent_type \"{wanted}\"; available: {}",
                    names.join(", ")
                )
            })?;
        let mut cwd = security::resolve_cwd(p.cwd.as_deref(), &init.project_cwd)?;

        let id = new_id();
        let dir = registry::dir_for(&init.parent_session_id);
        config::private_dir(&dir)?;
        let pi_sessions = dir.join("pi-sessions");
        config::private_dir(&pi_sessions)?;

        let isolation = p
            .isolation
            .as_deref()
            .or(def.isolation.as_deref())
            .unwrap_or("none");
        let wt = match isolation {
            "worktree" => {
                let (wt, inner) =
                    worktree::create(&cwd, &config::state_root().join("worktrees"), &id).await?;
                cwd = inner;
                Some(wt)
            }
            "none" | "" => None,
            other => bail!("unknown isolation \"{other}\" (use \"worktree\")"),
        };

        let mut fork_note = String::new();
        let (session, session_file) = match &p.fork {
            Some(f) => {
                let dest = pi_sessions.join(format!("{}_{id}.jsonl", config::now_ms()));
                let snap =
                    fork::write_snapshot(&f.session_file, f.leaf_id.as_deref(), &dest, &id, &cwd)
                        .context("fork failed")?;
                fork_note = format!(
                    "fork: {} entries from {}{}\n",
                    snap.entries,
                    f.session_file.display(),
                    if snap.leaf_missing {
                        " (requested leaf not found; used the last entry)"
                    } else {
                        ""
                    }
                );
                (
                    SessionArg::Resume {
                        dir: pi_sessions.clone(),
                        file: dest.clone(),
                    },
                    Some(dest),
                )
            }
            None => (
                SessionArg::New {
                    dir: pi_sessions.clone(),
                    id: id.clone(),
                },
                None,
            ),
        };

        let (provider, model, mut thinking) = self.resolve_model(&init, &def, p.model.as_deref());
        if let Some(t) = p.thinking.as_deref().filter(|t| !t.trim().is_empty()) {
            thinking = Some(t.trim().to_string());
        }
        let model_label = AgentDef {
            provider: provider.clone(),
            model: model.clone(),
            ..AgentDef::general_purpose()
        }
        .model_label();
        let prompt = if p.fork.is_some() {
            format!("{FORK_PREAMBLE}\n\n{}", p.prompt)
        } else {
            p.prompt.clone()
        };
        let description = if p.description.trim().is_empty() {
            def.name.clone()
        } else {
            p.description.trim().to_string()
        };

        let rec = Record {
            id: id.clone(),
            agent_type: def.name.clone(),
            description: description.clone(),
            status: Status::Running,
            model: model_label.clone(),
            cwd: cwd.clone(),
            parent_session: init.parent_session_id.clone(),
            session_file,
            forked: p.fork.is_some(),
            worktree: wt,
            started_at: config::now_ms(),
            finished_at: None,
            usage: Usage::default(),
            report: None,
            error: None,
            pid: None,
            runs: 1,
            origin: hooks.origin.clone(),
        };
        registry::save(&dir, &rec)?;
        let log = registry::log_path(&dir, &id);
        registry::append_log(
            &log,
            &format!(
                "━━ {} · {} · {}{}\ncwd {}\n{}\n{}\n",
                def.name,
                model_label.as_deref().unwrap_or("default model"),
                description,
                if p.fork.is_some() { " · fork" } else { "" },
                cwd.display(),
                fork_note,
                p.prompt.trim()
            ),
        );

        let spec = runner::RunSpec {
            pi_command: init.pi_command.clone(),
            cwd,
            session,
            provider,
            model,
            thinking,
            tools: def.tools.clone(),
            system_prompt_file: Some(Self::write_system_prompt(&dir, &id, &def)?),
            extensions: self
                .config
                .subagent_extensions
                .iter()
                .map(|e| config::expand_tilde(e))
                .collect(),
            env: self.base_env(&init),
            prompt,
            log,
        };
        let rx = self.start(rec, dir, spec, &def.name, hooks).await;
        Ok((
            json!({ "id": id, "agentType": def.name, "model": model_label }),
            rx,
        ))
    }

    async fn send(self: &Arc<Self>, p: SendParams) -> Result<Value> {
        Ok(self
            .send_agent(&p.id, p.message, RunHooks::default())
            .await?
            .0)
    }

    pub(crate) async fn send_agent(
        self: &Arc<Self>,
        id: &str,
        message: String,
        hooks: RunHooks,
    ) -> Result<(Value, oneshot::Receiver<Finished>)> {
        let p = SendParams {
            id: id.to_string(),
            message,
        };
        let init = self.init()?;
        let (mut rec, dir) =
            registry::find(&p.id).ok_or_else(|| anyhow!("no agent with id {}", p.id))?;
        if self.running.lock().unwrap().contains_key(&rec.id) {
            bail!(
                "agent {} is still running; wait for its report or stop it first",
                rec.id
            );
        }
        let pi_sessions = dir.join("pi-sessions");
        let file = rec
            .session_file
            .clone()
            .filter(|f| f.exists())
            .or_else(|| registry::find_session_file(&pi_sessions, &rec.id))
            .ok_or_else(|| {
                anyhow!(
                    "session for agent {} not found; start a new agent instead",
                    rec.id
                )
            })?;
        let defs = self.agents(&init);
        let def = defs
            .iter()
            .find(|d| d.name == rec.agent_type)
            .cloned()
            .unwrap_or_else(AgentDef::general_purpose);
        let (provider, model, thinking) = match rec.model.as_deref() {
            Some(label) if def.model.is_none() => {
                let (p, m) = split_model(label);
                (
                    p,
                    m,
                    def.thinking
                        .clone()
                        .or_else(|| init.parent_thinking.clone()),
                )
            }
            _ => self.resolve_model(&init, &def, None),
        };
        let cwd = if rec.cwd.is_dir() {
            rec.cwd.clone()
        } else {
            init.project_cwd.clone()
        };

        rec.status = Status::Running;
        rec.runs += 1;
        rec.report = None;
        rec.error = None;
        rec.finished_at = None;
        rec.session_file = Some(file.clone());
        registry::save(&dir, &rec)?;
        let log = registry::log_path(&dir, &rec.id);
        registry::append_log(
            &log,
            &format!("\n━━ follow-up #{}\n{}\n", rec.runs, p.message.trim()),
        );

        let spec = runner::RunSpec {
            pi_command: init.pi_command.clone(),
            cwd,
            session: SessionArg::Resume {
                dir: pi_sessions,
                file,
            },
            provider,
            model,
            thinking,
            tools: def.tools.clone(),
            system_prompt_file: Some(Self::write_system_prompt(&dir, &rec.id, &def)?),
            extensions: self
                .config
                .subagent_extensions
                .iter()
                .map(|e| config::expand_tilde(e))
                .collect(),
            env: self.base_env(&init),
            prompt: p.message,
            log,
        };
        let id = rec.id.clone();
        let label = rec.agent_type.clone();
        let rx = self.start(rec, dir, spec, &label, hooks).await;
        Ok((json!({ "id": id }), rx))
    }

    async fn start(
        self: &Arc<Self>,
        rec: Record,
        dir: PathBuf,
        spec: runner::RunSpec,
        label: &str,
        hooks: RunHooks,
    ) -> oneshot::Receiver<Finished> {
        let (done_tx, done_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        self.running.lock().unwrap().insert(rec.id.clone(), stop_tx);

        let mut pane = None;
        if self.config.rex_panes {
            if let Some(loc) = rex::location() {
                let cmd = vec![
                    self.self_exe.to_string_lossy().into_owned(),
                    "tail".into(),
                    rec.id.clone(),
                    "--linger".into(),
                    self.config.rex_linger_secs.to_string(),
                    "--dir".into(),
                    dir.to_string_lossy().into_owned(),
                ];
                pane = self
                    .panes
                    .lock()
                    .await
                    .open(&loc, &format!("{label} · {}", &rec.id[..6]), &cmd)
                    .await
                    .map(|b| (loc, b));
            }
        }

        let me = self.clone();
        tokio::spawn(async move {
            me.run_task(rec, dir, spec, stop_rx, pane, (hooks, done_tx))
                .await
        });
        done_rx
    }

    async fn run_task(
        self: Arc<Self>,
        mut rec: Record,
        dir: PathBuf,
        spec: runner::RunSpec,
        stop_rx: watch::Receiver<bool>,
        pane: Option<(rex::Location, String)>,
        (hooks, done_tx): (RunHooks, oneshot::Sender<Finished>),
    ) {
        let log = spec.log.clone();
        let permit = self.sem.clone().acquire_owned().await.ok();
        let outcome = if *stop_rx.borrow() {
            runner::Outcome {
                stopped: true,
                ..Default::default()
            }
        } else {
            let (ptx, mut prx) = mpsc::unbounded_channel::<Progress>();
            let out = self.out.clone();
            let agent = rec.id.clone();
            let tap = hooks.usage_tap.clone();
            let quiet = hooks.quiet;
            let fwd = tokio::spawn(async move {
                while let Some(p) = prx.recv().await {
                    let ev = match p {
                        Progress::Tool { name, summary } => {
                            json!({"event": "progress", "agent": agent, "tool": name, "summary": summary})
                        }
                        Progress::Usage(u) => {
                            if let Some(tap) = &tap {
                                let _ = tap.send((agent.clone(), u.clone()));
                            }
                            json!({"event": "progress", "agent": agent, "usage": u})
                        }
                    };
                    if !quiet {
                        let _ = out.send(ev);
                    }
                }
            });
            let mut pid_rec = rec.clone();
            let pid_dir = dir.clone();
            let outcome = runner::run(spec, ptx, stop_rx, move |pid| {
                pid_rec.pid = Some(pid);
                let _ = registry::save(&pid_dir, &pid_rec);
            })
            .await;
            let _ = fwd.await;
            outcome
        };
        drop(permit);

        rec.pid = None;
        rec.finished_at = Some(config::now_ms());
        rec.usage.add(&outcome.usage);
        if let Some(m) = &outcome.model {
            if rec.model.is_none() {
                rec.model = Some(m.clone());
            }
        }
        rec.status = if outcome.stopped {
            Status::Stopped
        } else if outcome.succeeded() {
            Status::Done
        } else {
            Status::Failed
        };
        rec.error = outcome.error.clone();
        rec.report = Some(outcome.final_text.clone()).filter(|t| !t.trim().is_empty());
        if rec.session_file.is_none() {
            rec.session_file = registry::find_session_file(&dir.join("pi-sessions"), &rec.id);
        }
        if let Some(wt) = rec.worktree.as_mut() {
            if wt.path.exists() {
                if let Err(e) = worktree::finish(wt).await {
                    wt.kept = true;
                    registry::append_log(&log, &format!("✗ worktree cleanup: {e}"));
                }
            }
        }
        let _ = registry::save(&dir, &rec);
        self.index_report(&rec, &hooks, &log).await;
        registry::append_log(
            &log,
            &match rec.status {
                Status::Done => "\n■ done".to_string(),
                Status::Stopped => "\n■ stopped".to_string(),
                _ => format!(
                    "\n■ failed: {}",
                    rec.error.as_deref().unwrap_or("unknown error")
                ),
            },
        );

        let body = match (&rec.report, rec.status) {
            (Some(r), Status::Done) => r.clone(),
            (Some(r), _) => format!(
                "{}\n\n[agent {}: {}]",
                r,
                rec.status.as_str(),
                rec.error.as_deref().unwrap_or("")
            ),
            (None, Status::Stopped) => "Agent was stopped before it produced a report.".to_string(),
            (None, _) => format!(
                "Agent {} without a report: {}",
                rec.status.as_str(),
                rec.error.as_deref().unwrap_or("unknown error")
            ),
        };
        if !hooks.quiet {
            self.emit(json!({
                "event": "done",
                "agent": rec.id,
                "status": rec.status,
                "agentType": rec.agent_type,
                "description": rec.description,
                "report": cap(&body, self.config.report_cap_bytes, &rec.id),
                "footer": footer(&rec),
                "usage": rec.usage,
                "worktree": rec.worktree,
            }));
        }
        self.running.lock().unwrap().remove(&rec.id);
        let _ = done_tx.send(Finished {
            rec: rec.clone(),
            body,
            run_usage: outcome.usage.clone(),
        });

        if let Some((loc, block)) = pane {
            let me = self.clone();
            let linger = self.config.rex_linger_secs;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(linger + 2)).await;
                me.panes.lock().await.forget(&block);
                rex::close(&loc, &[block]).await;
            });
        }
    }

    fn status(&self, p: IdParams) -> Result<Value> {
        if let Some(id) = p.id {
            let (rec, _) = registry::find(&id).ok_or_else(|| anyhow!("no agent with id {id}"))?;
            return Ok(json!({ "agent": rec, "footer": footer(&rec) }));
        }
        let init = self.init()?;
        let dir = registry::dir_for(&init.parent_session_id);
        let mut recs: Vec<Value> = registry::load_all_in(dir.parent().unwrap_or(&dir))
            .into_iter()
            .filter(|(_, d)| d == &dir)
            .map(|(r, _)| {
                json!({
                    "id": r.id, "agentType": r.agent_type, "description": r.description, "status": r.status,
                    "model": r.model, "usage": r.usage, "startedAt": r.started_at, "finishedAt": r.finished_at,
                    "worktree": r.worktree,
                })
            })
            .collect();
        recs.truncate(50);
        Ok(json!(recs))
    }

    pub(crate) fn stop(&self, id: &str) -> Result<Value> {
        let running = self.running.lock().unwrap();
        let mut hits = running
            .iter()
            .filter(|(k, _)| k.as_str() == id || k.starts_with(id));
        let (key, tx) = hits
            .next()
            .ok_or_else(|| anyhow!("agent {id} is not running"))?;
        if hits.next().is_some() {
            bail!("id prefix {id} is ambiguous");
        }
        let _ = tx.send(true);
        Ok(json!({ "id": key, "stopping": true }))
    }

    fn stop_all(&self) {
        for ctl in self.workflows.lock().unwrap().values() {
            ctl.cancel();
        }
        for ops in self.code_runs.lock().unwrap().values() {
            ops.stop();
        }
        for tx in self.running.lock().unwrap().values() {
            let _ = tx.send(true);
        }
    }
}

pub async fn serve() -> Result<()> {
    let config = config::load();

    // Start background OpenRouter balance refresh if API key is available
    let _balance_refresh = start_openrouter_balance_refresh();

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let shared = Arc::new(Shared {
        out: tx.clone(),
        sem: Arc::new(Semaphore::new(config.max_concurrent.max(1))),
        config,
        init: Mutex::new(None),
        running: Mutex::new(HashMap::new()),
        panes: tokio::sync::Mutex::new(rex::Panes::default()),
        self_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pi-agents")),
        workflows: Mutex::new(HashMap::new()),
        code_runs: Mutex::new(HashMap::new()),
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx
                    .send(json!({"id": null, "error": {"message": format!("invalid JSON: {e}")}}));
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        if method == "shutdown" {
            let _ = tx.send(json!({"id": id, "result": {"ok": true}}));
            break;
        }
        let s = shared.clone();
        tokio::spawn(async move {
            let msg = match s.dispatch(&method, params).await {
                Ok(result) => json!({"id": id, "result": result}),
                Err(e) => json!({"id": id, "error": {"message": format!("{e:#}")}}),
            };
            s.emit(msg);
        });
    }

    // pi went away (or asked us to stop): stop children and give them time to exit.
    shared.stop_all();
    for _ in 0..80 {
        if shared.running.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Some(loc) = rex::location() {
        let blocks = shared.panes.lock().await.take_all();
        rex::close(&loc, &blocks).await;
    }
    drop(shared);
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::WorktreeInfo;
    use std::time::Instant;

    #[test]
    fn status_line_formats_running_agent() {
        let rec = Record {
            id: "abc123".into(),
            agent_type: "implementor".into(),
            description: "Add feature X".into(),
            status: Status::Running,
            model: Some("openrouter/nvidia/x".into()),
            cwd: "/tmp".into(),
            parent_session: "parent".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: 0,
            finished_at: None,
            usage: Usage {
                input: 1000,
                output: 500,
                cache_read: 200,
                cache_write: 50,
                cost: 0.0012,
                turns: 3,
            },
            report: None,
            error: None,
            pid: Some(12345),
            runs: 1,
            origin: None,
        };
        let line = status_line(&rec);
        assert!(line.contains("implementor"));
        assert!(line.contains("openrouter/nvidia/x"));
        assert!(line.contains("3 turns"));
        assert!(line.contains("↑1200 (R200)"));
        assert!(line.contains("↓500"));
        assert!(line.contains("W50"));
        assert!(line.contains("$0.0012"));
    }

    #[test]
    fn status_line_handles_minimal_usage() {
        let rec = Record {
            id: "abc123".into(),
            agent_type: "explore".into(),
            description: "Search for Y".into(),
            status: Status::Running,
            model: None,
            cwd: "/tmp".into(),
            parent_session: "parent".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: 0,
            finished_at: None,
            usage: Usage::default(),
            report: None,
            error: None,
            pid: None,
            runs: 1,
            origin: None,
        };
        let line = status_line(&rec);
        assert!(line.contains("explore"));
        assert!(line.contains("default model"));
        // Should not contain token/cost info when zero
        assert!(!line.contains("turns"));
        assert!(!line.contains("↑"));
        assert!(!line.contains("$"));
    }

    #[test]
    fn status_line_includes_worktree() {
        let rec = Record {
            id: "abc123".into(),
            agent_type: "implementor".into(),
            description: "Add feature".into(),
            status: Status::Running,
            model: Some("openrouter/gpt-4".into()),
            cwd: "/tmp".into(),
            parent_session: "parent".into(),
            session_file: None,
            forked: false,
            worktree: Some(WorktreeInfo {
                path: "/tmp/worktree".into(),
                branch: "pi-agents/abc123".into(),
                repo_root: "/tmp".into(),
                base: "abcdef123456".into(),
                kept: false,
            }),
            started_at: 0,
            finished_at: None,
            usage: Usage {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 0,
                cost: 0.0001,
                turns: 1,
            },
            report: None,
            error: None,
            pid: Some(12345),
            runs: 1,
            origin: None,
        };
        let line = status_line(&rec);
        assert!(line.contains("wt: pi-agents/abc123"));
    }

    #[test]
    fn status_line_includes_openrouter_balance() {
        // Set up a cached balance
        *get_balance_cache().lock().unwrap() = OpenRouterBalance {
            credits_remaining: Some(15.50),
            credits_used: Some(5.0),
            credits_limit: Some(20.50),
            last_fetched: Some(Instant::now()),
            ..Default::default()
        };

        let rec = Record {
            id: "abc123".into(),
            agent_type: "implementor".into(),
            description: "Add feature".into(),
            status: Status::Running,
            model: Some("openrouter/nvidia/x".into()),
            cwd: "/tmp".into(),
            parent_session: "parent".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: 0,
            finished_at: None,
            usage: Usage {
                input: 1000,
                output: 500,
                cache_read: 200,
                cache_write: 50,
                cost: 0.0012,
                turns: 3,
            },
            report: None,
            error: None,
            pid: Some(12345),
            runs: 1,
            origin: None,
        };
        let line = status_line(&rec);
        assert!(line.contains("implementor"));
        assert!(line.contains("openrouter/nvidia/x"));
        assert!(line.contains("OR: $15.50"));
        assert!(line.contains("76%")); // 15.50/20.50 ≈ 76%
    }

    #[test]
    fn status_line_excludes_balance_for_non_openrouter() {
        // Set up a cached balance
        *get_balance_cache().lock().unwrap() = OpenRouterBalance {
            credits_remaining: Some(15.50),
            credits_used: Some(5.0),
            credits_limit: Some(20.50),
            last_fetched: Some(Instant::now()),
            ..Default::default()
        };

        let rec = Record {
            id: "abc123".into(),
            agent_type: "implementor".into(),
            description: "Add feature".into(),
            status: Status::Running,
            model: Some("anthropic/claude-3.5-sonnet".into()),
            cwd: "/tmp".into(),
            parent_session: "parent".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: 0,
            finished_at: None,
            usage: Usage::default(),
            report: None,
            error: None,
            pid: None,
            runs: 1,
            origin: None,
        };
        let line = status_line(&rec);
        assert!(line.contains("implementor"));
        assert!(line.contains("anthropic/claude-3.5-sonnet"));
        assert!(!line.contains("OR:"));
    }

    #[test]
    fn splits_model_specs() {
        assert_eq!(
            split_model("openrouter/nvidia/x"),
            (Some("openrouter".into()), Some("nvidia/x".into()))
        );
        assert_eq!(split_model("gpt-5"), (None, Some("gpt-5".into())));
    }

    #[test]
    fn caps_on_char_boundary() {
        let s = "привет мир";
        let c = cap(s, 3, "id1");
        assert!(c.starts_with("п"));
        assert!(c.contains("pi-agents logs id1"));
        assert_eq!(cap("short", 100, "x"), "short");
    }
}

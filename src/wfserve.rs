//! Protocol methods for workflows and code mode (`code_run`, `code_stop`): `list_workflows`, `run_workflow`, `workflow_status`,
//! `workflow_stop`, and the [`Host`] that lets the engine start agents through the
//! normal spawn path (same agents, models, worktrees and Rex panes).
//!
//! Events: `{"event": "workflow_progress", "run", "step", "status", "cost"}` while it
//! runs, then `{"event": "workflow_done", "run", "workflow", "status", "output",
//! "error", "cost", "footer"}`.

use crate::agents::GENERAL_PURPOSE;
use crate::config;
use crate::memory;
use crate::registry::{Origin, Status};
use crate::server::{cap, new_id, with_memory, Init, RunHooks, Shared, SpawnParams};
use crate::workflow::def::Workflow;
use crate::workflow::discover::{self, Entry};
use crate::workflow::engine::{AgentOut, AgentReq, BoxFut, Ctl, Engine, Host, UsageTap};
use crate::workflow::state::{self, RunState};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub inputs: Option<Map<String, Value>>,
    /// Run id to resume: finished steps are reused.
    #[serde(default)]
    pub resume: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunIdParams {
    #[serde(default, alias = "id")]
    pub run_id: Option<String>,
}

struct SharedHost {
    s: Arc<Shared>,
    init: Init,
    origin: Origin,
}

fn to_out(f: crate::server::Finished) -> AgentOut {
    AgentOut {
        id: f.rec.id.clone(),
        ok: f.rec.status == Status::Done,
        status: f.rec.status.as_str().to_string(),
        text: f.body,
        cost: f.run_usage.cost,
        worktree: f.rec.worktree.as_ref().map(|w| json!(w)),
    }
}

impl Host for SharedHost {
    fn run_agent(&self, req: AgentReq, tap: UsageTap) -> BoxFut<Result<AgentOut>> {
        let s = self.s.clone();
        let started = req.started.clone();
        let origin = self.origin.clone();
        Box::pin(async move {
            let p = SpawnParams {
                description: req.description,
                prompt: req.prompt,
                subagent_type: Some(req.agent.unwrap_or_else(|| GENERAL_PURPOSE.to_string())),
                fork: None,
                isolation: req.isolation,
                cwd: req.cwd,
                model: req.model,
                thinking: req.thinking,
            };
            let hooks = RunHooks {
                quiet: true,
                usage_tap: Some(tap),
                origin: Some(origin),
            };
            let (info, rx) = s.spawn_agent(p, hooks).await?;
            if let (Some(st), Some(id)) = (started, info["id"].as_str()) {
                let _ = st.send(id.to_string());
            }
            Ok(to_out(
                rx.await.context("agent task ended without a result")?,
            ))
        })
    }

    fn resume_agent(&self, id: String, message: String, tap: UsageTap) -> BoxFut<Result<AgentOut>> {
        let s = self.s.clone();
        let origin = self.origin.clone();
        Box::pin(async move {
            let hooks = RunHooks {
                quiet: true,
                usage_tap: Some(tap),
                origin: Some(origin),
            };
            let (_, rx) = s.send_agent(&id, message, hooks).await?;
            Ok(to_out(
                rx.await.context("agent task ended without a result")?,
            ))
        })
    }

    fn stop_agent(&self, id: &str) {
        let _ = self.s.stop(id);
    }

    fn project_dir(&self) -> PathBuf {
        self.init.project_cwd.clone()
    }

    fn shell_env(&self) -> Vec<(String, String)> {
        self.s.base_env(&self.init)
    }

    fn memory_search(&self, mut q: memory::Query) -> BoxFut<Result<Vec<memory::Hit>>> {
        q.project = Some(memory::project_key(&self.init.project_cwd));
        Box::pin(with_memory(move |m| m.search(&q)))
    }
}

/// Memory title for a finished run: the workflow name and its main input.
fn run_title(wf: &Workflow, inputs: &Value) -> String {
    let text = |k: &String| {
        inputs
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    let required = wf.inputs.iter().filter(|(_, d)| d.required).map(|(k, _)| k);
    let main = required.chain(wf.inputs.keys()).find_map(text);
    match main {
        Some(t) => format!("{}: {t}", wf.name),
        None => wf.name.clone(),
    }
}

/// Kept worktrees anywhere in the step results, so the main agent can review them.
fn kept_worktrees(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(wt) = m.get("worktree") {
                if wt.get("kept").and_then(Value::as_bool) == Some(true) {
                    out.push(format!(
                        "{} (branch {})",
                        wt.get("path").and_then(Value::as_str).unwrap_or("?"),
                        wt.get("branch").and_then(Value::as_str).unwrap_or("?")
                    ));
                }
            }
            for (k, child) in m {
                if k != "worktree" {
                    kept_worktrees(child, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|c| kept_worktrees(c, out)),
        _ => {}
    }
}

fn footer(st: &RunState) -> String {
    format!(
        "{} · {} · {} · {} steps · ${:.4}",
        st.run_id,
        st.workflow,
        st.status,
        st.steps.len(),
        st.cost
    )
}

fn summary(st: &RunState) -> Value {
    json!({
        "runId": st.run_id, "workflow": st.workflow, "status": st.status, "cost": st.cost,
        "startedAt": st.started_at, "finishedAt": st.finished_at, "error": st.error,
        "steps": st.steps.iter().map(|(k, v)| json!({
            "id": k, "status": v.get("status").cloned().unwrap_or(Value::Null)
        })).collect::<Vec<_>>(),
    })
}

impl Shared {
    fn workflow_dirs(&self, init: &Init) -> Vec<(PathBuf, &'static str)> {
        let bundled = init.bundled_workflows_dir.clone().or_else(|| {
            init.bundled_agents_dir
                .as_ref()
                .and_then(|a| a.parent().map(|p| p.join("workflows")))
        });
        let user = config::agent_dir().join("workflows");
        let project = init.project_trusted.then_some(init.project_cwd.as_path());
        discover::search_dirs(bundled.as_deref(), &user, project)
    }

    fn find_workflow(&self, init: &Init, name: &str) -> Result<(Entry, Workflow)> {
        let (all, broken) = discover::discover(&self.workflow_dirs(init));
        if let Some(hit) = all.into_iter().find(|(e, _)| e.name == name) {
            return Ok(hit);
        }
        let mut msg = format!("no workflow named \"{name}\"");
        if let Some(b) = broken
            .iter()
            .find(|b| b.path.file_stem().and_then(|s| s.to_str()) == Some(name))
        {
            msg.push_str(&format!(
                "; {} failed to load: {}",
                b.path.display(),
                b.error
            ));
        }
        bail!(msg)
    }

    pub(crate) fn list_workflows(&self) -> Result<Value> {
        let init = self.init()?;
        let (all, broken) = discover::discover(&self.workflow_dirs(&init));
        let entries: Vec<Entry> = all.into_iter().map(|(e, _)| e).collect();
        Ok(json!({ "workflows": entries, "broken": broken }))
    }

    pub(crate) async fn run_workflow(self: &Arc<Self>, p: RunParams) -> Result<Value> {
        Ok(self.start_workflow(p, false).await?.0)
    }

    /// Start a run. The receiver gets the `workflow_done` payload. `quiet` runs (started
    /// from code mode) send no events to the shim.
    pub(crate) async fn start_workflow(
        self: &Arc<Self>,
        p: RunParams,
        quiet: bool,
    ) -> Result<(Value, oneshot::Receiver<Value>)> {
        let init = self.init()?;
        let prior_state = match &p.resume {
            Some(id) => Some(state::load(id).ok_or_else(|| anyhow!("no workflow run {id}"))?),
            None => None,
        };
        let name = p
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| prior_state.as_ref().map(|s| s.workflow.clone()))
            .ok_or_else(|| anyhow!("name is required"))?;
        let (entry, wf) = self.find_workflow(&init, name.trim())?;
        let names: Vec<String> = self.agents(&init).into_iter().map(|d| d.name).collect();
        wf.validate(&names)
            .with_context(|| format!("workflow {} ({})", wf.name, entry.path.display()))?;
        let text = std::fs::read_to_string(&entry.path)?;
        let hash = state::hash(&text);

        let (inputs, prior, base_cost) = match &prior_state {
            Some(ps) => {
                if ps.workflow != wf.name {
                    bail!("run {} belongs to workflow {}", ps.run_id, ps.workflow);
                }
                if ps.hash != hash {
                    bail!(
                        "workflow file {} changed since run {}; start a new run instead of resuming",
                        entry.path.display(),
                        ps.run_id
                    );
                }
                if self.workflows.lock().unwrap().contains_key(&ps.run_id) {
                    bail!("run {} is still running", ps.run_id);
                }
                let inputs = match &p.inputs {
                    Some(given) => wf.resolve_inputs(given)?,
                    None => ps.inputs.clone(),
                };
                (inputs, ps.steps.clone(), ps.cost)
            }
            None => (
                wf.resolve_inputs(&p.inputs.clone().unwrap_or_default())?,
                Map::new(),
                0.0,
            ),
        };

        let run_id = format!("wf-{}", &new_id()[..8]);
        let st = RunState {
            run_id: run_id.clone(),
            workflow: wf.name.clone(),
            path: entry.path.clone(),
            hash,
            parent_session: init.parent_session_id.clone(),
            inputs: inputs.clone(),
            status: "running".into(),
            steps: Map::new(),
            cost: base_cost,
            started_at: config::now_ms(),
            finished_at: None,
            output: None,
            error: None,
            resumed_from: prior_state.as_ref().map(|s| s.run_id.clone()),
        };
        state::save(&st)?;

        let host: Arc<dyn Host> = Arc::new(SharedHost {
            s: self.clone(),
            init: init.clone(),
            origin: Origin {
                workflow: wf.name.clone(),
                run_id: run_id.clone(),
            },
        });
        let ctl = Ctl::new(
            host.clone(),
            wf.budget.as_ref().map(|b| b.max_usd),
            base_cost,
        );
        self.workflows
            .lock()
            .unwrap()
            .insert(run_id.clone(), ctl.clone());
        let out = self.out.clone();
        let emit = Arc::new(move |v: Value| {
            if !quiet {
                let _ = out.send(v);
            }
        });
        let (done_tx, done_rx) = oneshot::channel();
        let engine = Arc::new(Engine::new(host, ctl, run_id.clone(), &wf, emit));
        let me = self.clone();
        let rid = run_id.clone();
        let remember = self.config.memory_auto_index.then(|| memory::NewEntry {
            project: memory::project_key(&init.project_cwd),
            kind: "workflow".into(),
            title: run_title(&wf, &inputs),
            body: String::new(),
            source: run_id.clone(),
        });
        tokio::spawn(async move {
            let st = Arc::new(Mutex::new(st));
            let st2 = st.clone();
            let outcome = engine
                .run(&wf, inputs, prior, move |steps, cost| {
                    let mut s = st2.lock().unwrap();
                    s.steps = steps.clone();
                    s.cost = cost;
                    let _ = state::save(&s);
                })
                .await;
            let final_state = {
                let mut s = st.lock().unwrap();
                s.steps = outcome.steps.clone();
                s.status = outcome.status.clone();
                s.cost = outcome.cost;
                s.output = Some(outcome.output.clone());
                s.error = outcome.error.clone();
                s.finished_at = Some(config::now_ms());
                let _ = state::save(&s);
                s.clone()
            };
            state::prune_in(&state::runs_dir());
            me.workflows.lock().unwrap().remove(&rid);
            if let Some(mut entry) = remember.filter(|_| final_state.status == "done") {
                entry.body = outcome.output.clone();
                if !entry.body.trim().is_empty() {
                    if let Err(e) = with_memory(move |m| m.add(&entry)).await {
                        eprintln!("pi-agents: cannot store workflow output in memory: {e:#}");
                    }
                }
            }

            let mut kept = Vec::new();
            kept_worktrees(&Value::Object(final_state.steps.clone()), &mut kept);
            let mut text = outcome.output.clone();
            if text.trim().is_empty() {
                text = "(workflow produced no output)".into();
            }
            if !kept.is_empty() {
                text.push_str(&format!(
                    "\n\nWorktrees kept for review:\n- {}",
                    kept.join("\n- ")
                ));
            }
            if final_state.status != "done" {
                text.push_str(&format!(
                    "\n\n[workflow {}: {}]\nResume with run_workflow resume={} after fixing the cause.",
                    final_state.status,
                    final_state.error.as_deref().unwrap_or(""),
                    rid
                ));
            }
            let done = json!({
                "event": "workflow_done",
                "run": rid,
                "workflow": final_state.workflow,
                "status": final_state.status,
                "output": cap(&text, me.config.report_cap_bytes, &rid),
                "error": final_state.error,
                "cost": final_state.cost,
                "footer": footer(&final_state),
            });
            if !quiet {
                let _ = me.out.send(done.clone());
            }
            let _ = done_tx.send(done);
        });
        Ok((json!({ "runId": run_id, "workflow": name }), done_rx))
    }

    pub(crate) fn workflow_status(&self, p: RunIdParams) -> Result<Value> {
        if let Some(id) = p.run_id {
            let st = state::load(&id).ok_or_else(|| anyhow!("no workflow run {id}"))?;
            return Ok(json!({ "run": summary(&st), "output": st.output, "footer": footer(&st) }));
        }
        let init = self.init()?;
        let runs: Vec<Value> = state::list()
            .iter()
            .filter(|s| s.parent_session == init.parent_session_id)
            .take(20)
            .map(summary)
            .collect();
        Ok(json!(runs))
    }

    pub(crate) fn workflow_stop(&self, p: RunIdParams) -> Result<Value> {
        let id = p.run_id.ok_or_else(|| anyhow!("runId is required"))?;
        let ctl = self
            .workflows
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("workflow run {id} is not running"))?;
        ctl.cancel();
        Ok(json!({ "runId": id, "stopping": true }))
    }
}

impl Shared {
    pub(crate) async fn code_run(
        self: &Arc<Self>,
        p: crate::codemode::CodeParams,
    ) -> Result<Value> {
        use crate::codemode::{self, Ops, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS};
        let init = self.init()?;
        if p.script.trim().is_empty() {
            bail!("script must not be empty");
        }
        let root = init.project_cwd.canonicalize()?;
        let cwd = crate::security::resolve_cwd(p.cwd.as_deref(), &init.project_cwd)?;
        let run_id = p
            .run_id
            .clone()
            .unwrap_or_else(|| format!("code-{}", &new_id()[..8]));
        let host: Arc<dyn Host> = Arc::new(SharedHost {
            s: self.clone(),
            init: init.clone(),
            origin: Origin {
                workflow: "code".into(),
                run_id: run_id.clone(),
            },
        });
        let ops = Arc::new(Ops::new(
            root,
            cwd,
            Some(host),
            Some(Arc::new(SharedWorkflows(self.clone()))),
            tokio::runtime::Handle::current(),
            self.config.code_exec,
        ));
        if self.code_runs.lock().unwrap().contains_key(&run_id) {
            bail!("code run {run_id} is already running");
        }
        self.code_runs
            .lock()
            .unwrap()
            .insert(run_id.clone(), ops.clone());
        let timeout = std::time::Duration::from_millis(
            p.timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(100, MAX_TIMEOUT_MS),
        );
        let cap = self.config.code_output_cap_bytes;
        let script = p.script;
        let res = tokio::task::spawn_blocking(move || codemode::run(&script, ops, timeout, cap))
            .await
            .map_err(|e| anyhow!("code mode crashed: {e}"));
        self.code_runs.lock().unwrap().remove(&run_id);
        Ok(json!(res?))
    }

    pub(crate) fn code_stop(&self, p: RunIdParams) -> Result<Value> {
        let id = p.run_id.ok_or_else(|| anyhow!("runId is required"))?;
        let ops = self
            .code_runs
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("code run {id} is not running"))?;
        ops.stop();
        Ok(json!({ "runId": id, "stopping": true }))
    }
}

/// Lets code mode start workflows through the normal run path.
struct SharedWorkflows(Arc<Shared>);

impl crate::codemode::WorkflowRunner for SharedWorkflows {
    fn start(
        &self,
        name: String,
        inputs: Map<String, Value>,
    ) -> BoxFut<Result<(String, oneshot::Receiver<Value>)>> {
        let s = self.0.clone();
        Box::pin(async move {
            let p = RunParams {
                name: Some(name),
                inputs: Some(inputs),
                resume: None,
            };
            let (info, rx) = s.start_workflow(p, true).await?;
            let id = info["runId"].as_str().unwrap_or("").to_string();
            Ok((id, rx))
        })
    }

    fn stop(&self, run_id: &str) {
        let _ = self.0.workflow_stop(RunIdParams {
            run_id: Some(run_id.to_string()),
        });
    }
}

//! Runs a workflow: steps in order, `parallel`/`foreach` concurrently, loops with gates,
//! schema repair, and a cost budget that stops live agents when it is exceeded.
//!
//! Agents are started through [`Host`], so the engine can be tested without pi.

use super::def::{Kind, Step, Workflow, DEFAULT_FOREACH_LIMIT};
use super::{schema, template};
use crate::registry::Usage;
use anyhow::Result;
use futures::future::join_all;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, Semaphore};

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
pub type UsageTap = mpsc::UnboundedSender<(String, Usage)>;
/// Receives an agent's id as soon as it has been started (before it reports usage).
pub type StartTap = mpsc::UnboundedSender<String>;

/// Bytes of shell output kept (the tail, where test failures usually are).
pub const SHELL_OUTPUT_CAP: usize = 20 * 1024;
pub const DEFAULT_SHELL_TIMEOUT: u64 = 600;
const SCHEMA_REPAIRS: usize = 2;

#[derive(Debug, Clone, Default)]
pub struct AgentReq {
    pub agent: Option<String>,
    pub prompt: String,
    pub description: String,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub isolation: Option<String>,
    pub cwd: Option<String>,
    /// The host sends the new agent's id here right after starting it.
    pub started: Option<StartTap>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentOut {
    pub id: String,
    pub ok: bool,
    pub status: String,
    pub text: String,
    /// Cost of this run only.
    pub cost: f64,
    pub worktree: Option<Value>,
}

pub trait Host: Send + Sync + 'static {
    fn run_agent(&self, req: AgentReq, tap: UsageTap) -> BoxFut<Result<AgentOut>>;
    fn resume_agent(&self, id: String, message: String, tap: UsageTap) -> BoxFut<Result<AgentOut>>;
    fn stop_agent(&self, id: &str);
    fn project_dir(&self) -> PathBuf;
    fn shell_env(&self) -> Vec<(String, String)>;
    /// Search local memory for the project. Hosts without memory find nothing.
    fn memory_search(&self, q: crate::memory::Query) -> BoxFut<Result<Vec<crate::memory::Hit>>> {
        let _ = q;
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Why a run ended early. Carried through `anyhow` and found again with `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    Stopped,
    Budget,
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Abort::Stopped => write!(f, "workflow stopped"),
            Abort::Budget => write!(f, "budget exhausted"),
        }
    }
}

impl std::error::Error for Abort {}

struct Slot {
    agent: Option<String>,
    cost: f64,
    done: bool,
}

/// Run-wide control: cancellation, budget, and the agents currently running.
pub struct Ctl {
    host: Arc<dyn Host>,
    max_usd: Option<f64>,
    cancelled: AtomicBool,
    exhausted: AtomicBool,
    base_cost: f64,
    slots: Mutex<Vec<Slot>>,
}

impl Ctl {
    pub fn new(host: Arc<dyn Host>, max_usd: Option<f64>, base_cost: f64) -> Arc<Self> {
        Arc::new(Self {
            host,
            max_usd,
            cancelled: AtomicBool::new(false),
            exhausted: AtomicBool::new(false),
            base_cost,
            slots: Mutex::new(Vec::new()),
        })
    }

    pub fn spent(&self) -> f64 {
        self.base_cost
            + self
                .slots
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.cost)
                .sum::<f64>()
    }

    fn open_slot(self: &Arc<Self>, known: Option<String>) -> (usize, UsageTap, StartTap) {
        let idx = {
            let mut slots = self.slots.lock().unwrap();
            slots.push(Slot {
                agent: known,
                cost: 0.0,
                done: false,
            });
            slots.len() - 1
        };
        let (stx, mut srx) = mpsc::unbounded_channel::<String>();
        let me = self.clone();
        tokio::spawn(async move {
            if let Some(agent) = srx.recv().await {
                me.slots.lock().unwrap()[idx].agent = Some(agent.clone());
                // Stopped or over budget between the gate and the start: stop it now.
                if me.abort_reason().is_some() {
                    me.host.stop_agent(&agent);
                }
            }
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Usage)>();
        let me = self.clone();
        tokio::spawn(async move {
            while let Some((agent, u)) = rx.recv().await {
                {
                    let mut slots = me.slots.lock().unwrap();
                    let s = &mut slots[idx];
                    s.agent = Some(agent);
                    s.cost = s.cost.max(u.cost);
                }
                me.check_budget();
            }
        });
        (idx, tx, stx)
    }

    fn close_slot(&self, idx: usize, cost: f64) {
        let mut slots = self.slots.lock().unwrap();
        let s = &mut slots[idx];
        s.cost = s.cost.max(cost);
        s.done = true;
    }

    fn check_budget(&self) {
        if let Some(max) = self.max_usd {
            if self.spent() > max && !self.exhausted.swap(true, Ordering::SeqCst) {
                self.stop_running();
            }
        }
    }

    fn stop_running(&self) {
        let ids: Vec<String> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter(|s| !s.done)
            .filter_map(|s| s.agent.clone())
            .collect();
        for id in ids {
            self.host.stop_agent(&id);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.stop_running();
    }

    /// Called before starting anything that costs money or time.
    fn gate(&self) -> Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(Abort::Stopped.into());
        }
        if let Some(max) = self.max_usd {
            if self.exhausted.load(Ordering::SeqCst) || self.spent() >= max {
                self.exhausted.store(true, Ordering::SeqCst);
                return Err(Abort::Budget.into());
            }
        }
        Ok(())
    }

    /// An agent that ended because we stopped it reports why.
    fn abort_reason(&self) -> Option<Abort> {
        if self.cancelled.load(Ordering::SeqCst) {
            Some(Abort::Stopped)
        } else if self.exhausted.load(Ordering::SeqCst) {
            Some(Abort::Budget)
        } else {
            None
        }
    }
}

pub type Emit = Arc<dyn Fn(Value) + Send + Sync>;

pub struct Engine {
    pub host: Arc<dyn Host>,
    pub ctl: Arc<Ctl>,
    pub run_id: String,
    pub workflow: String,
    sem: Arc<Semaphore>,
    emit: Emit,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// done | failed | stopped | budget_exhausted
    pub status: String,
    pub steps: Map<String, Value>,
    pub output: String,
    pub error: Option<String>,
    pub cost: f64,
}

fn ok_status(res: &Value) -> bool {
    matches!(
        res.get("status").and_then(Value::as_str),
        Some("ok") | Some("skipped")
    )
}

impl Engine {
    pub fn new(
        host: Arc<dyn Host>,
        ctl: Arc<Ctl>,
        run_id: String,
        wf: &Workflow,
        emit: Emit,
    ) -> Self {
        let n = wf.concurrency.unwrap_or(4).max(1);
        Self {
            host,
            ctl,
            run_id,
            workflow: wf.name.clone(),
            sem: Arc::new(Semaphore::new(n)),
            emit,
        }
    }

    fn progress(&self, step: &str, status: &str, extra: Value) {
        let mut ev = json!({
            "event": "workflow_progress",
            "run": self.run_id,
            "workflow": self.workflow,
            "step": step,
            "status": status,
            "cost": self.ctl.spent(),
        });
        if let (Value::Object(m), Value::Object(x)) = (&mut ev, extra) {
            m.extend(x);
        }
        (self.emit)(ev);
    }

    /// Run all top-level steps. `prior` holds results of a run being resumed; steps
    /// that finished ok there are reused. `on_step` sees the results after each step.
    pub async fn run(
        self: &Arc<Self>,
        wf: &Workflow,
        inputs: Value,
        prior: Map<String, Value>,
        on_step: impl Fn(&Map<String, Value>, f64),
    ) -> RunOutcome {
        let mut steps: Map<String, Value> = Map::new();
        let mut status = "done".to_string();
        let mut error = None;
        for step in &wf.steps {
            if let Some(prev) = prior.get(&step.id).filter(|r| ok_status(r)) {
                steps.insert(step.id.clone(), prev.clone());
                self.progress(&step.id, "reused", json!({}));
                continue;
            }
            let ctx = json!({ "inputs": inputs, "steps": steps });
            match self.clone().exec(step.clone(), ctx, step.id.clone()).await {
                Ok(res) => {
                    let failed = !ok_status(&res);
                    let msg = res.get("error").and_then(Value::as_str).map(str::to_string);
                    steps.insert(step.id.clone(), res);
                    on_step(&steps, self.ctl.spent());
                    if failed && !step.continue_on_error {
                        status = "failed".into();
                        error = Some(format!(
                            "step {} failed: {}",
                            step.id,
                            msg.unwrap_or_else(|| "see its output".into())
                        ));
                        break;
                    }
                }
                Err(e) => {
                    let abort = e.downcast_ref::<Abort>().copied();
                    status = match abort {
                        Some(Abort::Budget) => "budget_exhausted",
                        Some(Abort::Stopped) => "stopped",
                        None => "failed",
                    }
                    .into();
                    error = Some(format!("step {}: {e:#}", step.id));
                    on_step(&steps, self.ctl.spent());
                    break;
                }
            }
        }
        let ctx = json!({ "inputs": inputs, "steps": steps });
        let output = match &wf.output {
            Some(t) => template::render(t, &ctx),
            None => wf
                .steps
                .iter()
                .rev()
                .find_map(|s| steps.get(&s.id))
                .and_then(|r| r.get("output"))
                .map(template::to_text)
                .unwrap_or_default(),
        };
        RunOutcome {
            status,
            steps,
            output,
            error,
            cost: self.ctl.spent(),
        }
    }

    /// One step (any kind). `Err` only for aborts; a failed step is `Ok` with
    /// `status: "failed"`.
    fn exec(self: Arc<Self>, step: Step, ctx: Value, path: String) -> BoxFut<Result<Value>> {
        Box::pin(async move {
            if let Some(w) = &step.when {
                if !template::truthy(&template::eval(w, &ctx)) {
                    self.progress(&path, "skipped", json!({}));
                    return Ok(json!({"status": "skipped", "output": ""}));
                }
            }
            self.ctl.gate()?;
            self.progress(&path, "running", json!({}));
            let res = match step.kind()? {
                Kind::Agent | Kind::Run => self.clone().leaf(&step, &ctx, &path).await?,
                Kind::Parallel => self.clone().parallel(&step, &ctx, &path).await?,
                Kind::Foreach => self.clone().foreach(&step, &ctx, &path).await?,
                Kind::Memory => self.memory_step(&step, &ctx).await,
            };
            let st = res.get("status").and_then(Value::as_str).unwrap_or("ok");
            self.progress(&path, st, json!({}));
            Ok(res)
        })
    }

    async fn parallel(self: Arc<Self>, step: &Step, ctx: &Value, path: &str) -> Result<Value> {
        let children = step.parallel.clone().unwrap_or_default();
        let futs = children.iter().map(|c| {
            self.clone()
                .exec(c.clone(), ctx.clone(), format!("{path}.{}", c.id))
        });
        let results = join_all(futs).await;
        let mut out = Map::new();
        let mut text = String::new();
        let mut failed = Vec::new();
        let mut abort = None;
        for (c, r) in children.iter().zip(results) {
            let r = match r {
                Ok(r) => r,
                Err(e) => {
                    abort = abort.or(e.downcast_ref::<Abort>().copied());
                    if abort.is_none() {
                        return Err(e);
                    }
                    continue;
                }
            };
            if !ok_status(&r) && !c.continue_on_error {
                failed.push(c.id.clone());
            }
            text.push_str(&format!(
                "## {}\n{}\n\n",
                c.id,
                r.get("output").map(template::to_text).unwrap_or_default()
            ));
            out.insert(c.id.clone(), r);
        }
        if let Some(a) = abort {
            return Err(a.into());
        }
        out.insert("output".into(), Value::String(text.trim_end().to_string()));
        if failed.is_empty() {
            out.insert("status".into(), "ok".into());
        } else {
            out.insert("status".into(), "failed".into());
            out.insert(
                "error".into(),
                format!("failed: {}", failed.join(", ")).into(),
            );
        }
        Ok(Value::Object(out))
    }

    async fn foreach(self: Arc<Self>, step: &Step, ctx: &Value, path: &str) -> Result<Value> {
        let list = template::eval(step.foreach.as_deref().unwrap_or(""), ctx);
        let items: Vec<Value> = match list {
            Value::Array(a) => a,
            Value::Null => vec![],
            Value::String(s) if s.trim().is_empty() => vec![],
            Value::String(s) => match serde_json::from_str::<Value>(&s) {
                Ok(Value::Array(a)) => a,
                _ => s
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(|l| Value::String(l.to_string()))
                    .collect(),
            },
            other => vec![other],
        };
        let limit = step.limit.unwrap_or(DEFAULT_FOREACH_LIMIT);
        let truncated = items.len() > limit;
        let child = step.step.as_deref().cloned().unwrap_or_default();
        let name = step.as_name.clone().unwrap_or_else(|| "item".into());
        let futs = items.iter().take(limit).enumerate().map(|(i, item)| {
            let mut c = ctx.clone();
            if let Value::Object(m) = &mut c {
                m.insert(name.clone(), item.clone());
                m.insert("index".into(), json!(i));
            }
            self.clone().exec(child.clone(), c, format!("{path}[{i}]"))
        });
        let mut results = Vec::new();
        let mut abort = None;
        for r in join_all(futs).await {
            match r {
                Ok(r) => results.push(r),
                Err(e) => match e.downcast_ref::<Abort>() {
                    Some(a) => abort = Some(*a),
                    None => return Err(e),
                },
            }
        }
        if let Some(a) = abort {
            return Err(a.into());
        }
        let failed = results.iter().filter(|r| !ok_status(r)).count();
        let text = results
            .iter()
            .enumerate()
            .map(|(i, r)| {
                format!(
                    "## {} [{i}]\n{}",
                    step.id,
                    r.get("output").map(template::to_text).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut res = json!({
            "status": if failed > 0 && !child.continue_on_error { "failed" } else { "ok" },
            "output": text,
            "items": results,
        });
        if failed > 0 {
            res["error"] = format!("{failed} of {} items failed", results_len(&res)).into();
        }
        if truncated {
            res["truncated"] = json!(items.len());
        }
        Ok(res)
    }

    /// Agent or shell step, including its loop.
    async fn leaf(self: Arc<Self>, step: &Step, ctx: &Value, path: &str) -> Result<Value> {
        let _permit = self.sem.clone().acquire_owned().await.ok();
        let kind = step.kind()?;
        let mut res = match kind {
            Kind::Agent => self.agent_first(step, ctx, path).await?,
            _ => self.shell_step(step, ctx).await?,
        };
        let Some(l) = step.loop_def.clone() else {
            return Ok(res);
        };
        let mut iteration = 1u32;
        loop {
            res["iterations"] = json!(iteration);
            if res["status"] == "failed" && kind == Kind::Agent {
                return Ok(res);
            }
            let (met, until_out, code) = self.until_met(&l.until, &res, ctx).await?;
            if met {
                return Ok(res);
            }
            if iteration >= l.max {
                if l.on_exhausted.as_deref() == Some("continue") {
                    res["loop_exhausted"] = json!(true);
                } else {
                    res["status"] = "failed".into();
                    res["error"] = format!(
                        "loop ended after {} iterations without meeting `until`",
                        l.max
                    )
                    .into();
                }
                res["until_output"] = until_out.into();
                return Ok(res);
            }
            self.ctl.gate()?;
            iteration += 1;
            self.progress(path, "iteration", json!({ "iteration": iteration }));
            let mut c = ctx.clone();
            if let Value::Object(m) = &mut c {
                m.insert(
                    "until".into(),
                    json!({"output": until_out, "exit_code": code}),
                );
                m.insert("loop".into(), json!({"iteration": iteration, "max": l.max}));
                m.insert("step".into(), res.clone());
            }
            res = match kind {
                Kind::Agent => {
                    let fb = match &l.feedback {
                        Some(t) => template::render(t, &c),
                        None => format!(
                            "The check is not met yet (iteration {iteration} of {}):\n{}\n\nKeep working until it is, then report.",
                            l.max,
                            template::truncate(&until_out, SHELL_OUTPUT_CAP)
                        ),
                    };
                    let id = res["agent"].as_str().unwrap_or("").to_string();
                    let prev_cost = res["cost"].as_f64().unwrap_or(0.0);
                    let mut next = self.agent_followup(step, &id, fb).await?;
                    next["cost"] = json!(prev_cost + next["cost"].as_f64().unwrap_or(0.0));
                    next
                }
                _ => self.shell_step(step, &c).await?,
            };
        }
    }

    async fn until_met(
        &self,
        u: &super::def::Until,
        res: &Value,
        ctx: &Value,
    ) -> Result<(bool, String, Option<i32>)> {
        if let Some(cmd) = &u.run {
            let mut c = ctx.clone();
            if let Value::Object(m) = &mut c {
                m.insert("step".into(), res.clone());
            }
            self.ctl.gate()?;
            let (code, out) = run_shell(
                &template::render(cmd, &c),
                &self.host.project_dir(),
                &self.host.shell_env(),
                DEFAULT_SHELL_TIMEOUT,
            )
            .await;
            return Ok((code == Some(0), out, code));
        }
        let output = res.get("output").map(template::to_text).unwrap_or_default();
        if let Some(needle) = &u.output_contains {
            return Ok((output.contains(needle.as_str()), output, None));
        }
        if let Some(p) = &u.empty {
            let v = template::lookup(res, p).cloned().unwrap_or(Value::Null);
            let text = template::to_text(&v);
            return Ok((!template::truthy(&v), text, None));
        }
        Ok((true, String::new(), None))
    }

    /// `output` is a markdown list of the hits (empty when none), `json` the hits.
    async fn memory_step(&self, step: &Step, ctx: &Value) -> Value {
        let m = step.memory.clone().unwrap();
        let q = crate::memory::Query {
            text: template::render(&m.search, ctx),
            project: None,
            kinds: m.kinds,
            limit: m.limit.unwrap_or(crate::memory::DEFAULT_LIMIT),
        };
        match self.host.memory_search(q).await {
            Ok(hits) => json!({
                "status": "ok",
                "output": crate::memory::format_hits(&hits),
                "json": hits,
            }),
            Err(e) => json!({"status": "failed", "output": "", "error": format!("{e:#}")}),
        }
    }

    async fn shell_step(&self, step: &Step, ctx: &Value) -> Result<Value> {
        self.ctl.gate()?;
        let cmd = template::render(step.run.as_deref().unwrap_or(""), ctx);
        let (code, out) = run_shell(
            &cmd,
            &self.host.project_dir(),
            &self.host.shell_env(),
            step.timeout_secs.unwrap_or(DEFAULT_SHELL_TIMEOUT),
        )
        .await;
        let mut res = json!({
            "status": if code == Some(0) { "ok" } else { "failed" },
            "output": out,
            "exit_code": code,
        });
        if code != Some(0) {
            res["error"] = match code {
                Some(c) => format!("exit code {c}"),
                None => "killed or timed out".into(),
            }
            .into();
        }
        Ok(res)
    }

    async fn call(
        self: &Arc<Self>,
        known_id: Option<String>,
        start: impl FnOnce(UsageTap, StartTap) -> BoxFut<Result<AgentOut>>,
    ) -> Result<AgentOut> {
        self.ctl.gate()?;
        let (slot, tap, started) = self.ctl.open_slot(known_id);
        let res = start(tap, started).await;
        let cost = res.as_ref().map(|o| o.cost).unwrap_or(0.0);
        self.ctl.close_slot(slot, cost);
        self.ctl.check_budget();
        let out = res?;
        if !out.ok {
            if let Some(a) = self.ctl.abort_reason() {
                return Err(a.into());
            }
        }
        Ok(out)
    }

    async fn agent_first(self: &Arc<Self>, step: &Step, ctx: &Value, path: &str) -> Result<Value> {
        let mut prompt = template::render(step.prompt.as_deref().unwrap_or(""), ctx);
        if let Some(s) = &step.schema {
            prompt.push_str(&schema::instruction(s));
        }
        let req = AgentReq {
            agent: step.agent.clone(),
            prompt,
            description: format!("{} · {path}", self.workflow),
            model: step.model.clone(),
            thinking: step.thinking.clone(),
            isolation: step.isolation.clone().filter(|i| i != "none"),
            cwd: step.cwd.as_ref().map(|c| template::render(c, ctx)),
            started: None,
        };
        let host = self.host.clone();
        let out = self
            .call(None, move |tap, started| {
                host.run_agent(
                    AgentReq {
                        started: Some(started),
                        ..req
                    },
                    tap,
                )
            })
            .await?;
        self.finish_agent(step, out).await
    }

    async fn agent_followup(
        self: &Arc<Self>,
        step: &Step,
        id: &str,
        message: String,
    ) -> Result<Value> {
        let host = self.host.clone();
        let id = id.to_string();
        let out = self
            .call(Some(id.clone()), move |tap, _| {
                host.resume_agent(id, message, tap)
            })
            .await?;
        self.finish_agent(step, out).await
    }

    /// Turn an agent run into a step result, repairing schema output if needed.
    async fn finish_agent(self: &Arc<Self>, step: &Step, mut out: AgentOut) -> Result<Value> {
        let mut cost = out.cost;
        let mut res = json!({
            "status": if out.ok { "ok" } else { "failed" },
            "agent": out.id,
            "output": out.text,
        });
        if let Some(wt) = &out.worktree {
            res["worktree"] = wt.clone();
        }
        if !out.ok {
            res["error"] = format!("agent {}", out.status).into();
        } else if let Some(s) = &step.schema {
            let mut attempt = 0;
            loop {
                let errors = match schema::extract_json(&out.text) {
                    Some(v) => {
                        let errs = schema::validate(&v, s);
                        if errs.is_empty() {
                            res["json"] = v;
                            break;
                        }
                        errs
                    }
                    None => vec!["no JSON block found in the final message".to_string()],
                };
                if attempt >= SCHEMA_REPAIRS {
                    res["status"] = "failed".into();
                    res["error"] =
                        format!("output does not match schema: {}", errors.join("; ")).into();
                    break;
                }
                attempt += 1;
                let host = self.host.clone();
                let id = out.id.clone();
                let msg = schema::repair_message(&errors);
                out = self
                    .call(Some(id.clone()), move |tap, _| {
                        host.resume_agent(id, msg, tap)
                    })
                    .await?;
                cost += out.cost;
                if !out.ok {
                    res["status"] = "failed".into();
                    res["error"] = format!("agent {} during schema repair", out.status).into();
                    break;
                }
                // Keep the original prose; the repair answer is usually only the block.
                res["output"] =
                    format!("{}\n\n{}", res["output"].as_str().unwrap_or(""), out.text).into();
            }
        }
        res["cost"] = json!(cost);
        Ok(res)
    }
}

fn results_len(res: &Value) -> usize {
    res["items"].as_array().map(Vec::len).unwrap_or(0)
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[… output truncated …]\n{}", &s[start..])
}

/// `sh -c cmd` in `cwd`; returns (exit code, combined stdout+stderr tail).
pub async fn run_shell(
    cmd: &str,
    cwd: &std::path::Path,
    env: &[(String, String)],
    timeout_secs: u64,
) -> (Option<i32>, String) {
    let mut c = tokio::process::Command::new("sh");
    c.arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return (None, format!("cannot start sh: {e}")),
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let read = async {
        let mut a = Vec::new();
        let mut b = Vec::new();
        let _ = tokio::join!(so.read_to_end(&mut a), se.read_to_end(&mut b));
        let status = child.wait().await.ok();
        (status, a, b)
    };
    match tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), read).await {
        Ok((status, a, b)) => {
            let mut text = String::from_utf8_lossy(&a).into_owned();
            let err = String::from_utf8_lossy(&b);
            if !err.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            (status.and_then(|s| s.code()), tail(&text, SHELL_OUTPUT_CAP))
        }
        Err(_) => (None, format!("timed out after {timeout_secs}s")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::def;
    use std::sync::atomic::AtomicUsize;

    /// Scripted host: each agent call pops the next reply; records prompts.
    struct FakeHost {
        replies: Mutex<Vec<(bool, String, f64)>>,
        prompts: Mutex<Vec<String>>,
        stopped: Mutex<Vec<String>>,
        n: AtomicUsize,
        dir: PathBuf,
        delay_ms: u64,
    }

    impl FakeHost {
        fn new(replies: Vec<(bool, &str, f64)>, dir: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .rev()
                        .map(|(ok, t, c)| (ok, t.to_string(), c))
                        .collect(),
                ),
                prompts: Mutex::new(vec![]),
                stopped: Mutex::new(vec![]),
                n: AtomicUsize::new(0),
                dir,
                delay_ms: 0,
            })
        }

        fn reply(
            &self,
            prompt: String,
            tap: UsageTap,
            id: Option<String>,
            started: Option<StartTap>,
        ) -> BoxFut<Result<AgentOut>> {
            self.prompts.lock().unwrap().push(prompt);
            let id = id.unwrap_or_else(|| format!("a{}", self.n.fetch_add(1, Ordering::SeqCst)));
            let (ok, text, cost) =
                self.replies
                    .lock()
                    .unwrap()
                    .pop()
                    .unwrap_or((true, "default".into(), 0.0));
            let delay = self.delay_ms;
            Box::pin(async move {
                if let Some(st) = started {
                    let _ = st.send(id.clone());
                }
                // Usage arrives only at the end, like a real first turn.
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let _ = tap.send((
                    id.clone(),
                    Usage {
                        cost,
                        ..Default::default()
                    },
                ));
                Ok(AgentOut {
                    id,
                    ok,
                    status: if ok { "done".into() } else { "failed".into() },
                    text,
                    cost,
                    worktree: None,
                })
            })
        }
    }

    impl Host for FakeHost {
        fn run_agent(&self, req: AgentReq, tap: UsageTap) -> BoxFut<Result<AgentOut>> {
            self.reply(req.prompt, tap, None, req.started)
        }
        fn resume_agent(
            &self,
            id: String,
            message: String,
            tap: UsageTap,
        ) -> BoxFut<Result<AgentOut>> {
            self.reply(message, tap, Some(id), None)
        }
        fn stop_agent(&self, id: &str) {
            self.stopped.lock().unwrap().push(id.to_string());
        }
        fn project_dir(&self) -> PathBuf {
            self.dir.clone()
        }
        fn shell_env(&self) -> Vec<(String, String)> {
            vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())]
        }
        fn memory_search(
            &self,
            q: crate::memory::Query,
        ) -> BoxFut<Result<Vec<crate::memory::Hit>>> {
            Box::pin(async move {
                Ok(vec![crate::memory::Hit {
                    id: 7,
                    project: "/p".into(),
                    kind: "decision".into(),
                    title: format!("about {}", q.text),
                    source: String::new(),
                    created_at: 0,
                    snippet: format!("limit {}", q.limit),
                }])
            })
        }
    }

    async fn run(yaml: &str, host: Arc<FakeHost>) -> RunOutcome {
        run_with(yaml, host, Map::new()).await
    }

    async fn run_with(yaml: &str, host: Arc<FakeHost>, prior: Map<String, Value>) -> RunOutcome {
        let wf = def::parse(yaml).unwrap();
        wf.validate(&["general-purpose".into(), "explore".into()])
            .unwrap();
        let inputs = wf.resolve_inputs(&Map::new()).unwrap();
        let ctl = Ctl::new(host.clone(), wf.budget.as_ref().map(|b| b.max_usd), 0.0);
        let engine = Arc::new(Engine::new(
            host,
            ctl,
            "wf-test".into(),
            &wf,
            Arc::new(|_| {}),
        ));
        engine.run(&wf, inputs, prior, |_, _| {}).await
    }

    #[tokio::test]
    async fn cancel_stops_agents_before_they_report_usage() {
        let t = tmp();
        let mut h = FakeHost::new(vec![(true, "slow", 0.0)], t.path().into());
        Arc::get_mut(&mut h).unwrap().delay_ms = 400;
        let wf =
            def::parse("name: w\nsteps:\n  - id: one\n    prompt: p\n  - id: two\n    prompt: q\n")
                .unwrap();
        let ctl = Ctl::new(h.clone(), None, 0.0);
        let engine = Arc::new(Engine::new(
            h.clone(),
            ctl.clone(),
            "wf-test".into(),
            &wf,
            Arc::new(|_| {}),
        ));
        let task = {
            let wf = wf.clone();
            tokio::spawn(async move { engine.run(&wf, json!({}), Map::new(), |_, _| {}).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        ctl.cancel();
        let out = task.await.unwrap();
        assert_eq!(h.stopped.lock().unwrap().clone(), vec!["a0".to_string()]);
        assert_eq!(out.status, "stopped");
        assert!(!out.steps.contains_key("two"));
    }

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[tokio::test]
    async fn parallel_schema_foreach_and_output() {
        let t = tmp();
        let host = FakeHost::new(
            vec![
                (
                    true,
                    "found\n```json\n{\"findings\": [\"x\", \"y\"]}\n```",
                    0.01,
                ),
                (true, "fix x", 0.0),
                (true, "fix y", 0.0),
            ],
            t.path().into(),
        );
        let out = run(
            r#"
name: w
inputs: { target: { default: src } }
steps:
  - id: scan
    parallel:
      - id: bugs
        agent: explore
        prompt: "bugs in {{ inputs.target }}"
        schema: { type: object, required: [findings] }
      - id: echo
        run: "printf hello"
  - id: each
    foreach: "{{ steps.scan.bugs.json.findings }}"
    step: { id: one, prompt: "handle {{ item }} #{{ index }}" }
output: "{{ steps.scan.echo.output }} / {{ steps.each.items.1.output }}"
"#,
            host.clone(),
        )
        .await;
        assert_eq!(out.status, "done", "{:?}", out.error);
        assert_eq!(out.output, "hello / fix y");
        let prompts = host.prompts.lock().unwrap().clone();
        assert!(prompts[0].starts_with("bugs in src") && prompts[0].contains("```json"));
        assert!(prompts.iter().any(|p| p == "handle y #1"));
        assert!((out.cost - 0.01).abs() < 1e-9);
    }

    #[tokio::test]
    async fn memory_step_feeds_later_prompts() {
        let t = tmp();
        let host = FakeHost::new(vec![(true, "ok", 0.0)], t.path().into());
        let out = run(
            "name: w\nsteps:\n  - id: recall\n    memory: { search: \"cache design\", limit: 3 }\n  - id: use\n    prompt: \"Past: {{ steps.recall.output }} / {{ steps.recall.json.0.id }}\"\n",
            host.clone(),
        )
        .await;
        assert_eq!(out.status, "done", "{:?}", out.error);
        let prompts = host.prompts.lock().unwrap();
        assert!(
            prompts[0].contains("[#7] decision · 1970-01-01 · about cache design"),
            "{}",
            prompts[0]
        );
        assert!(
            prompts[0].contains("limit 3") && prompts[0].contains("/ 7"),
            "{}",
            prompts[0]
        );
    }

    #[tokio::test]
    async fn schema_repair_then_failure() {
        let t = tmp();
        let host = FakeHost::new(
            vec![
                (true, "no json", 0.0),
                (true, "```json\n{}\n```", 0.0),
                (true, "```json\n{\"a\":1}\n```", 0.0),
            ],
            t.path().into(),
        );
        let out = run(
            "name: w\nsteps:\n  - id: s\n    prompt: p\n    schema: { type: object, required: [a] }\n",
            host.clone(),
        )
        .await;
        assert_eq!(out.status, "done", "{:?}", out.error);
        assert_eq!(out.steps["s"]["json"]["a"], 1);
        assert_eq!(host.prompts.lock().unwrap().len(), 3);

        let host = FakeHost::new(
            vec![(true, "x", 0.0), (true, "y", 0.0), (true, "z", 0.0)],
            t.path().into(),
        );
        let out = run(
            "name: w\nsteps:\n  - id: s\n    prompt: p\n    schema: { type: object }\n",
            host,
        )
        .await;
        assert_eq!(out.status, "failed");
        assert!(out.error.unwrap().contains("schema"));
    }

    #[tokio::test]
    async fn loop_with_gate_and_feedback() {
        let t = tmp();
        let flag = t.path().join("ok");
        let host = FakeHost::new(
            vec![(true, "try 1", 0.0), (true, "try 2", 0.0)],
            t.path().into(),
        );
        // The gate passes once the flag file exists; create it during the 2nd try via
        // the gate command itself on its second evaluation.
        let yaml = format!(
            r#"
name: w
steps:
  - id: fix
    prompt: "fix it"
    loop:
      max: 3
      until: {{ run: "test -f {f} || (touch {f}; echo not yet; exit 1)" }}
      feedback: "gate said: {{{{ until.output }}}} (iter {{{{ loop.iteration }}}})"
"#,
            f = flag.display()
        );
        let out = run(&yaml, host.clone()).await;
        assert_eq!(out.status, "done", "{:?}", out.error);
        assert_eq!(out.steps["fix"]["iterations"], 2);
        assert_eq!(out.steps["fix"]["output"], "try 2");
        let prompts = host.prompts.lock().unwrap().clone();
        assert!(
            prompts[1].contains("gate said: not yet") && prompts[1].contains("iter 2"),
            "{prompts:?}"
        );
    }

    #[tokio::test]
    async fn loop_exhausted_and_when_and_failures() {
        let t = tmp();
        let host = FakeHost::new(vec![(true, "a", 0.0), (true, "b", 0.0)], t.path().into());
        let out = run(
            r#"
name: w
steps:
  - id: s
    prompt: p
    loop: { max: 2, until: { output_contains: DONE } }
  - id: never
    run: "echo should not run"
"#,
            host,
        )
        .await;
        assert_eq!(out.status, "failed");
        assert!(out.steps.get("never").is_none());

        let host = FakeHost::new(vec![], t.path().into());
        let out = run(
            r#"
name: w
inputs: { go: { default: "" } }
steps:
  - id: skipped
    when: "{{ inputs.go }}"
    run: "exit 3"
  - id: bad
    run: "echo boom >&2; exit 2"
    continue_on_error: true
  - id: last
    run: "echo {{ steps.bad.exit_code }}"
"#,
            host,
        )
        .await;
        assert_eq!(out.status, "done", "{:?}", out.error);
        assert_eq!(out.steps["skipped"]["status"], "skipped");
        assert_eq!(out.steps["bad"]["output"], "boom\n");
        assert_eq!(out.output.trim(), "2");
    }

    #[tokio::test]
    async fn budget_stops_the_run() {
        let t = tmp();
        let host = FakeHost::new(vec![(true, "a", 0.3), (true, "b", 0.3)], t.path().into());
        let out = run(
            "name: w\nbudget: { max_usd: 0.25 }\nsteps:\n  - id: one\n    prompt: p\n  - id: two\n    prompt: q\n",
            host.clone(),
        )
        .await;
        assert_eq!(out.status, "budget_exhausted", "{:?}", out.error);
        assert!(out.steps.contains_key("one"));
        assert!(!out.steps.contains_key("two"));
        assert_eq!(host.prompts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resume_reuses_finished_steps() {
        let t = tmp();
        let host = FakeHost::new(vec![(true, "second", 0.0)], t.path().into());
        let mut prior = Map::new();
        prior.insert("one".into(), json!({"status": "ok", "output": "first"}));
        let out = run_with(
            "name: w\nsteps:\n  - id: one\n    prompt: p\n  - id: two\n    prompt: \"after {{ steps.one.output }}\"\n",
            host.clone(),
            prior,
        )
        .await;
        assert_eq!(out.status, "done");
        assert_eq!(
            host.prompts.lock().unwrap().clone(),
            vec!["after first".to_string()]
        );
    }

    #[tokio::test]
    async fn shell_timeout_and_tail() {
        let t = tmp();
        let (code, out) = run_shell("sleep 5", t.path(), &[], 1).await;
        assert_eq!(code, None);
        assert!(out.contains("timed out"));
        let long = "x".repeat(SHELL_OUTPUT_CAP + 100);
        let (code, out) = run_shell(&format!("printf {long}"), t.path(), &[], 10).await;
        assert_eq!(code, Some(0));
        assert!(out.starts_with("[… output truncated …]"));
    }
}

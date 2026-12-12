//! Code mode: the main agent sends a short JavaScript program instead of a long chain of
//! tool calls. It runs in an embedded QuickJS sandbox that can only reach the host
//! functions below, and only what the script prints or returns goes back into the
//! main agent's context.
//!
//! Host API (synchronous; `await` works but is not needed):
//!   read(path, {offset, limit})        → string (offset is a 1-based line number)
//!   ls(path = ".")                     → [{name, dir, size}]
//!   glob(pattern, {path, max})         → ["rel/path", ...] (respects .gitignore)
//!   grep(regex, {path, glob, max, ignoreCase}) → [{file, line, text}]
//!   agent(prompt, {type, model, description, isolation}) → {id, ok, status, text, cost}
//!   agents([{prompt, type, ...}, ...]) → same, run in parallel
//!   workflow(name, inputs)             → {runId, status, output, cost, error}
//!   exec(cmd, {timeout})               → {code, output}   (only with codeExec: true)
//!   print(...values) / console.log
//!
//! Paths resolve inside the project; `..` or symlinks out of it are refused.

use crate::workflow::engine::{run_shell, AgentReq, BoxFut, Host};
use anyhow::{anyhow, bail, Result};
use futures::future::join_all;
use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;
const MEMORY_LIMIT: usize = 256 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 300;
const MAX_PARALLEL_AGENTS: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeParams {
    pub script: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Caller-chosen id so `code_stop` can interrupt the run.
    #[serde(default)]
    pub run_id: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub reads: usize,
    pub greps: usize,
    pub globs: usize,
    pub agents: usize,
    pub execs: usize,
    pub workflows: usize,
    pub cost: f64,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct CodeResult {
    pub ok: bool,
    pub output: String,
    pub result: Value,
    pub error: Option<String>,
    pub stats: Stats,
    pub elapsed_ms: u64,
}

/// Starts named workflows for `workflow()`; implemented by the server.
pub trait WorkflowRunner: Send + Sync + 'static {
    /// Start a run: its id, and a receiver for the final result
    /// (`{run, status, output, error, cost}`).
    fn start(
        &self,
        name: String,
        inputs: serde_json::Map<String, Value>,
    ) -> BoxFut<Result<(String, tokio::sync::oneshot::Receiver<Value>)>>;
    fn stop(&self, run_id: &str);
}

pub struct Ops {
    root: PathBuf,
    cwd: PathBuf,
    host: Option<Arc<dyn Host>>,
    workflows: Option<Arc<dyn WorkflowRunner>>,
    handle: tokio::runtime::Handle,
    exec_enabled: bool,
    cancel: Arc<AtomicBool>,
    stats: Mutex<Stats>,
    /// Time spent waiting in host calls (agents, exec); not counted against the timeout.
    host_time: Mutex<Duration>,
    /// Agents and workflow runs this script started that are still running.
    live_agents: Arc<Mutex<HashSet<String>>>,
    live_runs: Mutex<HashSet<String>>,
}

fn str_arg<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str)
}

fn usize_arg(args: &Value, k: &str) -> Option<usize> {
    args.get(k).and_then(Value::as_u64).map(|n| n as usize)
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

impl Ops {
    pub fn new(
        root: PathBuf,
        cwd: PathBuf,
        host: Option<Arc<dyn Host>>,
        workflows: Option<Arc<dyn WorkflowRunner>>,
        handle: tokio::runtime::Handle,
        exec_enabled: bool,
    ) -> Self {
        Self {
            root,
            cwd,
            host,
            workflows,
            handle,
            exec_enabled,
            cancel: Arc::new(AtomicBool::new(false)),
            stats: Mutex::new(Stats::default()),
            host_time: Mutex::new(Duration::ZERO),
            live_agents: Arc::new(Mutex::new(HashSet::new())),
            live_runs: Mutex::new(HashSet::new()),
        }
    }

    /// Interrupt the script and stop every agent and workflow run it started.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(host) = &self.host {
            for id in self.live_agents.lock().unwrap().iter() {
                host.stop_agent(id);
            }
        }
        if let Some(wf) = &self.workflows {
            for id in self.live_runs.lock().unwrap().iter() {
                wf.stop(id);
            }
        }
    }

    fn workflow(&self, args: &Value) -> Result<Value> {
        let runner = self
            .workflows
            .clone()
            .ok_or_else(|| anyhow!("workflows are not available here"))?;
        let name = str_arg(args, "name")
            .filter(|n| !n.trim().is_empty())
            .ok_or_else(|| anyhow!("workflow(name, inputs) needs a name"))?
            .to_string();
        let inputs = match args.get("inputs") {
            None | Some(Value::Null) => serde_json::Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => bail!("workflow inputs must be an object"),
        };
        let (run_id, rx) = self.handle.block_on(runner.start(name, inputs))?;
        self.live_runs.lock().unwrap().insert(run_id.clone());
        if self.cancel.load(Ordering::SeqCst) {
            runner.stop(&run_id);
        }
        let done = self.timed(|| self.handle.block_on(rx));
        self.live_runs.lock().unwrap().remove(&run_id);
        let done = done.map_err(|_| anyhow!("workflow {run_id} ended without a result"))?;
        let mut st = self.stats.lock().unwrap();
        st.workflows += 1;
        st.cost += done.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        Ok(json!({
            "runId": run_id,
            "status": done.get("status").cloned().unwrap_or(Value::Null),
            "output": done.get("output").cloned().unwrap_or(Value::Null),
            "error": done.get("error").cloned().unwrap_or(Value::Null),
            "cost": done.get("cost").cloned().unwrap_or(Value::Null),
        }))
    }

    /// A path from the script, resolved inside the project.
    fn path(&self, p: &str) -> Result<PathBuf> {
        let joined = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            self.cwd.join(p)
        };
        let real = joined.canonicalize().map_err(|e| anyhow!("{p}: {e}"))?;
        if !real.starts_with(&self.root) {
            bail!("{p}: outside the project directory");
        }
        Ok(real)
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.cwd)
            .or_else(|_| p.strip_prefix(&self.root))
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    }

    pub fn call(&self, op: &str, args: Value) -> Result<Value> {
        if self.cancel.load(Ordering::SeqCst) {
            bail!("stopped");
        }
        match op {
            "read" => self.read(&args),
            "ls" => self.ls(&args),
            "glob" => self.glob(&args),
            "grep" => self.grep(&args),
            "agent" => {
                let mut r = self.agents(vec![args])?;
                Ok(r.pop().unwrap_or(Value::Null))
            }
            "agents" => {
                let list = args
                    .get("list")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| anyhow!("agents() takes an array of {{prompt, ...}}"))?;
                Ok(Value::Array(self.agents(list)?))
            }
            "exec" => self.exec(&args),
            "workflow" => self.workflow(&args),
            other => bail!("unknown host function {other}"),
        }
    }

    fn read(&self, args: &Value) -> Result<Value> {
        let p = str_arg(args, "path").ok_or_else(|| anyhow!("read(path) needs a path"))?;
        let path = self.path(p)?;
        let meta = std::fs::metadata(&path)?;
        if meta.is_dir() {
            bail!("{p} is a directory; use ls()");
        }
        if meta.len() > MAX_READ_BYTES {
            bail!(
                "{p} is {} bytes (limit {MAX_READ_BYTES}); use grep()",
                meta.len()
            );
        }
        let bytes = std::fs::read(&path)?;
        if bytes.contains(&0) {
            bail!("{p} looks binary");
        }
        self.stats.lock().unwrap().reads += 1;
        let text = String::from_utf8_lossy(&bytes);
        let offset = usize_arg(args, "offset").unwrap_or(1).max(1);
        let limit = usize_arg(args, "limit");
        if offset == 1 && limit.is_none() {
            return Ok(Value::String(text.into_owned()));
        }
        let lines: Vec<&str> = text
            .lines()
            .skip(offset - 1)
            .take(limit.unwrap_or(usize::MAX))
            .collect();
        Ok(Value::String(lines.join("\n")))
    }

    fn ls(&self, args: &Value) -> Result<Value> {
        let path = self.path(str_arg(args, "path").unwrap_or("."))?;
        let mut out = Vec::new();
        for e in std::fs::read_dir(&path)? {
            let e = e?;
            let meta = e.metadata()?;
            out.push(json!({
                "name": e.file_name().to_string_lossy(),
                "dir": meta.is_dir(),
                "size": meta.len(),
            }));
        }
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(Value::Array(out))
    }

    fn walk(&self, base: &Path) -> ignore::Walk {
        ignore::WalkBuilder::new(base)
            .hidden(true)
            .git_ignore(true)
            .git_global(false)
            .require_git(false)
            .build()
    }

    fn matcher(pattern: &str) -> Result<GlobMatcher> {
        Ok(GlobBuilder::new(pattern)
            .literal_separator(false)
            .build()?
            .compile_matcher())
    }

    fn glob(&self, args: &Value) -> Result<Value> {
        let pattern =
            str_arg(args, "pattern").ok_or_else(|| anyhow!("glob(pattern) needs a pattern"))?;
        let m = Self::matcher(pattern)?;
        let base = self.path(str_arg(args, "path").unwrap_or("."))?;
        let max = usize_arg(args, "max").unwrap_or(1000);
        self.stats.lock().unwrap().globs += 1;
        let mut out = Vec::new();
        for entry in self.walk(&base).flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let rel = entry.path().strip_prefix(&base).unwrap_or(entry.path());
            if m.is_match(rel) || m.is_match(entry.file_name()) {
                if out.len() >= max {
                    self.stats.lock().unwrap().truncated = true;
                    break;
                }
                out.push(Value::String(self.rel(entry.path())));
            }
        }
        Ok(Value::Array(out))
    }

    fn grep(&self, args: &Value) -> Result<Value> {
        let pattern =
            str_arg(args, "pattern").ok_or_else(|| anyhow!("grep(regex) needs a pattern"))?;
        let re = RegexBuilder::new(pattern)
            .case_insensitive(args.get("ignoreCase").and_then(Value::as_bool) == Some(true))
            .build()?;
        let base = self.path(str_arg(args, "path").unwrap_or("."))?;
        let filter = str_arg(args, "glob").map(Self::matcher).transpose()?;
        let max = usize_arg(args, "max").unwrap_or(200);
        self.stats.lock().unwrap().greps += 1;
        let files: Vec<PathBuf> = if base.is_file() {
            vec![base.clone()]
        } else {
            self.walk(&base)
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.into_path())
                .collect()
        };
        let mut out = Vec::new();
        'files: for f in files {
            if let Some(m) = &filter {
                let rel = f.strip_prefix(&base).unwrap_or(&f);
                if !m.is_match(rel) && !f.file_name().map(|n| m.is_match(n)).unwrap_or(false) {
                    continue;
                }
            }
            if std::fs::metadata(&f)
                .map(|m| m.len() > MAX_READ_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            let Ok(bytes) = std::fs::read(&f) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if out.len() >= max {
                        self.stats.lock().unwrap().truncated = true;
                        break 'files;
                    }
                    out.push(json!({
                        "file": self.rel(&f),
                        "line": i + 1,
                        "text": clip(line.trim(), MAX_LINE_CHARS),
                    }));
                }
            }
        }
        Ok(Value::Array(out))
    }

    fn timed<T>(&self, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let r = f();
        *self.host_time.lock().unwrap() += start.elapsed();
        r
    }

    fn agents(&self, list: Vec<Value>) -> Result<Vec<Value>> {
        let host = self
            .host
            .clone()
            .ok_or_else(|| anyhow!("agents are not available here"))?;
        if list.is_empty() {
            return Ok(vec![]);
        }
        if list.len() > MAX_PARALLEL_AGENTS {
            bail!("at most {MAX_PARALLEL_AGENTS} agents per call");
        }
        let mut reqs = Vec::new();
        for a in &list {
            let prompt = str_arg(a, "prompt")
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| anyhow!("each agent needs a prompt"))?;
            reqs.push(AgentReq {
                agent: str_arg(a, "type")
                    .or(str_arg(a, "subagent_type"))
                    .or(str_arg(a, "agent"))
                    .map(str::to_string),
                prompt: prompt.to_string(),
                description: str_arg(a, "description").unwrap_or("code mode").to_string(),
                model: str_arg(a, "model").map(str::to_string),
                thinking: None,
                isolation: str_arg(a, "isolation").map(str::to_string),
                cwd: None,
                started: None,
            });
        }
        self.stats.lock().unwrap().agents += reqs.len();
        let results = self.timed(|| {
            self.handle.block_on(join_all(reqs.into_iter().map(|mut r| {
                let (tap, _rx) = tokio::sync::mpsc::unbounded_channel();
                let (stx, mut srx) = tokio::sync::mpsc::unbounded_channel::<String>();
                r.started = Some(stx);
                let live = self.live_agents.clone();
                let cancel = self.cancel.clone();
                let h = host.clone();
                self.handle.spawn(async move {
                    if let Some(id) = srx.recv().await {
                        live.lock().unwrap().insert(id.clone());
                        if cancel.load(Ordering::SeqCst) {
                            h.stop_agent(&id);
                        }
                    }
                });
                host.run_agent(r, tap)
            })))
        });
        let mut out = Vec::new();
        for r in results {
            match r {
                Ok(o) => {
                    self.live_agents.lock().unwrap().remove(&o.id);
                    self.stats.lock().unwrap().cost += o.cost;
                    out.push(json!({
                        "id": o.id, "ok": o.ok, "status": o.status, "text": o.text, "cost": o.cost,
                    }));
                }
                Err(e) => {
                    out.push(json!({ "ok": false, "status": "error", "text": format!("{e:#}") }))
                }
            }
        }
        Ok(out)
    }

    fn exec(&self, args: &Value) -> Result<Value> {
        if !self.exec_enabled {
            bail!("exec() is disabled; set \"codeExec\": true in pi-agents.json to allow shell commands");
        }
        let cmd = str_arg(args, "cmd").ok_or_else(|| anyhow!("exec(cmd) needs a command"))?;
        let timeout = args.get("timeout").and_then(Value::as_u64).unwrap_or(120);
        let env = self
            .host
            .as_ref()
            .map(|h| h.shell_env())
            .unwrap_or_default();
        self.stats.lock().unwrap().execs += 1;
        let (code, output) = self.timed(|| {
            self.handle
                .block_on(run_shell(cmd, &self.cwd, &env, timeout))
        });
        Ok(json!({ "code": code, "output": output }))
    }
}

const PRELUDE: &str = r#"
"use strict";
globalThis.__out = [];
const __fmt = (v) => typeof v === "string" ? v : (v === undefined ? "undefined" : JSON.stringify(v, null, 2));
globalThis.print = (...a) => { __out.push(a.map(__fmt).join(" ")); };
globalThis.console = { log: print, info: print, warn: print, error: print };
const __call = (op, args) => {
  const r = JSON.parse(__host(op, JSON.stringify(args === undefined ? {} : args)));
  if (r.error !== undefined) throw new Error(r.error);
  return r.ok;
};
globalThis.read = (path, o) => __call("read", Object.assign({ path }, o || {}));
globalThis.ls = (path) => __call("ls", { path: path || "." });
globalThis.glob = (pattern, o) => __call("glob", Object.assign({ pattern }, o || {}));
globalThis.grep = (pattern, o) => __call("grep", Object.assign({ pattern: pattern instanceof RegExp ? pattern.source : pattern,
  ignoreCase: pattern instanceof RegExp ? pattern.ignoreCase : undefined }, o || {}));
globalThis.agent = (prompt, o) => __call("agent", Object.assign({ prompt }, o || {}));
globalThis.agents = (list) => __call("agents", { list });
globalThis.exec = (cmd, o) => __call("exec", Object.assign({ cmd }, o || {}));
globalThis.workflow = (name, inputs) => __call("workflow", { name, inputs: inputs || {} });
"#;

fn cap_bytes(s: &str, max: usize, stats: &mut Stats) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    stats.truncated = true;
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [truncated to {max} bytes]", &s[..end])
}

/// Run `script` to completion on the current (blocking) thread.
pub fn run(script: &str, ops: Arc<Ops>, timeout: Duration, output_cap: usize) -> CodeResult {
    use rquickjs::{Context, Function, Runtime};
    let start = Instant::now();
    let fail = |e: String, ops: &Ops| CodeResult {
        ok: false,
        output: String::new(),
        result: Value::Null,
        error: Some(e),
        stats: ops.stats.lock().unwrap().clone(),
        elapsed_ms: start.elapsed().as_millis() as u64,
    };
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return fail(format!("cannot start JS runtime: {e}"), &ops),
    };
    rt.set_memory_limit(MEMORY_LIMIT);
    rt.set_max_stack_size(1024 * 1024);
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let ops = ops.clone();
        let timed_out = timed_out.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            if ops.cancel.load(Ordering::SeqCst) {
                return true;
            }
            let busy = start
                .elapsed()
                .saturating_sub(*ops.host_time.lock().unwrap());
            if busy > timeout {
                timed_out.store(true, Ordering::SeqCst);
                return true;
            }
            false
        })));
    }
    let ctx = match Context::full(&rt) {
        Ok(c) => c,
        Err(e) => return fail(format!("cannot create JS context: {e}"), &ops),
    };

    let wrapped = format!(
        "(async () => {{\n{script}\n}})().then(v => {{ globalThis.__done = true; globalThis.__result = v; }}, \
         e => {{ globalThis.__done = true; globalThis.__error = (e && e.stack) ? String(e) + \"\\n\" + e.stack : String(e); }});"
    );
    let ops_js = ops.clone();
    let setup: rquickjs::Result<()> = ctx.with(|ctx| {
        let host = Function::new(ctx.clone(), move |op: String, args: String| -> String {
            let args: Value = serde_json::from_str(&args).unwrap_or(Value::Null);
            match ops_js.call(&op, args) {
                Ok(v) => json!({ "ok": v }).to_string(),
                Err(e) => json!({ "error": format!("{e:#}") }).to_string(),
            }
        })?;
        ctx.globals().set("__host", host)?;
        ctx.eval::<(), _>(PRELUDE)?;
        Ok(())
    });
    if let Err(e) = setup {
        return fail(format!("setup failed: {e}"), &ops);
    }

    let mut error: Option<String> = ctx.with(|ctx| match ctx.eval::<(), _>(wrapped.as_str()) {
        Ok(()) => None,
        Err(rquickjs::Error::Exception) => {
            let exc = ctx.catch();
            Some(
                exc.as_exception()
                    .map(|e| format!("{e}"))
                    .unwrap_or_else(|| format!("{exc:?}")),
            )
        }
        Err(e) => Some(e.to_string()),
    });
    if error.is_none() {
        loop {
            match rt.execute_pending_job() {
                Ok(true) => continue,
                Ok(false) => break,
                Err(_) => {
                    error = Some("uncaught error in a pending job".into());
                    break;
                }
            }
        }
    }

    let (out_text, result_json, js_error, done) = ctx.with(|ctx| {
        let g = ctx.globals();
        let out: String = ctx
            .eval::<String, _>("__out.join(\"\\n\")")
            .unwrap_or_default();
        let res: Option<String> = ctx
            .eval::<Option<String>, _>(
                "globalThis.__result === undefined ? null : JSON.stringify(globalThis.__result, null, 2)",
            )
            .ok()
            .flatten();
        let err: Option<String> = g.get::<_, Option<String>>("__error").ok().flatten();
        let done: bool = g.get::<_, Option<bool>>("__done").ok().flatten().unwrap_or(false);
        (out, res, err, done)
    });
    if timed_out.load(Ordering::SeqCst) {
        error = Some(format!(
            "script timed out after {}ms of execution",
            timeout.as_millis()
        ));
    } else if ops.cancel.load(Ordering::SeqCst) {
        error = Some("stopped".into());
    } else if error.is_none() {
        error = js_error;
        if error.is_none() && !done {
            error = Some("script did not finish (an awaited promise never settled)".into());
        }
    }

    let mut stats = ops.stats.lock().unwrap().clone();
    let output = cap_bytes(&out_text, output_cap, &mut stats);
    let result = match result_json {
        Some(s) => {
            let capped = cap_bytes(&s, output_cap, &mut stats);
            serde_json::from_str(&capped).unwrap_or(Value::String(capped))
        }
        None => Value::Null,
    };
    CodeResult {
        ok: error.is_none(),
        output,
        result,
        error,
        stats,
        elapsed_ms: start.elapsed().as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::engine::{AgentOut, UsageTap};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct EchoHost {
        n: AtomicUsize,
        stopped: Mutex<Vec<String>>,
        /// Agent run time in ms (default 200).
        delay_ms: u64,
    }
    impl Host for EchoHost {
        fn run_agent(&self, req: AgentReq, _tap: UsageTap) -> BoxFut<Result<AgentOut>> {
            let id = format!("ag{}", self.n.fetch_add(1, Ordering::SeqCst));
            let delay = if self.delay_ms == 0 {
                200
            } else {
                self.delay_ms
            };
            Box::pin(async move {
                if let Some(st) = &req.started {
                    let _ = st.send(id.clone());
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                Ok(AgentOut {
                    id,
                    ok: true,
                    status: "done".into(),
                    text: format!("{}:{}", req.agent.unwrap_or_default(), req.prompt),
                    cost: 0.5,
                    worktree: None,
                })
            })
        }
        fn resume_agent(&self, _: String, _: String, _: UsageTap) -> BoxFut<Result<AgentOut>> {
            unimplemented!()
        }
        fn stop_agent(&self, id: &str) {
            self.stopped.lock().unwrap().push(id.to_string());
        }
        fn project_dir(&self) -> PathBuf {
            PathBuf::from("/")
        }
        fn shell_env(&self) -> Vec<(String, String)> {
            vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())]
        }
    }

    fn project() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let p = t.path();
        std::fs::create_dir_all(p.join("src/a")).unwrap();
        std::fs::write(
            p.join("src/main.rs"),
            "fn main() {\n    // TODO one\n    x.unwrap();\n}\n",
        )
        .unwrap();
        std::fs::write(
            p.join("src/a/lib.rs"),
            "// TODO two\nfn f() { y.unwrap(); z.unwrap(); }\n",
        )
        .unwrap();
        std::fs::write(p.join("ignored.log"), "TODO in ignored\n").unwrap();
        std::fs::write(p.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(
            t.path().parent().unwrap().join("outside-secret.txt"),
            "nope",
        )
        .ok();
        t
    }

    struct FakeRunner {
        stopped: Mutex<Vec<String>>,
    }
    impl WorkflowRunner for FakeRunner {
        fn start(
            &self,
            name: String,
            inputs: serde_json::Map<String, Value>,
        ) -> BoxFut<Result<(String, tokio::sync::oneshot::Receiver<Value>)>> {
            Box::pin(async move {
                if name == "nope" {
                    bail!("no workflow named \"nope\"");
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(json!({
                    "status": "done",
                    "output": format!("{name} with {}", Value::Object(inputs)),
                    "cost": 0.25,
                }));
                Ok(("wf-1".to_string(), rx))
            })
        }
        fn stop(&self, run_id: &str) {
            self.stopped.lock().unwrap().push(run_id.to_string());
        }
    }

    fn ops(dir: &Path, host: Arc<EchoHost>, exec: bool) -> Arc<Ops> {
        let root = dir.canonicalize().unwrap();
        Arc::new(Ops::new(
            root.clone(),
            root,
            Some(host),
            Some(Arc::new(FakeRunner {
                stopped: Mutex::new(vec![]),
            })),
            tokio::runtime::Handle::current(),
            exec,
        ))
    }

    async fn go(dir: &Path, script: &str, exec: bool, timeout_ms: u64) -> CodeResult {
        let ops = ops(dir, Arc::new(EchoHost::default()), exec);
        let script = script.to_string();
        tokio::task::spawn_blocking(move || {
            run(&script, ops, Duration::from_millis(timeout_ms), 20 * 1024)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn aggregates_with_grep_glob_read() {
        let t = project();
        let r = go(
            t.path(),
            r#"
            const counts = {};
            for (const m of grep("unwrap\\(", { glob: "*.rs" })) counts[m.file] = (counts[m.file] || 0) + 1;
            print("files:", glob("**/*.rs").sort().join(","));
            const todos = grep(/todo/i).map(m => `${m.file}:${m.line}`);
            return { counts, todos, first: read("src/main.rs", { offset: 2, limit: 1 }).trim(), dir: ls("src").map(e => e.name) };
            "#,
            false,
            5000,
        )
        .await;
        assert!(r.ok, "{:?}", r.error);
        assert_eq!(r.output, "files: src/a/lib.rs,src/main.rs");
        // One match per line: both unwraps in lib.rs are on the same line.
        assert_eq!(r.result["counts"]["src/a/lib.rs"], 1);
        assert_eq!(r.result["counts"]["src/main.rs"], 1);
        let todos = r.result["todos"].as_array().unwrap();
        assert_eq!(todos.len(), 2, "gitignored file must be skipped: {todos:?}");
        assert_eq!(r.result["first"], "// TODO one");
        assert_eq!(r.result["dir"], json!(["a", "main.rs"]));
        assert_eq!(r.stats.greps, 2);
    }

    #[tokio::test]
    async fn refuses_paths_outside_the_project() {
        let t = project();
        let r = go(
            t.path(),
            r#"return read("../outside-secret.txt");"#,
            false,
            5000,
        )
        .await;
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("outside the project"));
        let r = go(
            t.path(),
            r#"try { read("/etc/hosts") } catch (e) { return "caught: " + e.message }"#,
            false,
            5000,
        )
        .await;
        assert!(r.ok);
        assert!(r.result.as_str().unwrap().contains("outside the project"));
    }

    #[tokio::test]
    async fn timeout_exec_gate_and_errors() {
        let t = project();
        let r = go(t.path(), "while (true) {}", false, 300).await;
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("timed out"));

        let r = go(t.path(), r#"return exec("echo hi")"#, false, 5000).await;
        assert!(r.error.unwrap().contains("disabled"));
        let r = go(t.path(), r#"return exec("echo hi")"#, true, 5000).await;
        assert_eq!(r.result["output"], "hi\n");

        let r = go(t.path(), "throw new Error('bad thing')", false, 5000).await;
        assert!(r.error.unwrap().contains("bad thing"));
        let r = go(t.path(), "syntax error here(", false, 5000).await;
        assert!(!r.ok);
    }

    #[tokio::test]
    async fn parallel_agents_do_not_count_against_timeout() {
        let t = project();
        // Each fake agent sleeps 200ms; the JS timeout is 150ms but waiting is not counted.
        let r = go(
            t.path(),
            r#"
            const rs = agents([{ prompt: "a", type: "explore" }, { prompt: "b" }]);
            const one = await agent("c");
            return rs.map(r => r.text).concat([one.text]);
            "#,
            false,
            150,
        )
        .await;
        assert!(r.ok, "{:?}", r.error);
        assert_eq!(r.result, json!(["explore:a", ":b", ":c"]));
        assert_eq!(r.stats.agents, 3);
        assert!((r.stats.cost - 1.5).abs() < 1e-9);
    }

    #[tokio::test]
    async fn caps_output() {
        let t = project();
        let r = go(
            t.path(),
            r#"print("x".repeat(50000)); return 1"#,
            false,
            5000,
        )
        .await;
        assert!(r.ok);
        assert!(r.output.len() < 21 * 1024 && r.output.contains("truncated"));
        assert!(r.stats.truncated);
    }

    #[tokio::test]
    async fn workflow_from_a_script() {
        let t = project();
        let r = go(
            t.path(),
            r#"
            const w = workflow("review", { target: "HEAD~1" });
            let err = "";
            try { workflow("nope") } catch (e) { err = e.message }
            return { w, err };
            "#,
            false,
            5000,
        )
        .await;
        assert!(r.ok, "{:?}", r.error);
        assert_eq!(r.result["w"]["runId"], "wf-1");
        assert_eq!(
            r.result["w"]["output"],
            "review with {\"target\":\"HEAD~1\"}"
        );
        assert!(r.result["err"]
            .as_str()
            .unwrap()
            .contains("no workflow named"));
        assert_eq!(r.stats.workflows, 1);
        assert!((r.stats.cost - 0.25).abs() < 1e-9);
    }

    #[tokio::test]
    async fn stop_interrupts_script_and_stops_its_agents() {
        let t = project();
        let host = Arc::new(EchoHost {
            delay_ms: 600,
            ..Default::default()
        });
        let o = ops(t.path(), host.clone(), false);
        let o2 = o.clone();
        let task = tokio::task::spawn_blocking(move || {
            run(
                "const r = agents([{prompt: 'a'}, {prompt: 'b'}]); while (true) {}",
                o2,
                Duration::from_secs(30),
                1024,
            )
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        o.stop();
        let r = task.await.unwrap();
        let mut stopped = host.stopped.lock().unwrap().clone();
        stopped.sort();
        assert_eq!(stopped, vec!["ag0".to_string(), "ag1".to_string()]);
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("stopped"));
    }
}

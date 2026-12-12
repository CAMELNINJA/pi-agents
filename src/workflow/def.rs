//! Workflow files: YAML that describes steps the core runs on its own, outside the main
//! agent's context. Unknown keys are errors so typos fail loudly instead of being ignored.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

pub const DEFAULT_LOOP_MAX: u32 = 3;
pub const DEFAULT_FOREACH_LIMIT: usize = 20;
pub const MAX_LOOP: u32 = 20;
pub const MAX_FOREACH: usize = 100;

/// Result fields; a parallel child cannot use these as its id.
const RESERVED: &[&str] = &[
    "status",
    "output",
    "json",
    "items",
    "agent",
    "exit_code",
    "iterations",
    "error",
    "cost",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub when_to_use: Option<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputDef>,
    #[serde(default)]
    pub budget: Option<Budget>,
    /// Upper bound on agents/commands this run executes at once (the global
    /// `maxConcurrent` still applies on top).
    #[serde(default)]
    pub concurrency: Option<usize>,
    pub steps: Vec<Step>,
    /// Template for what the main agent gets back; default: the last step's output.
    #[serde(default)]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputDef {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: Option<Value>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub max_usd: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    /// Run only when this template is truthy.
    #[serde(default)]
    pub when: Option<String>,
    /// A failed step does not fail the workflow.
    #[serde(default)]
    pub continue_on_error: bool,

    // agent step
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// JSON Schema the agent's final answer must match (parsed into `.json`).
    #[serde(default)]
    pub schema: Option<Value>,

    // shell step
    #[serde(default)]
    pub run: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,

    // parallel step
    #[serde(default)]
    pub parallel: Option<Vec<Step>>,

    // foreach step
    #[serde(default)]
    pub foreach: Option<String>,
    #[serde(default, rename = "as")]
    pub as_name: Option<String>,
    #[serde(default)]
    pub step: Option<Box<Step>>,
    #[serde(default)]
    pub limit: Option<usize>,

    #[serde(default, rename = "loop")]
    pub loop_def: Option<LoopDef>,

    // memory step
    #[serde(default)]
    pub memory: Option<MemoryStep>,
}

/// Searches local memory (notes, decisions, earlier reports) for the current project.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryStep {
    pub search: String,
    /// Restrict to these kinds (note, decision, agent, workflow).
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopDef {
    #[serde(default = "default_loop_max")]
    pub max: u32,
    pub until: Until,
    /// Message sent to the agent (or ignored for shell steps) when `until` is not met.
    #[serde(default)]
    pub feedback: Option<String>,
    /// `fail` (default) or `continue`.
    #[serde(default)]
    pub on_exhausted: Option<String>,
}

fn default_loop_max() -> u32 {
    DEFAULT_LOOP_MAX
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Until {
    /// Shell command; met when it exits 0.
    #[serde(default)]
    pub run: Option<String>,
    /// Met when the step output contains this text.
    #[serde(default)]
    pub output_contains: Option<String>,
    /// Path inside the step result (e.g. `json.gaps`); met when missing or empty.
    #[serde(default)]
    pub empty: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Agent,
    Run,
    Parallel,
    Foreach,
    Memory,
}

impl Step {
    pub fn kind(&self) -> Result<Kind> {
        let kinds: Vec<Kind> = [
            (self.prompt.is_some(), Kind::Agent),
            (self.run.is_some(), Kind::Run),
            (self.parallel.is_some(), Kind::Parallel),
            (self.foreach.is_some(), Kind::Foreach),
            (self.memory.is_some(), Kind::Memory),
        ]
        .into_iter()
        .filter_map(|(on, k)| on.then_some(k))
        .collect();
        match kinds.as_slice() {
            [k] => Ok(*k),
            [] => bail!(
                "step \"{}\" needs one of: prompt (agent step), run, parallel, foreach, memory",
                self.id
            ),
            _ => bail!(
                "step \"{}\" mixes prompt/run/parallel/foreach/memory; use exactly one",
                self.id
            ),
        }
    }
}

pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
        && id.len() <= 40
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn parse(text: &str) -> Result<Workflow> {
    let wf: Workflow = serde_yaml_ng::from_str(text)?;
    Ok(wf)
}

pub fn load(path: &Path) -> Result<Workflow> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid workflow {}", path.display()))
}

/// `steps.<id>` references in a template.
fn step_refs(tpl: &str) -> Vec<String> {
    let mut out = Vec::new();
    for expr in crate::workflow::template::exprs(tpl) {
        if let Some(rest) = expr.strip_prefix("steps.") {
            let id = rest.split('.').next().unwrap_or("");
            out.push(id.to_string());
        }
    }
    out
}

impl Workflow {
    /// Structural checks; `agents` are the subagent names that exist right now.
    pub fn validate(&self, agents: &[String]) -> Result<()> {
        if !valid_id(&self.name) {
            bail!(
                "workflow name \"{}\" must match [A-Za-z][A-Za-z0-9_-]{{0,39}}",
                self.name
            );
        }
        if self.steps.is_empty() {
            bail!("workflow \"{}\" has no steps", self.name);
        }
        if let Some(b) = &self.budget {
            if b.max_usd.is_nan() || b.max_usd <= 0.0 {
                bail!("budget.max_usd must be > 0");
            }
        }
        if self.concurrency == Some(0) {
            bail!("concurrency must be at least 1");
        }
        for name in self.inputs.keys() {
            if !valid_id(name) {
                bail!("input name \"{name}\" is not a valid identifier");
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for step in &self.steps {
            check_step(step, agents, &seen, false)
                .with_context(|| format!("step \"{}\"", step.id))?;
            if !seen.insert(step.id.as_str()) {
                bail!("duplicate step id \"{}\"", step.id);
            }
        }
        if let Some(out) = &self.output {
            for r in step_refs(out) {
                if !seen.contains(r.as_str()) {
                    bail!("output refers to unknown step \"{r}\"");
                }
            }
        }
        Ok(())
    }

    /// Inputs merged with defaults; a required input without a value is an error.
    pub fn resolve_inputs(&self, given: &serde_json::Map<String, Value>) -> Result<Value> {
        let mut out = serde_json::Map::new();
        for (k, v) in given {
            if !self.inputs.contains_key(k) {
                let known: Vec<_> = self.inputs.keys().cloned().collect();
                bail!(
                    "unknown input \"{k}\" for workflow {}; inputs: {}",
                    self.name,
                    if known.is_empty() {
                        "none".into()
                    } else {
                        known.join(", ")
                    }
                );
            }
            out.insert(k.clone(), v.clone());
        }
        for (k, def) in &self.inputs {
            if out.contains_key(k) {
                continue;
            }
            match &def.default {
                Some(d) => {
                    out.insert(k.clone(), d.clone());
                }
                None if def.required => bail!("input \"{k}\" is required"),
                None => {
                    out.insert(k.clone(), Value::String(String::new()));
                }
            }
        }
        Ok(Value::Object(out))
    }
}

fn check_step(step: &Step, agents: &[String], earlier: &HashSet<&str>, nested: bool) -> Result<()> {
    if !valid_id(&step.id) {
        bail!("id must match [A-Za-z][A-Za-z0-9_-]{{0,39}}");
    }
    let kind = step.kind()?;
    let agent_only = [
        ("agent", step.agent.is_some()),
        ("model", step.model.is_some()),
        ("thinking", step.thinking.is_some()),
        ("isolation", step.isolation.is_some()),
        ("schema", step.schema.is_some()),
    ];
    if kind != Kind::Agent {
        if let Some((k, _)) = agent_only.iter().find(|(_, on)| *on) {
            bail!("\"{k}\" only applies to agent steps (with prompt)");
        }
    }
    if kind != Kind::Run && step.timeout_secs.is_some() {
        bail!("timeout_secs only applies to run steps");
    }
    if kind != Kind::Foreach
        && (step.as_name.is_some() || step.step.is_some() || step.limit.is_some())
    {
        bail!("as/step/limit only apply to foreach steps");
    }
    if let Some(iso) = &step.isolation {
        if iso != "worktree" && iso != "none" {
            bail!("isolation must be \"worktree\" or \"none\"");
        }
    }
    if let Some(a) = &step.agent {
        if !agents.iter().any(|n| n == a) {
            bail!("unknown agent \"{a}\"; available: {}", agents.join(", "));
        }
    }
    if let Some(s) = &step.schema {
        if !s.is_object() {
            bail!("schema must be a JSON Schema object");
        }
    }
    if let Some(l) = &step.loop_def {
        if !matches!(kind, Kind::Agent | Kind::Run) {
            bail!("loop only applies to agent and run steps");
        }
        if l.max == 0 || l.max > MAX_LOOP {
            bail!("loop.max must be between 1 and {MAX_LOOP}");
        }
        let u = &l.until;
        let n = [
            u.run.is_some(),
            u.output_contains.is_some(),
            u.empty.is_some(),
        ]
        .iter()
        .filter(|b| **b)
        .count();
        if n != 1 {
            bail!("loop.until needs exactly one of run, output_contains, empty");
        }
        if let Some(e) = l.on_exhausted.as_deref() {
            if e != "fail" && e != "continue" {
                bail!("loop.on_exhausted must be \"fail\" or \"continue\"");
            }
        }
    }
    let templates = [
        step.when.as_deref(),
        step.prompt.as_deref(),
        step.run.as_deref(),
        step.foreach.as_deref(),
        step.loop_def.as_ref().and_then(|l| l.feedback.as_deref()),
        step.loop_def.as_ref().and_then(|l| l.until.run.as_deref()),
        step.memory.as_ref().map(|m| m.search.as_str()),
    ];
    for tpl in templates.into_iter().flatten() {
        for r in step_refs(tpl) {
            if !earlier.contains(r.as_str()) {
                bail!("refers to steps.{r}, which is not an earlier top-level step");
            }
        }
    }
    match kind {
        Kind::Parallel => {
            let children = step.parallel.as_ref().unwrap();
            if children.is_empty() {
                bail!("parallel has no steps");
            }
            let mut ids = HashSet::new();
            for c in children {
                if !matches!(c.kind()?, Kind::Agent | Kind::Run) {
                    bail!("parallel steps must be agent or run steps (\"{}\")", c.id);
                }
                check_step(c, agents, earlier, true).with_context(|| format!("\"{}\"", c.id))?;
                if RESERVED.contains(&c.id.as_str()) {
                    bail!(
                        "\"{}\" is reserved inside parallel (it is a result field)",
                        c.id
                    );
                }
                if !ids.insert(c.id.as_str()) {
                    bail!("duplicate id \"{}\" inside parallel", c.id);
                }
            }
        }
        Kind::Foreach => {
            let child = step
                .step
                .as_ref()
                .ok_or_else(|| anyhow!("foreach needs a `step`"))?;
            if !matches!(child.kind()?, Kind::Agent | Kind::Run) {
                bail!("foreach step must be an agent or run step");
            }
            check_step(child, agents, earlier, true)?;
            if let Some(l) = step.limit {
                if l == 0 || l > MAX_FOREACH {
                    bail!("limit must be between 1 and {MAX_FOREACH}");
                }
            }
            if let Some(a) = &step.as_name {
                if !valid_id(a) || matches!(a.as_str(), "steps" | "inputs" | "loop" | "until") {
                    bail!("as: \"{a}\" is not a usable name");
                }
            }
        }
        Kind::Memory => {
            let m = step.memory.as_ref().unwrap();
            if m.search.trim().is_empty() {
                bail!("memory.search must not be empty");
            }
            for k in &m.kinds {
                crate::memory::check_kind(k)?;
            }
            if let Some(l) = m.limit {
                if l == 0 || l > crate::memory::MAX_LIMIT {
                    bail!(
                        "memory.limit must be between 1 and {}",
                        crate::memory::MAX_LIMIT
                    );
                }
            }
        }
        _ => {}
    }
    let _ = nested;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents() -> Vec<String> {
        vec![
            "general-purpose".into(),
            "explore".into(),
            "implementor".into(),
        ]
    }

    const GOOD: &str = r#"
name: review
description: Review things
inputs:
  target: { description: "what", default: "HEAD" }
  extra: { required: true }
budget: { max_usd: 0.5 }
steps:
  - id: scan
    parallel:
      - id: bugs
        agent: explore
        prompt: "Bugs in {{ inputs.target }}"
        schema: { type: object, required: [findings] }
      - id: lint
        run: "echo ok"
  - id: fix
    when: "{{ steps.scan.bugs.json.findings }}"
    agent: implementor
    prompt: "Fix {{ steps.scan.bugs.json.findings }}"
    loop:
      max: 2
      until: { run: "true" }
      feedback: "still failing: {{ until.output }}"
  - id: each
    foreach: "{{ steps.scan.bugs.json.findings }}"
    as: finding
    step: { id: one, prompt: "Look at {{ finding }}" }
output: "{{ steps.fix.output }}"
"#;

    #[test]
    fn parses_and_validates() {
        let wf = parse(GOOD).unwrap();
        wf.validate(&agents()).unwrap();
        assert_eq!(wf.steps.len(), 3);
        assert_eq!(wf.steps[0].kind().unwrap(), Kind::Parallel);
        assert_eq!(wf.steps[1].loop_def.as_ref().unwrap().max, 2);
        assert_eq!(wf.steps[2].as_name.as_deref(), Some("finding"));
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = parse("name: x\nsteps: []\nbogus: 1\n").unwrap_err();
        assert!(format!("{err:#}").contains("bogus"), "{err:#}");
        let err = parse("name: x\nsteps:\n  - id: a\n    promt: hi\n").unwrap_err();
        assert!(format!("{err:#}").contains("promt"), "{err:#}");
    }

    fn invalid(yaml: &str) -> String {
        let wf = parse(yaml).unwrap();
        format!("{:#}", wf.validate(&agents()).unwrap_err())
    }

    #[test]
    fn rejects_bad_structure() {
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    prompt: p\n    run: r\n")
                .contains("exactly one")
        );
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    run: r\n    model: m\n")
                .contains("only applies to agent")
        );
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    agent: nope\n    prompt: p\n")
                .contains("unknown agent")
        );
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    run: r\n  - id: a\n    run: r\n")
                .contains("duplicate")
        );
        assert!(invalid("name: x\nsteps:\n  - id: a\n    run: \"{{ steps.b.output }}\"\n  - id: b\n    run: r\n").contains("not an earlier"));
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    prompt: p\n    loop: { until: {} }\n")
                .contains("exactly one of")
        );
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    foreach: \"{{ inputs.x }}\"\n")
                .contains("needs a `step`")
        );
        assert!(invalid("name: x\nsteps: []\n").contains("no steps"));
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    memory: { search: \" \" }\n")
                .contains("must not be empty")
        );
        assert!(invalid(
            "name: x\nsteps:\n  - id: a\n    memory: { search: q, kinds: [secret] }\n"
        )
        .contains("unknown memory kind"));
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    memory: { search: q, limit: 0 }\n")
                .contains("between 1")
        );
        assert!(
            invalid("name: x\nsteps:\n  - id: a\n    memory: { search: q }\n    run: r\n")
                .contains("exactly one")
        );
        assert!(invalid("name: x\nsteps:\n  - id: p\n    parallel:\n      - id: m\n        memory: { search: q }\n").contains("agent or run"));
        assert!(
            parse("name: x\nsteps:\n  - id: a\n    memory: { search: q, bogus: 1 }\n").is_err()
        );
    }

    #[test]
    fn resolves_inputs() {
        let wf = parse(GOOD).unwrap();
        let mut given = serde_json::Map::new();
        assert!(wf.resolve_inputs(&given).is_err());
        given.insert("extra".into(), "e".into());
        let v = wf.resolve_inputs(&given).unwrap();
        assert_eq!(v["target"], "HEAD");
        assert_eq!(v["extra"], "e");
        given.insert("nope".into(), "x".into());
        assert!(wf.resolve_inputs(&given).is_err());
    }
}

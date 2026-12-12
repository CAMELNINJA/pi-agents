//! Durable run records: `<state>/workflow-runs/<run-id>.json`. A record keeps every
//! finished top-level step result so `resume` can skip them.

use crate::config;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const KEEP: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunState {
    pub run_id: String,
    pub workflow: String,
    pub path: PathBuf,
    /// Hash of the workflow file the run used; resume refuses a changed file.
    pub hash: String,
    pub parent_session: String,
    pub inputs: Value,
    /// running | done | failed | stopped | budget_exhausted
    pub status: String,
    #[serde(default)]
    pub steps: Map<String, Value>,
    #[serde(default)]
    pub cost: f64,
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub resumed_from: Option<String>,
}

pub fn runs_dir() -> PathBuf {
    config::state_root().join("workflow-runs")
}

/// FNV-1a: stable across builds, which `DefaultHasher` does not promise.
pub fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

pub fn save_in(dir: &Path, st: &RunState) -> Result<()> {
    config::private_dir(dir)?;
    let path = dir.join(format!("{}.json", st.run_id));
    let tmp = dir.join(format!(".{}.json.tmp", st.run_id));
    std::fs::write(&tmp, serde_json::to_vec_pretty(st)?)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

pub fn save(st: &RunState) -> Result<()> {
    save_in(&runs_dir(), st)
}

pub fn load_in(dir: &Path, run_id: &str) -> Option<RunState> {
    if run_id.contains('/') || run_id.contains("..") {
        return None;
    }
    let text = std::fs::read_to_string(dir.join(format!("{run_id}.json"))).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn load(run_id: &str) -> Option<RunState> {
    load_in(&runs_dir(), run_id)
}

/// Newest first.
pub fn list_in(dir: &Path) -> Vec<RunState> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<RunState> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().and_then(|e| e.to_str()) == Some("json")
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(".")
                    .starts_with('.')
        })
        .filter_map(|p| serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok())
        .collect();
    out.sort_by_key(|r: &RunState| std::cmp::Reverse(r.started_at));
    out
}

pub fn list() -> Vec<RunState> {
    list_in(&runs_dir())
}

/// Drop the oldest finished records beyond `KEEP`.
pub fn prune_in(dir: &Path) {
    for st in list_in(dir).into_iter().skip(KEEP) {
        if st.status != "running" {
            let _ = std::fs::remove_file(dir.join(format!("{}.json", st.run_id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(id: &str, at: u64) -> RunState {
        RunState {
            run_id: id.into(),
            workflow: "w".into(),
            path: "/x.yaml".into(),
            hash: hash("abc"),
            parent_session: "s".into(),
            inputs: Value::Null,
            status: "done".into(),
            steps: Map::new(),
            cost: 0.0,
            started_at: at,
            finished_at: None,
            output: None,
            error: None,
            resumed_from: None,
        }
    }

    #[test]
    fn saves_lists_and_loads() {
        let t = tempfile::tempdir().unwrap();
        save_in(t.path(), &st("wf-a", 1)).unwrap();
        save_in(t.path(), &st("wf-b", 2)).unwrap();
        let all = list_in(t.path());
        assert_eq!(all[0].run_id, "wf-b");
        assert_eq!(load_in(t.path(), "wf-a").unwrap().started_at, 1);
        assert!(load_in(t.path(), "../etc").is_none());
        assert_eq!(hash("abc"), hash("abc"));
        assert_ne!(hash("abc"), hash("abd"));
    }
}

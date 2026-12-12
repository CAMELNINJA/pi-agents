//! Durable per-agent records: `<state>/sessions/<parent session>/<agent id>.json` plus
//! a human-readable `<agent id>.log` that `pi-agents tail` and Rex panes follow.

use crate::config;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
}

impl Status {
    pub fn is_final(self) -> bool {
        self != Status::Running
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub repo_root: PathBuf,
    pub base: String,
    /// Set once the agent finished: false means the worktree was clean and removed.
    #[serde(default)]
    pub kept: bool,
}

/// What started an agent when it was not the main agent: a workflow run or a code-mode
/// script (`workflow` is then `"code"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Origin {
    pub workflow: String,
    pub run_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub agent_type: String,
    pub description: String,
    pub status: Status,
    #[serde(default)]
    pub model: Option<String>,
    pub cwd: PathBuf,
    pub parent_session: String,
    #[serde(default)]
    pub session_file: Option<PathBuf>,
    #[serde(default)]
    pub forked: bool,
    #[serde(default)]
    pub worktree: Option<WorktreeInfo>,
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub report: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

pub fn sanitize(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if s.is_empty() {
        "unknown".into()
    } else {
        s
    }
}

pub fn sessions_root() -> PathBuf {
    config::state_root().join("sessions")
}

pub fn dir_for(parent_session: &str) -> PathBuf {
    sessions_root().join(sanitize(parent_session))
}

pub fn record_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

pub fn log_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.log"))
}

/// Atomic write (tmp + rename) so readers never see a half-written record.
pub fn save(dir: &Path, rec: &Record) -> Result<()> {
    config::private_dir(dir)?;
    let path = record_path(dir, &rec.id);
    let tmp = dir.join(format!(".{}.json.tmp", rec.id));
    std::fs::write(&tmp, serde_json::to_vec_pretty(rec)?)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

pub fn load(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Every record under the state root, newest first, with the dir it lives in.
pub fn load_all() -> Vec<(Record, PathBuf)> {
    load_all_in(&sessions_root())
}

pub fn load_all_in(root: &Path) -> Vec<(Record, PathBuf)> {
    let mut out = Vec::new();
    let Ok(dirs) = std::fs::read_dir(root) else {
        return out;
    };
    for dir in dirs
        .filter_map(|d| d.ok())
        .map(|d| d.path())
        .filter(|p| p.is_dir())
    {
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.filter_map(|f| f.ok()).map(|f| f.path()) {
            let is_record = file.extension().and_then(|e| e.to_str()) == Some("json")
                && !file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .starts_with('.');
            if is_record {
                if let Some(rec) = load(&file) {
                    out.push((rec, dir.clone()));
                }
            }
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.0.started_at));
    out
}

/// Find by full id or unique prefix.
pub fn find(id: &str) -> Option<(Record, PathBuf)> {
    find_in(&sessions_root(), id)
}

pub fn find_in(root: &Path, id: &str) -> Option<(Record, PathBuf)> {
    let all = load_all_in(root);
    if let Some(hit) = all.iter().find(|(r, _)| r.id == id) {
        return Some(hit.clone());
    }
    let mut matches = all.into_iter().filter(|(r, _)| r.id.starts_with(id));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

/// pi names session files `<timestamp>_<id>.jsonl`; pick the newest match.
pub fn find_session_file(session_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let suffix = format!("_{session_id}.jsonl");
    std::fs::read_dir(session_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

pub fn append_log(path: &Path, text: &str) {
    use std::io::Write;
    let open = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    if let Ok(mut f) = open {
        let _ = if text.ends_with('\n') {
            f.write_all(text.as_bytes())
        } else {
            writeln!(f, "{text}")
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, started: u64) -> Record {
        Record {
            id: id.into(),
            agent_type: "explore".into(),
            description: "d".into(),
            status: Status::Running,
            model: None,
            cwd: "/tmp".into(),
            parent_session: "p".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: started,
            finished_at: None,
            usage: Usage::default(),
            report: None,
            error: None,
            pid: None,
            runs: 1,
            origin: None,
        }
    }

    #[test]
    fn save_load_find_by_prefix() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("parent");
        save(&dir, &rec("abc123", 1)).unwrap();
        save(&dir, &rec("abd999", 2)).unwrap();
        let all = load_all_in(root.path());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0.id, "abd999");
        assert_eq!(find_in(root.path(), "abc").unwrap().0.id, "abc123");
        assert!(find_in(root.path(), "ab").is_none(), "ambiguous prefix");
        assert!(find_in(root.path(), "zz").is_none());
    }

    #[test]
    fn finds_newest_session_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("2026-01-01_x1.jsonl"), "").unwrap();
        std::fs::write(dir.path().join("2026-01-01_other.jsonl"), "").unwrap();
        assert!(find_session_file(dir.path(), "x1")
            .unwrap()
            .ends_with("2026-01-01_x1.jsonl"));
        assert!(find_session_file(dir.path(), "nope").is_none());
    }

    #[test]
    fn sanitizes_ids() {
        assert_eq!(sanitize("../../etc"), "______etc");
        assert_eq!(sanitize(""), "unknown");
    }
}

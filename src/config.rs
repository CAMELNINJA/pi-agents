//! Paths and the optional user config file `~/.pi/agent/pi-agents.json`.

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// Open a Rex pane that follows each agent's log (only inside Rex).
    pub rex_panes: bool,
    /// Seconds a finished agent's Rex pane stays open.
    pub rex_linger_secs: u64,
    /// Variable names passed to subagents even though they look like secrets.
    pub env_allow: Vec<String>,
    /// Extension files or package dirs loaded into every subagent (`-e`).
    pub subagent_extensions: Vec<String>,
    /// Upper bound on subagents running at the same time.
    pub max_concurrent: usize,
    /// Byte cap on the report handed back to the main agent.
    pub report_cap_bytes: usize,
    /// Allow `exec()` (shell commands) in code mode scripts.
    pub code_exec: bool,
    /// Byte cap on code mode output and on its JSON result (each).
    pub code_output_cap_bytes: usize,
    /// Store finished top-level agent reports and workflow outputs in local memory.
    pub memory_auto_index: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            rex_panes: true,
            rex_linger_secs: 20,
            env_allow: Vec::new(),
            subagent_extensions: Vec::new(),
            max_concurrent: 6,
            report_cap_bytes: 50 * 1024,
            code_exec: false,
            code_output_cap_bytes: 20 * 1024,
            memory_auto_index: true,
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// pi's agent dir: `$PI_CODING_AGENT_DIR` or `~/.pi/agent`.
pub fn agent_dir() -> PathBuf {
    match std::env::var_os("PI_CODING_AGENT_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => home().join(".pi").join("agent"),
    }
}

/// Root of everything pi-agents writes: state, logs, subagent sessions, worktrees.
pub fn state_root() -> PathBuf {
    match std::env::var_os("PI_AGENTS_STATE_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => agent_dir().join("pi-agents"),
    }
}

pub fn expand_tilde(entry: &str) -> PathBuf {
    if entry == "~" {
        home()
    } else if let Some(rest) = entry.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(entry)
    }
}

pub fn load() -> Config {
    load_from(&agent_dir().join("pi-agents.json"))
}

pub fn load_from(path: &Path) -> Config {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
            eprintln!("pi-agents: ignoring invalid {}: {err}", path.display());
            Config::default()
        }),
        Err(_) => Config::default(),
    }
}

/// Create a directory readable only by the user (transcripts can hold secrets).
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_keeps_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(
            &path,
            r#"{"rexPanes": false, "envAllow": ["AWS_SESSION_TOKEN"]}"#,
        )
        .unwrap();
        let cfg = load_from(&path);
        assert!(!cfg.rex_panes);
        assert_eq!(cfg.env_allow, vec!["AWS_SESSION_TOKEN"]);
        assert_eq!(cfg.max_concurrent, 6);
    }

    #[test]
    fn invalid_config_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "{nope").unwrap();
        assert!(load_from(&path).rex_panes);
    }
}

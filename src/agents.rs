//! Agent definitions: markdown files with a flat frontmatter block.
//!
//! ```text
//! ---
//! name: explore
//! description: Read-only fast search ...
//! provider: openrouter
//! model: nvidia/nemotron-3.5-lightning
//! thinking: off
//! tools: read,grep,find,ls
//! ---
//! System prompt body...
//! ```
//!
//! The frontmatter is parsed as `key: value` lines on purpose: only flat scalars are
//! used, and quoted values such as `enabled: "false"` must not trip a YAML parser.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const GENERAL_PURPOSE: &str = "general-purpose";

#[derive(Debug, Clone, Serialize)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    pub source: String,
    #[serde(skip)]
    pub system_prompt: String,
}

impl AgentDef {
    /// The default agent: inherits the main agent's model and tools.
    pub fn general_purpose() -> Self {
        Self {
            name: GENERAL_PURPOSE.into(),
            description: "General-purpose agent with the main agent's model and default tools. Use for multi-step tasks that do not fit a specialised agent.".into(),
            provider: None,
            model: None,
            thinking: None,
            tools: None,
            isolation: None,
            source: "builtin".into(),
            system_prompt: String::new(),
        }
    }

    pub fn model_label(&self) -> Option<String> {
        match (&self.provider, &self.model) {
            (Some(p), Some(m)) => Some(format!("{p}/{m}")),
            (None, Some(m)) => Some(m.clone()),
            _ => None,
        }
    }
}

fn unquote(value: &str) -> &str {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

/// Split `text` into (frontmatter map, body). Files without frontmatter have an empty map.
pub fn split_frontmatter(text: &str) -> (BTreeMap<String, String>, String) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut map = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return (map, text.to_string());
    }
    let mut body_start = None;
    let mut consumed = text.find('\n').map(|i| i + 1).unwrap_or(text.len());
    for line in lines {
        let line_len = line.len() + 1;
        if line.trim_end() == "---" {
            body_start = Some(consumed + line_len);
            break;
        }
        consumed += line_len;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            map.insert(key.trim().to_ascii_lowercase(), unquote(value).to_string());
        }
    }
    match body_start {
        Some(start) => (
            map,
            text.get(start.min(text.len())..)
                .unwrap_or("")
                .trim()
                .to_string(),
        ),
        // Unterminated frontmatter: treat the whole file as body.
        None => (BTreeMap::new(), text.to_string()),
    }
}

fn non_empty(map: &BTreeMap<String, String>, key: &str) -> Option<String> {
    map.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn parse(text: &str, fallback_name: &str, source: &str) -> AgentDef {
    let (fm, body) = split_frontmatter(text);
    let tools = non_empty(&fm, "tools").map(|t| {
        t.trim_matches(|c| c == '[' || c == ']')
            .split(',')
            .map(|s| unquote(s).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    });
    AgentDef {
        name: non_empty(&fm, "name").unwrap_or_else(|| fallback_name.to_string()),
        description: non_empty(&fm, "description").unwrap_or_default(),
        provider: non_empty(&fm, "provider"),
        model: non_empty(&fm, "model"),
        thinking: non_empty(&fm, "thinking"),
        tools: tools.filter(|t| !t.is_empty()),
        isolation: non_empty(&fm, "isolation").filter(|v| v == "worktree"),
        source: source.to_string(),
        system_prompt: body,
    }
}

/// Load `*.md` agents from each dir; later dirs override earlier ones by name.
/// Files with any other extension (e.g. `design.md.disabled`) are ignored.
pub fn discover(dirs: &[(PathBuf, &str)]) -> Vec<AgentDef> {
    let mut by_name: BTreeMap<String, AgentDef> = BTreeMap::new();
    for (dir, source) in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md") && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("agent");
            let def = parse(&text, stem, source);
            if def.name == GENERAL_PURPOSE || !valid_name(&def.name) {
                continue;
            }
            by_name.insert(def.name.clone(), def);
        }
    }
    let mut out = vec![AgentDef::general_purpose()];
    out.extend(by_name.into_values());
    out
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && name.len() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Search order: bundled defaults, then `~/.pi/agent/agents`, then `<project>/.pi/agents`
/// (only when the project is trusted).
pub fn search_dirs(
    bundled: Option<&Path>,
    user: &Path,
    project: Option<&Path>,
) -> Vec<(PathBuf, &'static str)> {
    let mut dirs = Vec::new();
    if let Some(b) = bundled {
        dirs.push((b.to_path_buf(), "bundled"));
    }
    dirs.push((user.to_path_buf(), "user"));
    if let Some(p) = project {
        dirs.push((p.join(".pi").join("agents"), "project"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_body() {
        let def = parse(
            "---\nname: explore\ndescription: \"Fast: read-only\"\nprovider: openrouter\nmodel: nvidia/x\nthinking: 'off'\ntools: read, grep,find\nexecution: parallel\n---\n\n# Body\nhello\n",
            "file",
            "user",
        );
        assert_eq!(def.name, "explore");
        assert_eq!(def.description, "Fast: read-only");
        assert_eq!(def.model_label().unwrap(), "openrouter/nvidia/x");
        assert_eq!(def.thinking.as_deref(), Some("off"));
        assert_eq!(def.tools.unwrap(), vec!["read", "grep", "find"]);
        assert_eq!(def.system_prompt, "# Body\nhello");
    }

    #[test]
    fn tolerates_missing_or_broken_frontmatter() {
        let def = parse("just a prompt", "fallback", "user");
        assert_eq!(def.name, "fallback");
        assert_eq!(def.system_prompt, "just a prompt");

        let def = parse("---\nname: x\nno closing", "fb", "user");
        assert_eq!(def.name, "fb");

        let def = parse("---\ntools: []\nisolation: sometimes\n---\n", "a", "user");
        assert!(def.tools.is_none());
        assert!(def.isolation.is_none());
    }

    #[test]
    fn discover_overrides_and_skips_disabled() {
        let bundled = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::write(
            bundled.path().join("explore.md"),
            "---\nname: explore\ndescription: bundled\n---\n",
        )
        .unwrap();
        std::fs::write(
            user.path().join("explore.md"),
            "---\nname: explore\ndescription: mine\n---\n",
        )
        .unwrap();
        std::fs::write(
            user.path().join("design.md.disabled"),
            "---\nname: design\n---\n",
        )
        .unwrap();
        std::fs::write(
            user.path().join("Bad Name.md"),
            "---\nname: Bad Name\n---\n",
        )
        .unwrap();
        let dirs = search_dirs(Some(bundled.path()), user.path(), None);
        let agents = discover(&dirs);
        let names: Vec<_> = agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec![GENERAL_PURPOSE, "explore"]);
        assert_eq!(agents[1].description, "mine");
        assert_eq!(agents[1].source, "user");
    }
}

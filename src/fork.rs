//! Fork: copy the active branch of the main agent's pi session into a new session file,
//! so a subagent started with `pi --session <file>` inherits the whole conversation.
//!
//! pi sessions are JSONL: a `session` header line, then entries linked by `id`/`parentId`.
//! The caller passes the entry to stop at (normally the parent of the assistant message
//! that is calling the `agent` tool, so the copy has no dangling tool call).

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

pub struct Snapshot {
    pub entries: usize,
    /// `leaf_id` was not found in the file and the last entry was used instead.
    pub leaf_missing: bool,
}

pub fn write_snapshot(
    src: &Path,
    leaf_id: Option<&str>,
    dest: &Path,
    new_id: &str,
    cwd: &Path,
) -> Result<Snapshot> {
    let text = std::fs::read_to_string(src)
        .with_context(|| format!("cannot read session {}", src.display()))?;
    let mut header: Option<Value> = None;
    let mut entries: Vec<Value> = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        // A torn last line (pi still writing) is skipped, not fatal.
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session") && header.is_none() {
            header = Some(value);
        } else if value.get("id").and_then(Value::as_str).is_some() {
            entries.push(value);
        }
    }
    let Some(mut header) = header else {
        bail!("{} has no session header", src.display())
    };

    let index: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.get("id").and_then(Value::as_str).map(|id| (id, i)))
        .collect();

    let mut leaf_missing = false;
    let start = match leaf_id {
        Some(id) => match index.get(id) {
            Some(&i) => Some(i),
            None => {
                leaf_missing = true;
                entries.len().checked_sub(1)
            }
        },
        None => entries.len().checked_sub(1),
    };

    let mut chain = Vec::new();
    let mut cursor = start;
    while let Some(i) = cursor {
        if chain.len() > entries.len() {
            bail!("cycle in session entries");
        }
        chain.push(i);
        cursor = entries[i]
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|p| index.get(p).copied());
    }
    chain.reverse();

    if let Some(obj) = header.as_object_mut() {
        obj.insert("id".into(), Value::String(new_id.to_string()));
        obj.insert(
            "cwd".into(),
            Value::String(cwd.to_string_lossy().into_owned()),
        );
        obj.insert(
            "parentSession".into(),
            Value::String(src.to_string_lossy().into_owned()),
        );
    }

    if let Some(dir) = dest.parent() {
        crate::config::private_dir(dir)?;
    }
    let mut out =
        std::fs::File::create(dest).with_context(|| format!("cannot write {}", dest.display()))?;
    writeln!(out, "{}", serde_json::to_string(&header)?)?;
    for &i in &chain {
        writeln!(out, "{}", serde_json::to_string(&entries[i])?)?;
    }
    Ok(Snapshot {
        entries: chain.len(),
        leaf_missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(lines: &[Value]) -> String {
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    #[test]
    fn copies_only_the_active_branch_up_to_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        std::fs::write(
            &src,
            session(&[
                json!({"type":"session","version":3,"id":"old","cwd":"/x"}),
                json!({"type":"message","id":"a","parentId":null}),
                json!({"type":"message","id":"b","parentId":"a"}),
                json!({"type":"message","id":"side","parentId":"a"}),
                json!({"type":"message","id":"c","parentId":"b"}),
                json!({"type":"message","id":"call","parentId":"c"}),
            ]) + "{torn",
        )
        .unwrap();
        let dest = dir.path().join("out/new.jsonl");
        let snap = write_snapshot(&src, Some("c"), &dest, "new", Path::new("/work")).unwrap();
        assert_eq!(snap.entries, 3);
        assert!(!snap.leaf_missing);

        let lines: Vec<Value> = std::fs::read_to_string(&dest)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["id"], "new");
        assert_eq!(lines[0]["cwd"], "/work");
        assert_eq!(lines[0]["parentSession"], src.to_string_lossy().as_ref());
        let ids: Vec<_> = lines[1..]
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn missing_leaf_falls_back_to_last_entry() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        std::fs::write(
            &src,
            session(&[
                json!({"type":"session","id":"old"}),
                json!({"type":"message","id":"a","parentId":null}),
                json!({"type":"message","id":"b","parentId":"a"}),
            ]),
        )
        .unwrap();
        let dest = dir.path().join("new.jsonl");
        let snap = write_snapshot(&src, Some("zzz"), &dest, "n", Path::new("/w")).unwrap();
        assert!(snap.leaf_missing);
        assert_eq!(snap.entries, 2);
    }

    #[test]
    fn rejects_file_without_header() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        std::fs::write(&src, "{\"type\":\"message\",\"id\":\"a\"}\n").unwrap();
        assert!(write_snapshot(&src, None, &dir.path().join("o"), "n", Path::new("/w")).is_err());
    }
}

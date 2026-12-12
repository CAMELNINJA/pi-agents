//! Local memory: notes, decisions, agent reports and workflow outputs in one SQLite
//! file with an FTS5 index, so later runs can search what earlier ones found.
//!
//! The database lives at `<state root>/memory.db` (mode 0600 inside the 0700 state
//! dir). Every entry belongs to a project (the git root of the project dir), and
//! searches stay inside the current project unless asked otherwise.
//!
//! A connection is opened per operation: they are short, the server and the CLI can
//! both use the file at once (WAL), and nothing has to hold a lock across `await`s.

use crate::config;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const KINDS: [&str; 4] = ["note", "decision", "agent", "workflow"];
/// Bytes of body kept per entry.
pub const BODY_CAP: usize = 32 * 1024;
pub const DEFAULT_LIMIT: usize = 10;
pub const MAX_LIMIT: usize = 50;
/// Words of a query that are used; the rest are ignored.
const MAX_QUERY_TERMS: usize = 32;
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entries (
    id INTEGER PRIMARY KEY,
    project TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS entries_project ON entries(project, created_at);
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
    title, body,
    content='entries', content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
    INSERT INTO entries_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
END;
CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
    INSERT INTO entries_fts(entries_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
END;
";

#[derive(Debug, Clone)]
pub struct NewEntry {
    pub project: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    /// Agent id, workflow run id, or empty for notes.
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub id: i64,
    pub project: String,
    pub kind: String,
    pub title: String,
    pub source: String,
    pub created_at: u64,
    /// Matching excerpt (search) or the start of the body (list).
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    pub project: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub source: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub text: String,
    /// `None` searches every project.
    pub project: Option<String>,
    /// Empty means every kind.
    pub kinds: Vec<String>,
    pub limit: usize,
}

pub fn default_path() -> PathBuf {
    config::state_root().join("memory.db")
}

/// The key a directory is stored under: its git root if it has one, else itself,
/// with symlinks resolved, so subdirectories and worktree paths of the same checkout
/// share one memory.
pub fn project_key(dir: &Path) -> String {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let root = dir
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(&dir);
    root.to_string_lossy().into_owned()
}

pub fn check_kind(kind: &str) -> Result<()> {
    if !KINDS.contains(&kind) {
        bail!(
            "unknown memory kind \"{kind}\"; use one of: {}",
            KINDS.join(", ")
        );
    }
    Ok(())
}

pub struct Memory {
    conn: Connection,
}

impl Memory {
    pub fn open_default() -> Result<Self> {
        Self::open(&default_path())
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            config::private_dir(dir)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open memory database {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(5))?;
        // WAL lets the CLI read while the server writes; a read-only fs keeps the old mode.
        let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "memory database {} was written by a newer pi-agents (schema {version})",
                path.display()
            );
        }
        if version < SCHEMA_VERSION {
            conn.execute_batch(SCHEMA)
                .context("cannot create memory schema (is FTS5 available?)")?;
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
        }
        Ok(Self { conn })
    }

    pub fn add(&self, e: &NewEntry) -> Result<i64> {
        check_kind(&e.kind)?;
        let title = one_line(&e.title, 200);
        if title.is_empty() {
            bail!("title must not be empty");
        }
        let body = cap(e.body.trim(), BODY_CAP);
        if body.is_empty() {
            bail!("body must not be empty");
        }
        self.conn.execute(
            "INSERT INTO entries (project, kind, title, body, source, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![e.project, e.kind, title, body, e.source, config::now_ms() as i64],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn search(&self, q: &Query) -> Result<Vec<Hit>> {
        let Some(expr) = fts_query(&q.text) else {
            bail!("search query has no words");
        };
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.project, e.kind, e.title, e.source, e.created_at,
                    snippet(entries_fts, 1, '', '', '…', 24)
             FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid
             WHERE entries_fts MATCH ?1
               AND (?2 IS NULL OR e.project = ?2)
               AND (?3 = '' OR instr(?3, ',' || e.kind || ',') > 0)
             ORDER BY bm25(entries_fts, 5.0, 1.0)
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                expr,
                q.project,
                kinds_filter(&q.kinds),
                clamp_limit(q.limit)
            ],
            hit_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Newest entries first.
    pub fn list(&self, project: Option<&str>, kinds: &[String], limit: usize) -> Result<Vec<Hit>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, project, kind, title, source, created_at, substr(body, 1, 160)
             FROM entries
             WHERE (?1 IS NULL OR project = ?1)
               AND (?2 = '' OR instr(?2, ',' || kind || ',') > 0)
             ORDER BY created_at DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![project, kinds_filter(kinds), clamp_limit(limit)],
            hit_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, project, kind, title, body, source, created_at FROM entries WHERE id = ?1",
                [id],
                |r| {
                    Ok(Entry {
                        id: r.get(0)?,
                        project: r.get(1)?,
                        kind: r.get(2)?,
                        title: r.get(3)?,
                        body: r.get(4)?,
                        source: r.get(5)?,
                        created_at: r.get::<_, i64>(6)? as u64,
                    })
                },
            )
            .optional()?)
    }

    /// Delete an entry; false when there was none with that id.
    pub fn forget(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM entries WHERE id = ?1", [id])?
            > 0)
    }
}

fn hit_row(r: &rusqlite::Row) -> rusqlite::Result<Hit> {
    Ok(Hit {
        id: r.get(0)?,
        project: r.get(1)?,
        kind: r.get(2)?,
        title: r.get(3)?,
        source: r.get(4)?,
        created_at: r.get::<_, i64>(5)? as u64,
        snippet: one_line(&r.get::<_, String>(6)?, 400),
    })
}

fn clamp_limit(limit: usize) -> i64 {
    match limit {
        0 => DEFAULT_LIMIT as i64,
        n => n.min(MAX_LIMIT) as i64,
    }
}

fn kinds_filter(kinds: &[String]) -> String {
    if kinds.is_empty() {
        String::new()
    } else {
        format!(",{},", kinds.join(","))
    }
}

/// Free text → an FTS5 expression that cannot be a syntax error: every word is quoted
/// and the words are OR-ed (bm25 ranks entries matching more of them first). Long
/// words lose their last letters and become prefix queries, a crude stemmer that lets
/// "памяти" find "память" and "integrations" find "integration".
pub fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(MAX_QUERY_TERMS)
        .map(|w| {
            let w = w.to_lowercase();
            let n = w.chars().count();
            let keep = match n {
                0..=4 => n,
                5 => 4,
                _ => n - 2,
            };
            let stem: String = w.chars().take(keep).collect();
            format!("\"{stem}\"*")
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [truncated]", &text[..end])
}

fn one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut s: String = flat.chars().take(max_chars).collect();
    s.push('…');
    s
}

/// `YYYY-MM-DD` (UTC) for a unix time in milliseconds.
pub fn date(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Hits as a markdown list for prompts and the terminal.
pub fn format_hits(hits: &[Hit]) -> String {
    hits.iter()
        .map(|h| {
            format!(
                "- [#{}] {} · {} · {}\n  {}",
                h.id,
                h.kind,
                date(h.created_at),
                h.title,
                h.snippet
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(project: &str, kind: &str, title: &str, body: &str) -> NewEntry {
        NewEntry {
            project: project.into(),
            kind: kind.into(),
            title: title.into(),
            body: body.into(),
            source: String::new(),
        }
    }

    fn q(text: &str, project: Option<&str>) -> Query {
        Query {
            text: text.into(),
            project: project.map(Into::into),
            kinds: vec![],
            limit: 0,
        }
    }

    #[test]
    fn add_search_get_forget() {
        let t = tempfile::tempdir().unwrap();
        let m = Memory::open(&t.path().join("m.db")).unwrap();
        let id = m
            .add(&entry(
                "/p",
                "decision",
                "Use SQLite for memory",
                "FTS5 index, one file per user",
            ))
            .unwrap();
        m.add(&entry("/p", "note", "Unrelated", "nothing to see"))
            .unwrap();
        let hits = m.search(&q("sqlite memory", Some("/p"))).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id);
        assert_eq!(hits[0].kind, "decision");
        assert_eq!(
            m.get(id).unwrap().unwrap().body,
            "FTS5 index, one file per user"
        );
        assert!(m.forget(id).unwrap());
        assert!(!m.forget(id).unwrap());
        assert!(m.search(&q("sqlite", Some("/p"))).unwrap().is_empty());
    }

    #[test]
    fn russian_text_and_word_forms() {
        let t = tempfile::tempdir().unwrap();
        let m = Memory::open(&t.path().join("m.db")).unwrap();
        m.add(&entry(
            "/p",
            "decision",
            "Хранение памяти",
            "Решили хранить память локально в SQLite",
        ))
        .unwrap();
        assert_eq!(m.search(&q("память", Some("/p"))).unwrap().len(), 1);
        assert_eq!(m.search(&q("ХРАНИТЬ", Some("/p"))).unwrap().len(), 1);
    }

    #[test]
    fn hostile_queries_are_not_syntax_errors() {
        let t = tempfile::tempdir().unwrap();
        let m = Memory::open(&t.path().join("m.db")).unwrap();
        m.add(&entry("/p", "note", "foo-bar", "x AND y")).unwrap();
        for text in ["foo-bar \"x", "NEAR(", "a:b OR", "x*", "title:x"] {
            m.search(&q(text, None)).unwrap();
        }
        assert!(m.search(&q("--- \"\" ", None)).is_err());
        assert_eq!(
            fts_query("foo-bar \"x"),
            Some("\"foo\"* OR \"bar\"* OR \"x\"*".into())
        );
    }

    #[test]
    fn filters_by_project_and_kind() {
        let t = tempfile::tempdir().unwrap();
        let m = Memory::open(&t.path().join("m.db")).unwrap();
        m.add(&entry("/a", "note", "cache design", "redis"))
            .unwrap();
        m.add(&entry("/b", "decision", "cache design", "memcached"))
            .unwrap();
        assert_eq!(m.search(&q("cache", Some("/a"))).unwrap().len(), 1);
        assert_eq!(m.search(&q("cache", None)).unwrap().len(), 2);
        let mut only = q("cache", None);
        only.kinds = vec!["decision".into()];
        let hits = m.search(&only).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].project, "/b");
        let listed = m.list(None, &[], 0).unwrap();
        assert_eq!(listed[0].project, "/b", "newest first");
        assert_eq!(m.list(Some("/a"), &[], 0).unwrap().len(), 1);
    }

    #[test]
    fn rejects_bad_entries_and_caps_body() {
        let t = tempfile::tempdir().unwrap();
        let m = Memory::open(&t.path().join("m.db")).unwrap();
        assert!(m.add(&entry("/p", "secret", "t", "b")).is_err());
        assert!(m.add(&entry("/p", "note", " ", "b")).is_err());
        assert!(m.add(&entry("/p", "note", "t", "  ")).is_err());
        let id = m
            .add(&entry("/p", "note", "big", &"я".repeat(BODY_CAP)))
            .unwrap();
        let body = m.get(id).unwrap().unwrap().body;
        assert!(body.len() < BODY_CAP + 20 && body.ends_with("[truncated]"));
    }

    #[test]
    fn reopen_keeps_data_and_file_is_private() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("state/m.db");
        Memory::open(&path)
            .unwrap()
            .add(&entry("/p", "note", "kept", "body"))
            .unwrap();
        let m = Memory::open(&path).unwrap();
        assert_eq!(m.list(None, &[], 0).unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn project_key_uses_git_root() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/a")).unwrap();
        assert_eq!(project_key(&root.join("src/a")), root.to_string_lossy());
    }

    #[test]
    fn formats_dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_765_497_600_000), "2025-12-12");
    }
}

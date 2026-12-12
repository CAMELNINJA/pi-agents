//! Run one subagent turn: `pi --mode json -p ...` as a child process, parse its event
//! stream, write a readable log, and report progress.
//!
//! stdin is always closed: `pi -p` with an open stdin can wait forever.

use crate::registry::{append_log, Usage};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

pub enum SessionArg {
    /// New session `id` stored in `dir`.
    New { dir: PathBuf, id: String },
    /// Continue an existing session file (also used for forks).
    Resume { dir: PathBuf, file: PathBuf },
}

pub struct RunSpec {
    pub pi_command: Vec<String>,
    pub cwd: PathBuf,
    pub session: SessionArg,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub tools: Option<Vec<String>>,
    pub system_prompt_file: Option<PathBuf>,
    pub extensions: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    pub prompt: String,
    pub log: PathBuf,
}

impl RunSpec {
    pub fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = self.pi_command[1..].to_vec();
        args.extend(["--mode", "json", "-p", "--no-extensions", "-na"].map(String::from));
        match &self.session {
            SessionArg::New { dir, id } => {
                args.extend([
                    "--session-dir".into(),
                    dir.to_string_lossy().into(),
                    "--session-id".into(),
                    id.clone(),
                ]);
            }
            SessionArg::Resume { dir, file } => {
                args.extend([
                    "--session-dir".into(),
                    dir.to_string_lossy().into(),
                    "--session".into(),
                    file.to_string_lossy().into(),
                ]);
            }
        }
        if let Some(p) = &self.provider {
            args.extend(["--provider".into(), p.clone()]);
        }
        if let Some(m) = &self.model {
            args.extend(["--model".into(), m.clone()]);
        }
        if let Some(t) = &self.thinking {
            args.extend(["--thinking".into(), t.clone()]);
        }
        if let Some(tools) = &self.tools {
            args.extend(["--tools".into(), tools.join(",")]);
        }
        if let Some(f) = &self.system_prompt_file {
            args.extend(["--append-system-prompt".into(), f.to_string_lossy().into()]);
        }
        for e in &self.extensions {
            args.extend(["-e".into(), e.to_string_lossy().into()]);
        }
        args.push(self.prompt.clone());
        args
    }
}

#[derive(Debug, Clone)]
pub enum Progress {
    Tool { name: String, summary: String },
    Usage(Usage),
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub exit_code: Option<i32>,
    pub final_text: String,
    pub stop_reason: Option<String>,
    pub error: Option<String>,
    pub usage: Usage,
    pub model: Option<String>,
    pub stopped: bool,
    pub stderr_tail: String,
}

impl Outcome {
    pub fn succeeded(&self) -> bool {
        !self.stopped
            && self.error.is_none()
            && self.exit_code == Some(0)
            && self.stop_reason.as_deref() != Some("error")
            && self.stop_reason.as_deref() != Some("aborted")
    }
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

pub fn summarize_tool(name: &str, args: &Value) -> String {
    let get = |k: &str| args.get(k).and_then(Value::as_str);
    let detail = match name {
        "read" | "edit" | "write" | "ls" => get("path").or(get("file_path")).map(str::to_string),
        "bash" => get("command").map(|c| one_line(c, 100)),
        "grep" | "find" => get("pattern").map(|p| match get("path") {
            Some(path) => format!("{p}  in {path}"),
            None => p.to_string(),
        }),
        _ => None,
    };
    detail.unwrap_or_else(|| one_line(&args.to_string(), 100))
}

fn text_of(message: &Value) -> String {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// Fold one JSON event line into `out`; returns progress to report, if any.
pub fn handle_event(line: &str, out: &mut Outcome, log: &std::path::Path) -> Vec<Progress> {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return vec![];
    };
    let mut progress = Vec::new();
    match event.get("type").and_then(Value::as_str) {
        Some("tool_execution_start") => {
            let name = event
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let summary = summarize_tool(&name, event.get("args").unwrap_or(&Value::Null));
            append_log(log, &format!("→ {name} {summary}"));
            progress.push(Progress::Tool { name, summary });
        }
        Some("tool_execution_end")
            if event.get("isError").and_then(Value::as_bool) == Some(true) =>
        {
            let name = event
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            append_log(log, &format!("✗ {name} failed"));
        }
        Some("message_end") => {
            let Some(msg) = event.get("message") else {
                return progress;
            };
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                return progress;
            }
            let u = msg.get("usage").cloned().unwrap_or(Value::Null);
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            out.usage.input += n("input");
            out.usage.output += n("output");
            out.usage.cache_read += n("cacheRead");
            out.usage.cache_write += n("cacheWrite");
            out.usage.cost += u
                .get("cost")
                .and_then(|c| c.get("total"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            out.usage.turns += 1;
            if let Some(m) = msg.get("model").and_then(Value::as_str) {
                out.model.get_or_insert_with(|| m.to_string());
            }
            if let Some(r) = msg.get("stopReason").and_then(Value::as_str) {
                out.stop_reason = Some(r.to_string());
            }
            if let Some(e) = msg.get("errorMessage").and_then(Value::as_str) {
                out.error = Some(e.to_string());
                append_log(log, &format!("✗ {e}"));
            }
            let text = text_of(msg);
            if !text.trim().is_empty() {
                append_log(log, &format!("\n{}\n", text.trim()));
                out.final_text = text;
            }
            progress.push(Progress::Usage(out.usage.clone()));
        }
        _ => {}
    }
    progress
}

#[cfg(unix)]
fn signal_group(pid: u32, sig: i32) {
    // The child leads its own process group, so this also reaches anything it spawned.
    unsafe {
        libc::kill(-(pid as i32), sig);
    }
}

/// Run to completion, or until `stop` flips to true.
pub async fn run(
    spec: RunSpec,
    progress: mpsc::UnboundedSender<Progress>,
    mut stop: watch::Receiver<bool>,
    on_pid: impl FnOnce(u32),
) -> Outcome {
    let mut out = Outcome::default();
    let mut cmd = Command::new(&spec.pi_command[0]);
    cmd.args(spec.args())
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(format!("failed to start pi ({}): {e}", spec.pi_command[0]));
            append_log(
                &spec.log,
                &format!("✗ {}", out.error.as_deref().unwrap_or("")),
            );
            return out;
        }
    };
    let pid = child.id().unwrap_or(0);
    on_pid(pid);

    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        let s = String::from_utf8_lossy(&buf).into_owned();
        let start = s.len().saturating_sub(4000);
        s.get(start..).unwrap_or("").to_string()
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut stopping = false;
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    for p in handle_event(&line, &mut out, &spec.log) {
                        let _ = progress.send(p);
                    }
                }
                _ => break,
            },
            changed = stop.changed(), if !stopping => {
                if changed.is_err() || *stop.borrow() {
                    stopping = true;
                    out.stopped = true;
                    #[cfg(unix)]
                    signal_group(pid, libc::SIGTERM);
                    let pid_copy = pid;
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        #[cfg(unix)]
                        signal_group(pid_copy, libc::SIGKILL);
                    });
                }
            }
        }
    }
    out.exit_code = child.wait().await.ok().and_then(|s| s.code());
    out.stderr_tail = stderr_task.await.unwrap_or_default();
    if !out.succeeded() && out.error.is_none() && !out.stopped {
        let tail = out.stderr_tail.trim();
        out.error = Some(if tail.is_empty() {
            format!("pi exited with code {:?}", out.exit_code)
        } else {
            format!(
                "pi exited with code {:?}: {}",
                out.exit_code,
                one_line(tail, 600)
            )
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events_into_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.log");
        let mut out = Outcome::default();
        let p = handle_event(
            r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo   test\n --all"}}"#,
            &mut out,
            &log,
        );
        assert!(matches!(&p[0], Progress::Tool { summary, .. } if summary == "cargo test --all"));
        handle_event(
            r#"{"type":"message_end","message":{"role":"assistant","model":"m1","stopReason":"toolUse","usage":{"input":10,"output":5,"cacheRead":2,"cost":{"total":0.5}},"content":[{"type":"toolCall"}]}}"#,
            &mut out,
            &log,
        );
        handle_event(
            r#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop","usage":{"input":1,"output":1},"content":[{"type":"text","text":"Final "},{"type":"text","text":"report"}]}}"#,
            &mut out,
            &log,
        );
        handle_event("not json", &mut out, &log);
        assert_eq!(out.final_text, "Final report");
        assert_eq!(out.usage.input, 11);
        assert_eq!(out.usage.turns, 2);
        assert!((out.usage.cost - 0.5).abs() < 1e-9);
        assert_eq!(out.model.as_deref(), Some("m1"));
        out.exit_code = Some(0);
        assert!(out.succeeded());
        let log_text = std::fs::read_to_string(&log).unwrap();
        assert!(log_text.contains("→ bash cargo test --all"));
        assert!(log_text.contains("Final report"));
    }

    #[test]
    fn args_include_session_and_prompt_last() {
        let spec = RunSpec {
            pi_command: vec!["node".into(), "/pi.js".into()],
            cwd: "/w".into(),
            session: SessionArg::New {
                dir: "/s".into(),
                id: "abc".into(),
            },
            provider: Some("openrouter".into()),
            model: Some("m".into()),
            thinking: None,
            tools: Some(vec!["read".into(), "grep".into()]),
            system_prompt_file: None,
            extensions: vec!["/ext".into()],
            env: vec![],
            prompt: "do it".into(),
            log: "/l".into(),
        };
        let a = spec.args();
        assert_eq!(a[0], "/pi.js");
        assert!(a.windows(2).any(|w| w == ["--session-id", "abc"]));
        assert!(a.windows(2).any(|w| w == ["--tools", "read,grep"]));
        assert!(a.windows(2).any(|w| w == ["-e", "/ext"]));
        assert_eq!(a.last().unwrap(), "do it");
    }
}

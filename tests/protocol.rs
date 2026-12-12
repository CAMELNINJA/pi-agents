//! End-to-end test of `pi-agents serve --stdio` with a fake `pi` that replays a
//! recorded-style JSON event stream.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const FAKE_PI: &str = r#"#!/bin/sh
# Records its args, creates a session file like pi does, streams events.
printf '%s\n' "$@" >> "$FAKE_ARGS_LOG"
dir=""; sid=""; last=""; prev=""
for a in "$@"; do
  [ "$prev" = "--session-dir" ] && dir="$a"
  [ "$prev" = "--session-id" ] && sid="$a"
  prev="$a"; last="$a"
done
if [ -n "$sid" ] && [ -n "$dir" ]; then echo '{"type":"session","id":"'"$sid"'"}' > "$dir/2026-01-01T00-00-00_$sid.jsonl"; fi
echo '{"type":"tool_execution_start","toolName":"read","args":{"path":"src/lib.rs"}}'
case "$last" in *SLEEP*) sleep 30 ;; esac
case "$last" in *FAIL*) echo "boom" >&2; exit 3 ;; esac
safe=$(printf '%s' "$last" | tr -d '"\\' | tr '\n' ' ' | cut -c1-60)
echo '{"type":"message_end","message":{"role":"assistant","model":"fake-model","stopReason":"stop","usage":{"input":3,"output":2,"cost":{"total":0.001}},"content":[{"type":"text","text":"report for: '"$safe"'"}]}}'
"#;

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next: u64,
    stash: Vec<Value>,
}

impl Server {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pi-agents"))
            .args(["serve", "--stdio"])
            .env("PI_AGENTS_STATE_DIR", root.join("state"))
            .env("PI_CODING_AGENT_DIR", root.join("agent"))
            .env("FAKE_ARGS_LOG", root.join("args.log"))
            .env("GITHUB_TOKEN", "must-not-leak")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        let stdin = child.stdin.take();
        Server {
            child,
            stdin,
            rx,
            next: 1,
            stash: Vec::new(),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        let line = json!({"id": id, "method": method, "params": params}).to_string() + "\n";
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
        let msg = self.wait_for(|v| v.get("id") == Some(&json!(id)));
        match msg.get("error") {
            Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
            None => Ok(msg["result"].clone()),
        }
    }

    fn wait_for(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.stash.iter().position(&pred) {
            return self.stash.remove(i);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = self
                .rx
                .recv_timeout(left)
                .expect("timed out waiting for message");
            if pred(&v) {
                return v;
            }
            self.stash.push(v);
        }
    }

    fn done(&mut self, agent: &str) -> Value {
        let agent = agent.to_string();
        self.wait_for(move |v| v["event"] == "done" && v["agent"] == agent.as_str())
    }
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let agents = root.path().join("agent/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("explore.md"),
        "---\nname: explore\ndescription: read-only search\nprovider: openrouter\nmodel: fast/one\ntools: read,grep\n---\nBe brief.\n",
    )
    .unwrap();
    std::fs::write(root.path().join("fake-pi.sh"), FAKE_PI).unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    (root, project)
}

fn init(s: &mut Server, root: &Path, project: &Path) -> Value {
    s.call(
        "init",
        json!({
            "piCommand": ["/bin/sh", root.join("fake-pi.sh")],
            "parentSessionId": "parent-1",
            "projectCwd": project,
            "parentProvider": "openrouter",
            "parentModel": "nvidia/main",
            "parentThinking": "medium",
        }),
    )
    .unwrap()
}

#[test]
fn spawn_progress_done_send_and_status() {
    let (root, project) = setup();
    let mut s = Server::start(root.path());
    let info = init(&mut s, root.path(), &project);
    let names: Vec<_> = info["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["general-purpose", "explore"]);

    let r = s
        .call(
            "spawn",
            json!({"description": "find it", "prompt": "hello world", "subagent_type": "explore"}),
        )
        .unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    assert_eq!(r["model"], "openrouter/fast/one");

    let progress = s.wait_for(|v| v["event"] == "progress" && v.get("tool").is_some());
    assert_eq!(progress["summary"], "src/lib.rs");
    let done = s.done(&id);
    assert_eq!(done["status"], "done");
    assert_eq!(done["report"], "report for: hello world");
    assert!(done["footer"].as_str().unwrap().contains("explore"));

    let args = std::fs::read_to_string(root.path().join("args.log")).unwrap();
    for expected in [
        "--mode",
        "json",
        "--no-extensions",
        "--tools",
        "read,grep",
        "--model",
        "fast/one",
        "--append-system-prompt",
    ] {
        assert!(
            args.lines().any(|l| l == expected),
            "missing arg {expected} in\n{args}"
        );
    }

    // Follow-up continues the same session file.
    s.call("send", json!({"id": id, "message": "and again"}))
        .unwrap();
    let done2 = s.done(&id);
    assert_eq!(done2["report"], "report for: and again");
    let args = std::fs::read_to_string(root.path().join("args.log")).unwrap();
    assert!(
        args.lines().any(|l| l == "--session"),
        "follow-up must resume with --session"
    );

    // general-purpose inherits the parent model.
    let r = s.call("spawn", json!({"prompt": "x"})).unwrap();
    assert_eq!(r["model"], "openrouter/nvidia/main");
    s.done(r["id"].as_str().unwrap());

    let status = s.call("status", json!({})).unwrap();
    assert_eq!(status.as_array().unwrap().len(), 2);
    let one = s.call("status", json!({"id": &id[..6]})).unwrap();
    assert_eq!(one["agent"]["runs"], 2);
    assert_eq!(one["agent"]["usage"]["turns"], 2);
}

#[test]
fn errors_stop_and_failure() {
    let (root, project) = setup();
    let mut s = Server::start(root.path());
    assert!(s
        .call("spawn", json!({"prompt": "x"}))
        .unwrap_err()
        .contains("not initialized"));
    init(&mut s, root.path(), &project);

    let err = s
        .call("spawn", json!({"prompt": "x", "subagent_type": "nope"}))
        .unwrap_err();
    assert!(err.contains("available: general-purpose, explore"), "{err}");
    let err = s
        .call("spawn", json!({"prompt": "x", "cwd": "../.."}))
        .unwrap_err();
    assert!(err.contains("inside the project"), "{err}");
    assert!(s
        .call("bogus", json!({}))
        .unwrap_err()
        .contains("unknown method"));

    let r = s.call("spawn", json!({"prompt": "please SLEEP"})).unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    s.wait_for(|v| v["event"] == "progress");
    s.call("stop", json!({"id": id})).unwrap();
    let done = s.done(&id);
    assert_eq!(done["status"], "stopped");

    let r = s.call("spawn", json!({"prompt": "FAIL now"})).unwrap();
    let done = s.done(r["id"].as_str().unwrap());
    assert_eq!(done["status"], "failed");
    assert!(done["report"].as_str().unwrap().contains("boom"), "{done}");
}

#[test]
fn fork_snapshot_and_env_filter() {
    let (root, project) = setup();
    let parent_session = root.path().join("parent.jsonl");
    std::fs::write(
        &parent_session,
        [
            json!({"type": "session", "version": 3, "id": "parent-1", "cwd": project}),
            json!({"type": "message", "id": "u1", "parentId": null}),
            json!({"type": "message", "id": "a1", "parentId": "u1"}),
            json!({"type": "message", "id": "call", "parentId": "a1"}),
        ]
        .iter()
        .map(|v| v.to_string() + "\n")
        .collect::<String>(),
    )
    .unwrap();
    std::fs::write(
        root.path().join("fake-pi.sh"),
        FAKE_PI.replace(
            "printf '%s\\n' \"$@\" >> \"$FAKE_ARGS_LOG\"",
            "printf '%s\\n' \"$@\" >> \"$FAKE_ARGS_LOG\"; env >> \"$FAKE_ARGS_LOG.env\"",
        ),
    )
    .unwrap();

    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);
    let r = s.call("spawn", json!({"prompt": "do the thing", "fork": {"sessionFile": parent_session, "leafId": "a1"}})).unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    let done = s.done(&id);
    assert_eq!(done["status"], "done");
    assert!(done["report"].as_str().unwrap().contains("Forked subagent"));

    let st = s.call("status", json!({"id": id})).unwrap();
    let file = st["agent"]["sessionFile"].as_str().unwrap().to_string();
    let ids: Vec<String> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(ids, vec!["u1", "a1"]);

    let env = std::fs::read_to_string(root.path().join("args.log.env")).unwrap();
    assert!(
        !env.contains("must-not-leak"),
        "GITHUB_TOKEN leaked into the subagent"
    );
    assert!(env.contains("PI_SUBAGENT_PARENT_SESSION=parent-1"));
}

#[test]
fn closing_stdin_stops_running_agents() {
    let (root, project) = setup();
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);
    s.call("spawn", json!({"prompt": "SLEEP forever"})).unwrap();
    s.wait_for(|v| v["event"] == "progress");
    drop(s.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "server did not exit after stdin closed"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

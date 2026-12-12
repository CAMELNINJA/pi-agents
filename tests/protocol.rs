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
case "$last" in *JSONREPLY*)
  printf '%s\n' '{"type":"message_end","message":{"role":"assistant","model":"fake-model","stopReason":"stop","usage":{"input":3,"output":2,"cost":{"total":0.001}},"content":[{"type":"text","text":"found\n```json\n{\"findings\":[\"a\",\"b\"]}\n```"}]}}'
  exit 0 ;;
esac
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

    /// Send a request without waiting for its response.
    fn send_raw(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        let line = json!({"id": id, "method": method, "params": params}).to_string() + "\n";
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
        id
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

fn write_workflow(root: &Path, file: &str, yaml: &str) {
    let dir = root.join("agent/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), yaml).unwrap();
}

fn wf_done(s: &mut Server, run: &str) -> Value {
    let run = run.to_string();
    s.wait_for(move |v| v["event"] == "workflow_done" && v["run"] == run.as_str())
}

#[test]
fn workflow_parallel_schema_foreach_loop() {
    let (root, project) = setup();
    let flag = project.join("gate-ok");
    write_workflow(
        root.path(),
        "t.yaml",
        &format!(
            r#"
name: t
description: test flow
inputs: {{ topic: {{ default: "the code" }} }}
steps:
  - id: scan
    parallel:
      - id: find
        agent: explore
        prompt: "JSONREPLY about {{{{ inputs.topic }}}}"
        schema: {{ type: object, required: [findings], properties: {{ findings: {{ type: array }} }} }}
      - id: sh
        run: "printf from-shell"
  - id: each
    foreach: "{{{{ steps.scan.find.json.findings }}}}"
    step: {{ id: one, prompt: "item {{{{ item }}}}" }}
  - id: fix
    prompt: "fix things"
    loop:
      max: 3
      until: {{ run: "test -f {flag} || (touch {flag}; echo not-yet; exit 1)" }}
output: "{{{{ steps.scan.sh.output }}}} | {{{{ steps.each.items.1.output }}}} | {{{{ steps.fix.output }}}}"
"#,
            flag = flag.display()
        ),
    );
    write_workflow(root.path(), "broken.yaml", "name: [");
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);

    let list = s.call("list_workflows", json!({})).unwrap();
    assert_eq!(list["workflows"][0]["name"], "t");
    assert_eq!(list["workflows"][0]["inputs"][0]["name"], "topic");
    assert_eq!(list["broken"].as_array().unwrap().len(), 1);

    let err = s.call("run_workflow", json!({"name": "nope"})).unwrap_err();
    assert!(err.contains("no workflow named"), "{err}");
    let err = s
        .call("run_workflow", json!({"name": "t", "inputs": {"bogus": 1}}))
        .unwrap_err();
    assert!(err.contains("unknown input"), "{err}");

    let r = s.call("run_workflow", json!({"name": "t"})).unwrap();
    let run = r["runId"].as_str().unwrap().to_string();
    let done = wf_done(&mut s, &run);
    assert_eq!(done["status"], "done", "{done}");
    let out = done["output"].as_str().unwrap();
    assert!(
        out.starts_with("from-shell | report for: item b | report for: The check is not met yet"),
        "{out}"
    );
    // 1 find + 2 items + fix + 1 loop follow-up, 0.001 each.
    assert!(
        (done["cost"].as_f64().unwrap() - 0.005).abs() < 1e-9,
        "{done}"
    );

    // Internal agents do not emit `done` events for the shim.
    assert!(!s.stash.iter().any(|v| v["event"] == "done"));
    let progress: Vec<String> = s
        .stash
        .iter()
        .filter(|v| v["event"] == "workflow_progress" && v["status"] == "ok")
        .map(|v| v["step"].as_str().unwrap().to_string())
        .collect();
    for step in [
        "scan.find",
        "scan.sh",
        "scan",
        "each[0]",
        "each[1]",
        "each",
        "fix",
    ] {
        assert!(
            progress.iter().any(|p| p == step),
            "no ok progress for {step}: {progress:?}"
        );
    }

    let st = s.call("workflow_status", json!({"runId": run})).unwrap();
    assert_eq!(st["run"]["status"], "done");
    let all = s.call("workflow_status", json!({})).unwrap();
    assert_eq!(all.as_array().unwrap().len(), 1);

    // Every agent the run started is tagged with it, and `stats` adds them up.
    let stats = Command::new(env!("CARGO_BIN_EXE_pi-agents"))
        .args(["stats", "--by", "workflow,run", "--json"])
        .env("PI_AGENTS_STATE_DIR", root.path().join("state"))
        .output()
        .unwrap();
    assert!(stats.status.success());
    let rows: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["key"], json!(["t", run]));
    assert_eq!(rows[0]["agents"], 4);
    assert!(
        (rows[0]["usage"]["cost"].as_f64().unwrap() - 0.005).abs() < 1e-9,
        "{rows}"
    );
}

#[test]
fn workflow_budget_and_resume() {
    let (root, project) = setup();
    write_workflow(
        root.path(),
        "b.yaml",
        "name: b\nbudget: { max_usd: 0.0005 }\nsteps:\n  - id: one\n    prompt: first\n  - id: two\n    prompt: second\n",
    );
    write_workflow(
        root.path(),
        "r.yaml",
        "name: r\nsteps:\n  - id: one\n    prompt: first\n  - id: gate\n    run: \"test -f ok-file\"\n",
    );
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);

    let run = s.call("run_workflow", json!({"name": "b"})).unwrap()["runId"]
        .as_str()
        .unwrap()
        .to_string();
    let done = wf_done(&mut s, &run);
    assert_eq!(done["status"], "budget_exhausted", "{done}");
    assert!(done["output"]
        .as_str()
        .unwrap()
        .contains(&format!("resume={run}")));

    let run = s.call("run_workflow", json!({"name": "r"})).unwrap()["runId"]
        .as_str()
        .unwrap()
        .to_string();
    let done = wf_done(&mut s, &run);
    assert_eq!(done["status"], "failed", "{done}");
    let calls_before = std::fs::read_to_string(root.path().join("args.log"))
        .unwrap()
        .matches("--mode")
        .count();

    std::fs::write(project.join("ok-file"), "").unwrap();
    let run2 = s.call("run_workflow", json!({"resume": run})).unwrap()["runId"]
        .as_str()
        .unwrap()
        .to_string();
    let done = wf_done(&mut s, &run2);
    assert_eq!(done["status"], "done", "{done}");
    let calls_after = std::fs::read_to_string(root.path().join("args.log"))
        .unwrap()
        .matches("--mode")
        .count();
    assert_eq!(
        calls_before, calls_after,
        "resume must not rerun the finished agent step"
    );
    assert!(s.stash.iter().any(|v| v["event"] == "workflow_progress"
        && v["run"] == run2.as_str()
        && v["status"] == "reused"));

    // A changed file refuses to resume.
    write_workflow(
        root.path(),
        "r.yaml",
        "name: r\nsteps:\n  - id: one\n    prompt: changed\n",
    );
    let err = s.call("run_workflow", json!({"resume": run})).unwrap_err();
    assert!(err.contains("changed since run"), "{err}");
}

#[test]
fn code_mode_runs_scripts_with_host_functions() {
    let (root, project) = setup();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/a.rs"), "// TODO a\nfn a() {}\n").unwrap();
    std::fs::write(project.join("src/b.rs"), "// TODO b\n// TODO c\n").unwrap();
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);

    let r = s
        .call(
            "code_run",
            json!({"script": r#"
                const byFile = {};
                for (const m of grep("TODO")) byFile[m.file] = (byFile[m.file] || 0) + 1;
                const reps = agents([{ prompt: "look at a", type: "explore" }, { prompt: "look at b" }]);
                print("checked", Object.keys(byFile).length, "files");
                return { byFile, reports: reps.map(r => r.text) };
            "#}),
        )
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["output"], "checked 2 files");
    assert_eq!(r["result"]["byFile"]["src/b.rs"], 2);
    assert_eq!(
        r["result"]["reports"],
        json!(["report for: look at a", "report for: look at b"])
    );
    assert_eq!(r["stats"]["agents"], 2);
    // Code-mode agents are internal: no `done` events reach the shim.
    assert!(!s.stash.iter().any(|v| v["event"] == "done"));

    let r = s
        .call("code_run", json!({"script": "return exec('id')"}))
        .unwrap();
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("disabled"));

    let err = s.call("code_run", json!({"script": "  "})).unwrap_err();
    assert!(err.contains("empty"));
}

#[test]
fn code_mode_runs_workflows_and_can_be_stopped() {
    let (root, project) = setup();
    write_workflow(
        root.path(),
        "w.yaml",
        "name: w\ninputs: { word: { default: hi } }\nsteps:\n  - id: a\n    run: \"printf {{ inputs.word }}\"\n",
    );
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);

    let r = s
        .call(
            "code_run",
            json!({"script": "const w = workflow('w', { word: 'from-code' }); return [w.status, w.output]"}),
        )
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["result"], json!(["done", "from-code"]));
    assert_eq!(r["stats"]["workflows"], 1);
    // Runs started from code mode are quiet: the shim gets no workflow events.
    assert!(!s
        .stash
        .iter()
        .any(|v| v["event"].as_str().unwrap_or("").starts_with("workflow_")));

    let pending = s.send_raw(
        "code_run",
        json!({"runId": "c1", "script": "agents([{ prompt: 'SLEEP long' }]); return 1"}),
    );
    std::thread::sleep(Duration::from_millis(800));
    let started = Instant::now();
    s.call("code_stop", json!({"runId": "c1"})).unwrap();
    let res = s.wait_for(|v| v.get("id") == Some(&json!(pending)));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(res["result"]["ok"], false, "{res}");
    assert_eq!(res["result"]["error"], "stopped");
    let err = s.call("code_stop", json!({"runId": "c1"})).unwrap_err();
    assert!(err.contains("not running"));
}

#[test]
fn memory_indexes_reports_and_workflows_and_searches() {
    let (root, project) = setup();
    write_workflow(
        root.path(),
        "m.yaml",
        r#"
name: m
description: memory flow
inputs: { task: { required: true } }
steps:
  - id: recall
    memory: { search: "zebra", limit: 5 }
  - id: inner
    prompt: "giraffe inner {{ steps.recall.json.0.kind }}"
output: "{{ steps.inner.output }} giraffe final"
"#,
    );
    let mut s = Server::start(root.path());
    init(&mut s, root.path(), &project);

    // A finished top-level agent is remembered.
    let id = s
        .call(
            "spawn",
            json!({"description": "zebra hunt", "prompt": "find the zebra"}),
        )
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    s.done(&id);
    let r = s.call("memory_search", json!({"query": "zebra"})).unwrap();
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["kind"], "agent");
    assert_eq!(hits[0]["source"], id.as_str());
    assert_eq!(hits[0]["title"], "general-purpose: zebra hunt");

    // A workflow's memory step sees it; the workflow's own agents are not stored, its output is.
    let run = s
        .call(
            "run_workflow",
            json!({"name": "m", "inputs": {"task": "spot giraffes"}}),
        )
        .unwrap()["runId"]
        .as_str()
        .unwrap()
        .to_string();
    let done = wf_done(&mut s, &run);
    assert_eq!(done["status"], "done", "{done}");
    assert!(
        done["output"]
            .as_str()
            .unwrap()
            .contains("giraffe inner agent"),
        "{done}"
    );
    let r = s
        .call("memory_search", json!({"query": "giraffe"}))
        .unwrap();
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["kind"], "workflow");
    assert_eq!(hits[0]["title"], "m: spot giraffes");
    assert_eq!(hits[0]["source"], run.as_str());

    // Explicit decisions: save, filter by kind, get, forget.
    let saved = s
        .call(
            "memory_save",
            json!({"kind": "decision", "title": "Хранить память в SQLite", "body": "Решение: FTS5, один файл"}),
        )
        .unwrap();
    let mid = saved["id"].as_i64().unwrap();
    let r = s
        .call(
            "memory_search",
            json!({"query": "памяти", "kinds": ["decision"]}),
        )
        .unwrap();
    assert_eq!(r["hits"][0]["id"], mid, "{r}");
    assert!(r["text"].as_str().unwrap().contains("Хранить память"));
    let e = s.call("memory_get", json!({"id": mid})).unwrap();
    assert_eq!(e["body"], "Решение: FTS5, один файл");
    let r = s.call("memory_list", json!({})).unwrap();
    assert_eq!(r["hits"].as_array().unwrap().len(), 3);
    assert_eq!(r["hits"][0]["id"], mid, "newest first");
    assert_eq!(
        s.call("memory_forget", json!({"id": mid})).unwrap()["removed"],
        true
    );
    assert!(s.call("memory_get", json!({"id": mid})).is_err());
    let err = s
        .call(
            "memory_search",
            json!({"query": "zebra", "allProjects": true}),
        )
        .unwrap_err();
    assert!(err.contains("trusted project"), "{err}");
    let err = s
        .call("memory_list", json!({"allProjects": true}))
        .unwrap_err();
    assert!(err.contains("trusted project"), "{err}");
    let err = s
        .call("memory_search", json!({"query": "x", "kinds": ["secret"]}))
        .unwrap_err();
    assert!(err.contains("unknown memory kind"), "{err}");
    let err = s
        .call(
            "memory_save",
            json!({"kind": "note", "title": "t", "body": " "}),
        )
        .unwrap_err();
    assert!(err.contains("body"), "{err}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.path().join("state/memory.db"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

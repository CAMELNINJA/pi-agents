# AGENTS.md

This file provides guidance to AI coding agents when working with code in this repository.

## What this is

Claude-Code-style subagents for the `pi` coding agent: a Rust binary (`pi-agents`) plus a thin TypeScript pi extension (`extensions/shim.ts`). README.md is the user-facing spec for tools, workflows YAML, code mode, agent files, config and security limits. Keep it in sync when behavior changes.

## Commands

The checks CI runs on ubuntu and macOS:

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

- Single test: `cargo test <name_substring>`. Unit tests are `#[cfg(test)]` modules inside each `src/*.rs`. The end-to-end protocol tests are `cargo test --test protocol [name]`.
- The tests need a git identity configured, because they create worktrees.
- `.cargo/config.toml` sets `incompatible-rust-versions = "fallback"`. MSRV is 1.80 (`rust-version` in Cargo.toml).
- No JS build step. pi loads `extensions/shim.ts` directly (declared under `pi.extensions` in `package.json`).

## Architecture

```
pi (main agent) ── extensions/shim.ts ── JSON lines over stdio ──▶ pi-agents serve --stdio
                                                                   ├─ spawns `pi --mode json -p` per subagent (runner.rs)
                                                                   ├─ workflow engine (workflow/)
                                                                   ├─ code mode: QuickJS sandbox (codemode.rs)
                                                                   ├─ memory: SQLite FTS5 (memory.rs)
                                                                   └─ Rex panes running `pi-agents tail <id>` (rex.rs)
```

**Split of responsibility.** The shim holds only what has to live inside pi: tool registration, adding `prompt.md` plus the agent/workflow roster to the system prompt (`before_agent_start`), delivering background reports, and slash commands. Everything else lives in Rust. Prefer putting new logic in the binary. The shim finds the binary through `$PI_AGENTS_BIN`, then `~/.pi/agent/pi-agents/bin/`, then `target/{release,debug}`, then `PATH`, so a local `cargo build` is enough to test with pi. The shim does nothing when `PI_AGENTS_CHILD` is set, which keeps it out of subagents.

**Protocol** (`server.rs`). Requests are `{"id","method","params"}` and get back `{"id","result"}` or `{"id","error":{"message"}}`. Asynchronous notifications are `{"event": ...}` lines. `Shared::dispatch` routes the methods: `init` (must come first; carries `piCommand`, project cwd, trust, session file), `spawn`, `send`, `status`, `stop`, `list_agents`, and the workflow and code methods, which are implemented in `wfserve.rs`. `shutdown` or stdin EOF stops every child process.

**Subagent lifecycle.** `spawn` resolves the agent definition (`agents.rs`: bundled `agents/` → `~/.pi/agent/agents` → `<project>/.pi/agents` if trusted; flat frontmatter) and the model (`provider/model` is split by `split_model`). It can then take a fork snapshot (`fork.rs` copies the active branch of pi's JSONL session up to a leaf id) and create a worktree (`worktree.rs`, branch `pi-agents/<id>`). The child environment is filtered (`security.rs`) and the cwd is confined to the project. `runner.rs` runs `pi --mode json -p` with stdin closed (an open stdin can hang `pi -p`), parses the event stream, and writes progress to the log. `registry.rs` stores durable records and logs under `<state>/sessions/<parent session>/<id>.{json,log}`, which the CLI (`cli.rs`: `ls`/`logs`/`tail`/`stop`) and the Rex panes read.

**Workflows** (`src/workflow/`). `def.rs` holds the YAML schema (unknown keys are errors). `discover.rs` does the lookup with later files overriding earlier ones: bundled `workflows/` → `~/.pi/agent/workflows` → `<repo>/.pi/workflows` if trusted. `template.rs` handles `{{ path }}` lookups only. `schema.rs` parses JSON answers and retries with repair prompts. `engine.rs` runs the steps (`prompt`/`run`/`parallel`/`foreach`, `loop.until`, budget). `state.rs` persists runs so `resume` can reuse finished steps. The engine is decoupled from the server through the `Host` trait. `wfserve.rs` implements `Host` on top of the normal spawn path, so workflow agents get the same agents, models, worktrees and panes as ordinary ones. Code mode (`codemode.rs`) uses that same `Host`.

**Memory** (`memory.rs`). One SQLite file (`rusqlite` with bundled SQLite, FTS5) at `<state>/memory.db`, opened per operation inside `spawn_blocking` (`server::with_memory`). Entries are keyed by `memory::project_key` (git root). `server.rs` stores finished non-quiet agent reports (`index_report`), `wfserve.rs` stores `done` workflow outputs, and the `memory_*` protocol methods, the workflow `memory` step (`Host::memory_search`) and `pi-agents memory` read and write it. Keep `rusqlite` on a version whose dependency tree builds on the MSRV.

**State and config.** `config.rs` reads `~/.pi/agent/pi-agents.json`, where every field is optional and invalid files fall back to defaults. `PI_CODING_AGENT_DIR` overrides `~/.pi/agent`, and `PI_AGENTS_STATE_DIR` overrides the state root; the tests use both to stay hermetic. `PI_AGENTS_REX_BIN` overrides the `rex` binary. Private directories are created with mode 0700 through `config::private_dir`.

## Testing notes

`tests/protocol.rs` starts the real `pi-agents serve --stdio` against a fake `pi` shell script (the `FAKE_PI` constant). The script records its arguments and replays pi-style JSON events. Magic words in the prompt change what it does: `SLEEP` (hang), `FAIL` (exit 3), `JSONREPLY` (fenced JSON answer). Extend this script, not a real pi, when testing new protocol behavior. The test also sets `GITHUB_TOKEN` to check that it does not leak into subagents.

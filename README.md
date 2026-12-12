# pi-agents

Claude-Code-style subagents for [pi](https://pi.dev).

The main agent does the work itself (reads, searches, edits, runs tests). Subagents are an optional tool for three cases: a broad search where only the conclusion matters, independent work that can run in parallel, and changes better done by a different (stronger or cheaper) model.

- **One `agent` tool** instead of one tool per role. `subagent_type` picks the agent; without it you get a general-purpose agent on the main model.
- **`fork: true`**: the subagent starts from a copy of the current conversation, so a one-line directive is enough. No hand-written briefs.
- **`background: true`**: the call returns immediately and the report arrives later as a message. The model does not poll.
- **`isolation: "worktree"`**: each writing agent works in its own git worktree on branch `pi-agents/<id>`. Clean worktrees are removed afterwards; worktrees with changes are kept and reported.
- **`agent_send`**: continue a finished agent with its context intact.
- **Rex panes**: inside [Rex](https://www.superlogical.com/rex), every agent gets a pane beside pi that follows its live log with a real-time status line showing agent type, model, turns, token usage, cost, worktree branch, and **OpenRouter account balance** (when using OpenRouter models).
- **`/review`**: opens [leaf](https://leaf.dipxsy.app) (`leaf diff`, or `leaf plan <file>`) beside pi, so you can comment on a change and send the comments back to the agent.

## How it is built

```
pi (main agent)
 └─ extensions/shim.ts  ── JSON lines over stdio ──▶  pi-agents serve --stdio  (Rust)
                                                        ├─ spawns `pi --mode json -p` per subagent
                                                        ├─ fork snapshots, worktrees, records, logs
                                                        └─ Rex panes running `pi-agents tail <id>`
```

pi extensions must be TypeScript, so the shim holds only what needs to live inside pi: tool registration, the system prompt addition, and delivering background reports. Everything else is in the `pi-agents` binary, which also works as a CLI on its own.

## Install

1. Install the binary, either from a release or from source:

   ```sh
   curl -fsSL https://raw.githubusercontent.com/CAMELNINJA/pi-agents/main/install.sh | sh
   # or
   cargo install --git https://github.com/CAMELNINJA/pi-agents
   ```

   The shim looks for the binary at `$PI_AGENTS_BIN`, then `~/.pi/agent/pi-agents/bin/pi-agents`, then `target/release` or `target/debug` inside the package (for local development), then `PATH`.

2. Install the pi package:

   ```sh
   pi install git:github.com/CAMELNINJA/pi-agents
   # or, while developing:
   pi install /path/to/pi-agents
   ```

3. Optional: run `leaf agent setup` so `/review` comments reach pi.

## Tools

| Tool | Parameters |
|---|---|
| `agent` | `description`, `prompt`, optional `subagent_type`, `fork`, `background`, `isolation: "worktree"`, `cwd` (inside the project), `model` (`provider/model`) |
| `agent_send` | `id`, `message`, optional `background` |
| `agent_status` | optional `id` |
| `agent_stop` | `id` |
| `workflow` | `name`, optional `inputs` (object), `background`, `resume` (run id) |
| `code` | `description`, `script` (JavaScript), optional `timeout_ms`, `cwd` |
| `memory` | `action` (`search`, `list`, `get`, `save`, `forget`), plus `query`, `kinds`, `limit`, `all_projects`, `id`, `title`, `body`, `kind` as the action needs |

Commands: `/agents` lists this session's agents. `/review [plan <file>]` opens leaf. `/workflow <name> [key=value ...]` starts a workflow in the background (`/workflow resume <run-id>` resumes one). `/workflows` lists workflows and recent runs.

## Workflows

A workflow is a YAML file the core runs on its own. Intermediate agent reports and command output never enter the main agent's context; only the workflow's `output` comes back, so long multi-step jobs cost far fewer main-model tokens. Each step can use a cheaper model.

Files are searched in this order, and a later file overrides an earlier one with the same `name`:

1. bundled `workflows/` (`review`, `fix-until-green`, `research`, `design-challenge`)
2. `~/.pi/agent/workflows/*.yaml`
3. `<repo>/.pi/workflows/*.yaml`, only when the project is trusted

```yaml
name: review
description: Parallel review, then one verification pass
when_to_use: Before a PR                  # shown to the model
inputs:
  target: { description: "git range or path", default: "git diff HEAD" }
budget: { max_usd: 0.50 }                 # stops live agents when exceeded
concurrency: 4
steps:
  - id: scan
    parallel:
      - id: bugs
        agent: reviewer                   # any subagent_type
        model: openrouter/nvidia/nemotron-3.5-lightning   # optional override
        prompt: "Bugs in {{ inputs.target }}"
        schema: { type: object, required: [findings] }    # answer parsed into .json, repaired up to 2 times
      - id: tests
        run: "cargo test 2>&1 | tail -40" # shell step
        continue_on_error: true
  - id: each
    foreach: "{{ steps.scan.bugs.json.findings }}"
    as: finding
    limit: 10
    step: { id: check, agent: explore, prompt: "Is this real? {{ finding }}" }
  - id: fix
    when: "{{ steps.scan.bugs.json.findings }}"   # skipped when empty
    agent: implementor
    prompt: "Fix: {{ steps.scan.bugs.json.findings }}"
    loop:
      max: 3
      until: { run: "cargo test" }        # or output_contains: DONE, or empty: json.gaps
      feedback: "Still failing:\n{{ until.output }}"   # sent to the same agent session
output: "{{ steps.fix.output }}"
```

- Step kinds: `prompt` (agent), `run` (shell, `sh -c` in the project, filtered env, `timeout_secs`), `parallel` (agent/run children), `foreach` (one child per item; items from a JSON array or lines), `memory` (`memory: { search: "{{ inputs.task }}", kinds: [decision], limit: 8 }` searches [memory](#memory) for the project; `.output` is a markdown list of hits, empty when none, and `.json` the hits).
- Templates are `{{ path }}` lookups only: `inputs.*`, `steps.<id>.output|json|status|exit_code`, `steps.<parallel>.<child>.*`, `steps.<foreach>.items.N.*`, and inside loops `until.output`, `loop.iteration`.
- Unknown keys are errors. A failed step fails the run unless `continue_on_error: true`.
- YAML anchors and aliases work, so several steps can share one prompt or schema.
- `design-challenge` (inputs `task`, optional `context`): reads memory, maps the code with `explore`, has `architect` draft a technical design and `integrator` an integration plan in parallel, lets `skeptic`, `ops-security` and `integrator` challenge them, then has `architect` answer every objection and write the final document (design, integration plan, decisions on objections, rejected alternatives, risks, open questions).
- Every run is recorded in `~/.pi/agent/pi-agents/workflow-runs/<run-id>.json`. `resume` reuses the steps that finished, as long as the workflow file has not changed.

## Code mode

The `code` tool runs a JavaScript program in an embedded QuickJS sandbox, so the model can do in one call what would otherwise take many tool calls, and only gets back what the script prints or returns:

```js
const byFile = {};
for (const m of grep(/\.unwrap\(\)/, { glob: "*.rs" })) byFile[m.file] = (byFile[m.file] || 0) + 1;
return Object.entries(byFile).sort((a, b) => b[1] - a[1]).slice(0, 10);
```

| Function | Returns |
|---|---|
| `read(path, {offset, limit})` | file text (`offset` is a 1-based line) |
| `ls(path)` | `[{name, dir, size}]` |
| `glob(pattern, {path, max})` | relative paths, `.gitignore` respected |
| `grep(regex, {path, glob, max})` | `[{file, line, text}]` |
| `agent(prompt, {type, model, description})` | `{ok, status, text, cost}` |
| `agents([{prompt, type}, ...])` | the same, run in parallel (up to 8) |
| `workflow(name, inputs)` | `{runId, status, output, error, cost}` after the run finishes |
| `exec(cmd, {timeout})` | `{code, output}`; only with `"codeExec": true` |
| `print(...)` / `console.log` | adds to the output |

There is no network and no file writing; edits go through pi's normal tools so they show up in the diff. Paths cannot leave the project. Stopping the tool call interrupts the script and stops the agents and workflow runs it started. Limits: 60 s of execution by default (time spent waiting on agents or `exec` does not count), 256 MB of memory, 20 KiB each for output and result.

## Agents

An agent is a markdown file with flat frontmatter:

```markdown
---
name: explore
description: Fast read-only search ... (the main agent sees this)
provider: openrouter
model: nvidia/nemotron-3.5-lightning
thinking: off
tools: read,grep,find,ls
isolation: worktree        # optional default for this agent
---
System prompt for the agent.
```

Lookup order, where later entries override earlier ones by name:

1. bundled `agents/` (`explore`, `implementor`, `reviewer`, and the read-only design roles `architect`, `integrator`, `skeptic`, `ops-security`)
2. `~/.pi/agent/agents/*.md`
3. `<project>/.pi/agents/*.md`, only for trusted projects

Agents without `model` use the main agent's model. Rename a file to `name.md.disabled` to turn it off.

## Memory

A local store, per project, of decisions, notes, agent reports and workflow outputs, with full-text search. It is one SQLite file with an FTS5 index at `~/.pi/agent/pi-agents/memory.db` (under `PI_AGENTS_STATE_DIR` when set).

- **Kinds.** `decision` and `note` are saved explicitly (the `memory` tool, `pi-agents memory save`). `agent` and `workflow` entries are added automatically: the final report of every top-level agent that finishes successfully, and the output of every workflow run that ends `done`. Agents started by a workflow are not stored on their own; only the workflow's output is. Set `"memoryAutoIndex": false` to turn automatic entries off.
- **Projects.** Entries are keyed by the project's git root, so subdirectories share one memory. Searches stay inside the current project unless `all_projects` / `--all-projects` is given. The `memory` tool accepts `all_projects` only in a trusted project, so an untrusted repo cannot prompt the model into reading other projects' memory; the CLI is not restricted.
- **Search.** Words are matched case-insensitively and OR-ed, best matches first (titles weigh more). Words of five or more letters also match other endings (`памяти` finds `память`), so search with a few content words, not a sentence. Bodies are capped at 32 KiB.

```sh
pi-agents memory search sqlite storage [--kind decision] [--all-projects] [--limit N] [--json]
pi-agents memory list [--kind agent]
pi-agents memory show <id>
echo "FTS5, one file per user; rejected: embeddings" | pi-agents memory save --kind decision --title "Memory in SQLite"
pi-agents memory forget <id>
```

## CLI

```sh
pi-agents ls [--all] [--json]     # recent agents across sessions
pi-agents logs <id>               # full log and report
pi-agents tail <id>               # follow a running agent
pi-agents stop <id>
pi-agents review [--plan FILE] [-- leaf args]
pi-agents memory search|list|show|save|forget   # see Memory
pi-agents stats [--by type,model,workflow,run,day] [--since 7d] [--limit N] [--json]
```

Ids can be shortened to any unique prefix.

`stats` adds up tokens (input, output, cache read/write), turns and cost from the agent records and groups them by the `--by` keys, most expensive first (default `--by type`). Agents started by a workflow are tagged with the workflow name and run id, and agents started by code mode with `code`. Agents the main agent started directly show up as `direct`, and so do records written before this tagging existed. Cost is whatever pi reports for the model: a model pi has no price for shows tokens but `$0`.

## Configuration

`~/.pi/agent/pi-agents.json`. Every field is optional:

```json
{
  "rexPanes": true,
  "rexLingerSecs": 20,
  "maxConcurrent": 6,
  "reportCapBytes": 51200,
  "envAllow": ["AWS_SESSION_TOKEN"],
  "subagentExtensions": ["~/.pi/agent/npm/node_modules/@gotgenes/pi-permission-system"],
  "hideRexAdapterSubagent": true,
  "codeExec": false,
  "codeOutputCapBytes": 20480,
  "memoryAutoIndex": true
}
```

`hideRexAdapterSubagent` hides the `subagent` tool from [pi-rex-adapter](https://pi.dev/packages/pi-rex-adapter) so the model has a single way to delegate. That package's `/btw` and `/bg` keep working.

## Security

Subagents run without asking for confirmation, so they are limited:

- **Filtered environment.** Variables that look like credentials (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*AUTH*`, …), `SSH_AUTH_SOCK`, `KUBECONFIG`, `DOCKER_CONFIG`, `NETRC` and `REX_*` are dropped. Provider keys ending in `_API_KEY` are kept, and `envAllow` re-allows variables by name.
- **Confined cwd.** `cwd` must resolve, after following symlinks, to the project or a folder inside it.
- **No project resources.** Subagents start with `--no-extensions -na`. Only `subagentExtensions` are loaded into them; listing pi-permission-system there forwards their `ask` prompts to your pi.
- **Private files.** Records, logs and transcripts live in `~/.pi/agent/pi-agents/` with mode `0700`. The memory database there (`memory.db`, mode `0600`) keeps agent reports and workflow outputs in plain text; anything an agent wrote into a report, including a secret it read, stays there until you `pi-agents memory forget` it.

These limits reduce prompt-injection risk but do not remove it: an agent with `bash` can run any command as you.

## OpenRouter Account Balance

When an agent uses an OpenRouter model (model string starts with `openrouter/`), the status line in Rex panes will show your current OpenRouter account balance:

```
implementor · openrouter/nvidia/x · 3 turns · ↑1200 (R200) ↓500 W50 · $0.0012 · OR: $15.50 (76%) · wt: pi-agents/abc123
```

The balance is fetched from the OpenRouter API (`/api/v1/credits` or `/api/v1/auth/key`) using your API key. The key is read from environment variables:
- `OPENROUTER_API_KEY` (standard)
- `OPEN_ROUTER_API_KEY`
- `PI_OPENROUTER_API_KEY`

**Caching:** Balance is cached for 5 minutes to avoid excessive API calls. The `pi-agents serve` process runs a background task that refreshes the cache. The `pi-agents tail` command (used by Rex panes) fetches the balance once at startup.

**Requirements:** Your API key must have permission to read account credits (most OpenRouter keys do).

## Development

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

`tests/protocol.rs` drives `pi-agents serve` end to end with a fake `pi` script.

## License

MIT

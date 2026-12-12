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

Commands: `/agents` lists this session's agents. `/review [plan <file>]` opens leaf.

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

1. bundled `agents/` (`explore`, `implementor`, `reviewer`)
2. `~/.pi/agent/agents/*.md`
3. `<project>/.pi/agents/*.md`, only for trusted projects

Agents without `model` use the main agent's model. Rename a file to `name.md.disabled` to turn it off.

## CLI

```sh
pi-agents ls [--all] [--json]     # recent agents across sessions
pi-agents logs <id>               # full log and report
pi-agents tail <id>               # follow a running agent
pi-agents stop <id>
pi-agents review [--plan FILE] [-- leaf args]
```

Ids can be shortened to any unique prefix.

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
  "hideRexAdapterSubagent": true
}
```

`hideRexAdapterSubagent` hides the `subagent` tool from [pi-rex-adapter](https://pi.dev/packages/pi-rex-adapter) so the model has a single way to delegate. That package's `/btw` and `/bg` keep working.

## Security

Subagents run without asking for confirmation, so they are limited:

- **Filtered environment.** Variables that look like credentials (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*AUTH*`, …), `SSH_AUTH_SOCK`, `KUBECONFIG`, `DOCKER_CONFIG`, `NETRC` and `REX_*` are dropped. Provider keys ending in `_API_KEY` are kept, and `envAllow` re-allows variables by name.
- **Confined cwd.** `cwd` must resolve, after following symlinks, to the project or a folder inside it.
- **No project resources.** Subagents start with `--no-extensions -na`. Only `subagentExtensions` are loaded into them; listing pi-permission-system there forwards their `ask` prompts to your pi.
- **Private files.** Records, logs and transcripts live in `~/.pi/agent/pi-agents/` with mode `0700`.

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

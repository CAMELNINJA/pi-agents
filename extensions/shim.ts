/**
 * pi-agents shim: the only part that has to live inside pi.
 *
 * It registers the `agent`, `agent_send`, `agent_status` and `agent_stop` tools, adds the
 * subagent guidance to the system prompt, and forwards everything to the Rust core
 * (`pi-agents serve --stdio`) over JSON lines. Background agents report back through
 * `pi.sendMessage(..., { deliverAs: "followUp", triggerTurn: true })`.
 */

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import * as readline from "node:readline";
import { fileURLToPath } from "node:url";
import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";

const PKG_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const PROMPT_PATH = path.join(PKG_DIR, "prompt.md");
const BUNDLED_AGENTS = path.join(PKG_DIR, "agents");
const BUNDLED_WORKFLOWS = path.join(PKG_DIR, "workflows");
const MESSAGE_TYPE = "pi-agents";

type Json = any;

interface ShimConfig {
  hideRexAdapterSubagent: boolean;
}

function loadShimConfig(): ShimConfig {
  try {
    const raw = JSON.parse(fs.readFileSync(path.join(getAgentDir(), "pi-agents.json"), "utf8"));
    return { hideRexAdapterSubagent: raw?.hideRexAdapterSubagent !== false };
  } catch {
    return { hideRexAdapterSubagent: true };
  }
}

function isFile(p: string): boolean {
  try {
    return fs.statSync(p).isFile();
  } catch {
    return false;
  }
}

function findBinary(): string | undefined {
  const candidates = [
    process.env.PI_AGENTS_BIN,
    path.join(getAgentDir(), "pi-agents", "bin", "pi-agents"),
    path.join(PKG_DIR, "target", "release", "pi-agents"),
    path.join(PKG_DIR, "target", "debug", "pi-agents"),
    ...(process.env.PATH ?? "").split(path.delimiter).map((dir) => path.join(dir, "pi-agents")),
  ];
  return candidates.find((c): c is string => !!c && isFile(c));
}

/** How to start another pi: the same node + script this pi runs on, else `pi` from PATH. */
function piCommand(): string[] {
  const script = process.argv[1];
  if (script && !script.startsWith("/$bunfs/") && isFile(script)) return [process.execPath, script];
  return ["pi"];
}

const INSTALL_HINT =
  "pi-agents: the `pi-agents` binary was not found. Install it with `cargo install --git https://github.com/CAMELNINJA/pi-agents` " +
  "or the install.sh from the repo's releases, or set PI_AGENTS_BIN.";

interface DoneEvent {
  event: "done";
  agent: string;
  status: "done" | "failed" | "stopped";
  agentType: string;
  description: string;
  report: string;
  footer: string;
}

interface WorkflowDoneEvent {
  event: "workflow_done";
  run: string;
  workflow: string;
  status: "done" | "failed" | "stopped" | "budget_exhausted";
  output: string;
  error?: string;
  cost: number;
  footer: string;
}

interface Waiter {
  onProgress: (ev: Json) => void;
  resolve: (ev: DoneEvent) => void;
}

class Core {
  private proc?: ChildProcessWithoutNullStreams;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: Json) => void; reject: (e: Error) => void }>();
  private waiters = new Map<string, Waiter>();
  private runWaiters = new Map<string, { onProgress: (ev: Json) => void; resolve: (ev: WorkflowDoneEvent) => void }>();
  private finishedRuns = new Map<string, WorkflowDoneEvent>();
  private backgroundRuns = new Set<string>();
  private finished = new Map<string, DoneEvent>();
  private background = new Set<string>();
  private stderr = "";
  agents: Json[] = [];
  workflows: Json[] = [];

  constructor(
    private binary: string,
    private onBackgroundDone: (ev: DoneEvent) => void,
    private onBackgroundRunDone: (ev: WorkflowDoneEvent) => void,
  ) {}

  start() {
    const proc = spawn(this.binary, ["serve", "--stdio"], { stdio: ["pipe", "pipe", "pipe"], env: process.env });
    this.proc = proc;
    readline.createInterface({ input: proc.stdout }).on("line", (line) => this.onLine(line));
    proc.stderr.on("data", (d) => {
      this.stderr = (this.stderr + d.toString()).slice(-4000);
    });
    proc.on("exit", (code) => {
      this.proc = undefined;
      const err = new Error(`pi-agents core exited (code ${code}). ${this.stderr.trim()}`);
      for (const p of this.pending.values()) p.reject(err);
      this.pending.clear();
      for (const [agent, w] of this.waiters) {
        w.resolve({ event: "done", agent, status: "failed", agentType: "?", description: "", report: err.message, footer: agent });
      }
      this.waiters.clear();
      for (const [run, w] of this.runWaiters) {
        w.resolve({ event: "workflow_done", run, workflow: "?", status: "failed", output: err.message, cost: 0, footer: run });
      }
      this.runWaiters.clear();
    });
    proc.on("error", () => {});
  }

  get alive() {
    return !!this.proc;
  }

  private onLine(line: string) {
    let msg: Json;
    try {
      msg = JSON.parse(line);
    } catch {
      return;
    }
    if (msg.event === "progress") {
      this.waiters.get(msg.agent)?.onProgress(msg);
      return;
    }
    if (msg.event === "workflow_progress") {
      this.runWaiters.get(msg.run)?.onProgress(msg);
      return;
    }
    if (msg.event === "workflow_done") {
      const ev = msg as WorkflowDoneEvent;
      const waiter = this.runWaiters.get(ev.run);
      if (waiter) {
        this.runWaiters.delete(ev.run);
        waiter.resolve(ev);
      } else if (this.backgroundRuns.delete(ev.run)) {
        this.onBackgroundRunDone(ev);
      } else {
        this.finishedRuns.set(ev.run, ev);
      }
      return;
    }
    if (msg.event === "done") {
      const ev = msg as DoneEvent;
      const waiter = this.waiters.get(ev.agent);
      if (waiter) {
        this.waiters.delete(ev.agent);
        waiter.resolve(ev);
      } else if (this.background.delete(ev.agent)) {
        this.onBackgroundDone(ev);
      } else {
        // Finished before the caller decided how to wait for it.
        this.finished.set(ev.agent, ev);
      }
      return;
    }
    const p = this.pending.get(msg.id);
    if (!p) return;
    this.pending.delete(msg.id);
    if (msg.error) p.reject(new Error(msg.error.message ?? "pi-agents error"));
    else p.resolve(msg.result);
  }

  call(method: string, params: Json = {}): Promise<Json> {
    if (!this.proc) return Promise.reject(new Error("pi-agents core is not running"));
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.proc!.stdin.write(`${JSON.stringify({ id, method, params })}\n`);
    });
  }

  wait(agent: string, onProgress: (ev: Json) => void): Promise<DoneEvent> {
    const early = this.finished.get(agent);
    if (early) {
      this.finished.delete(agent);
      return Promise.resolve(early);
    }
    return new Promise((resolve) => this.waiters.set(agent, { onProgress, resolve }));
  }

  waitRun(run: string, onProgress: (ev: Json) => void): Promise<WorkflowDoneEvent> {
    const early = this.finishedRuns.get(run);
    if (early) {
      this.finishedRuns.delete(run);
      return Promise.resolve(early);
    }
    return new Promise((resolve) => this.runWaiters.set(run, { onProgress, resolve }));
  }

  detachRun(run: string) {
    const early = this.finishedRuns.get(run);
    if (early) {
      this.finishedRuns.delete(run);
      this.onBackgroundRunDone(early);
    } else {
      this.backgroundRuns.add(run);
    }
  }

  async refreshWorkflows() {
    try {
      const res = await this.call("list_workflows", {});
      this.workflows = res.workflows ?? [];
    } catch {
      this.workflows = [];
    }
  }

  detach(agent: string) {
    const early = this.finished.get(agent);
    if (early) {
      this.finished.delete(agent);
      this.onBackgroundDone(early);
    } else {
      this.background.add(agent);
    }
  }

  stop() {
    const proc = this.proc;
    if (!proc) return;
    try {
      proc.stdin.write(`${JSON.stringify({ id: 0, method: "shutdown" })}\n`);
      proc.stdin.end();
    } catch {
      // already gone
    }
    setTimeout(() => proc.kill("SIGTERM"), 10_000).unref();
  }
}

function text(t: string, details: Json = {}) {
  return { content: [{ type: "text" as const, text: t }], details };
}

function resultText(ev: DoneEvent): string {
  const head = ev.status === "done" ? "" : `[agent ${ev.status}]\n`;
  return `${head}${ev.report}\n\n— ${ev.footer}`;
}

/** Entry to fork from: the parent of the assistant message that is calling this tool. */
function forkPoint(ctx: Json, toolCallId: string): { sessionFile: string; leafId?: string } {
  const sm = ctx.sessionManager;
  const sessionFile: string | undefined = sm.getSessionFile?.();
  if (!sessionFile || !isFile(sessionFile)) {
    throw new Error("fork needs a saved session (this one is ephemeral or not written yet); call agent without fork and include the needed context in the prompt");
  }
  const branch: Json[] = sm.getBranch?.() ?? [];
  for (let i = branch.length - 1; i >= 0; i--) {
    const content = branch[i]?.message?.content;
    if (Array.isArray(content) && content.some((c: Json) => c?.type === "toolCall" && c?.id === toolCallId)) {
      return { sessionFile, leafId: branch[i].parentId ?? undefined };
    }
  }
  return { sessionFile, leafId: sm.getLeafId?.() ?? undefined };
}

function runResultText(ev: WorkflowDoneEvent): string {
  const head = ev.status === "done" ? "" : `[workflow ${ev.status}]\n`;
  return `${head}${ev.output}\n\n— ${ev.footer}`;
}

/** `k=v k2="two words"` → {k: "v", k2: "two words"}; a bare first word is the name. */
function parseWorkflowArgs(args: string): { name: string; inputs: Record<string, string> } {
  const tokens = (args ?? "").match(/(?:[^\s"]+|"[^"]*")+/g) ?? [];
  const inputs: Record<string, string> = {};
  let name = "";
  for (const t of tokens) {
    const eq = t.indexOf("=");
    if (eq > 0) inputs[t.slice(0, eq)] = t.slice(eq + 1).replace(/^"(.*)"$/, "$1");
    else if (!name) name = t;
  }
  return { name, inputs };
}

function workflowRoster(workflows: Json[]): string {
  if (!workflows.length) return "";
  const lines = workflows.map((w: Json) => {
    const inputs = (w.inputs ?? [])
      .map((i: Json) => `${i.name}${i.required ? "*" : ""}${i.description ? ` (${i.description})` : ""}`)
      .join(", ");
    return `- ${w.name}: ${w.description}${w.whenToUse ? ` Use when: ${w.whenToUse}` : ""}${inputs ? ` Inputs: ${inputs}` : ""}`;
  });
  return `\n\nAvailable workflows (run with the \`workflow\` tool; * = required input):\n${lines.join("\n")}`;
}

function progressLine(agentType: string, calls: number, last?: string): string {
  return `${agentType} running · ${calls} tool call${calls === 1 ? "" : "s"}${last ? ` · ${last}` : ""}`;
}

export default function (pi: ExtensionAPI) {
  // Never load inside our own subagents (e.g. via subagentExtensions).
  if (process.env.PI_AGENTS_CHILD) return;

  const shimConfig = loadShimConfig();
  let core: Core | undefined;
  let prompt = "";
  try {
    prompt = fs.readFileSync(PROMPT_PATH, "utf8").trim();
  } catch {
    prompt = "";
  }

  const deliver = (ev: DoneEvent) => {
    pi.sendMessage(
      {
        customType: MESSAGE_TYPE,
        content: `Background agent ${ev.agent} (${ev.agentType}: ${ev.description}) finished: ${ev.status}.\n\n${resultText(ev)}`,
        display: true,
        details: { agent: ev.agent, status: ev.status },
      },
      { deliverAs: "followUp", triggerTurn: true },
    );
  };

  const deliverRun = (ev: WorkflowDoneEvent) => {
    pi.sendMessage(
      {
        customType: MESSAGE_TYPE,
        content: `Background workflow ${ev.run} (${ev.workflow}) finished: ${ev.status}.\n\n${runResultText(ev)}`,
        display: true,
        details: { run: ev.run, status: ev.status },
      },
      { deliverAs: "followUp", triggerTurn: true },
    );
  };

  const ensureCore = (): Core => {
    if (core?.alive) return core;
    throw new Error(INSTALL_HINT);
  };

  pi.on("session_start", async (_event: Json, ctx: Json) => {
    core?.stop();
    core = undefined;
    const binary = findBinary();
    if (!binary) {
      ctx.ui?.notify?.(INSTALL_HINT, "warning");
      return;
    }
    const c = new Core(binary, deliver, deliverRun);
    c.start();
    try {
      const info = await c.call("init", {
        piCommand: piCommand(),
        bundledAgentsDir: BUNDLED_AGENTS,
        bundledWorkflowsDir: BUNDLED_WORKFLOWS,
        parentSessionId: ctx.sessionManager.getSessionId(),
        projectCwd: ctx.cwd,
        projectTrusted: !!ctx.isProjectTrusted?.(),
        parentProvider: ctx.model?.provider,
        parentModel: ctx.model?.id,
        parentThinking: pi.getThinkingLevel?.() ?? ctx.thinkingLevel,
      });
      c.agents = info.agents ?? [];
      await c.refreshWorkflows();
      core = c;
    } catch (err: Json) {
      c.stop();
      ctx.ui?.notify?.(`pi-agents: core failed to start: ${err?.message ?? err}`, "error");
    }
  });

  pi.on("session_shutdown", async () => {
    core?.stop();
    core = undefined;
  });

  pi.on("before_agent_start", async (event: Json, ctx: Json) => {
    if (shimConfig.hideRexAdapterSubagent) {
      const active = pi.getActiveTools();
      if (active.includes("subagent")) pi.setActiveTools(active.filter((n) => n !== "subagent"));
    }
    if (!core?.alive || !prompt) return;
    // Keep the parent model current so general-purpose agents inherit a /model switch.
    const roster = core.agents
      .map((a: Json) => `- ${a.name}${a.model ? ` (${a.provider ? `${a.provider}/` : ""}${a.model})` : ""}: ${a.description}`)
      .join("\n");
    void ctx;
    await core.refreshWorkflows();
    return {
      systemPrompt: `${event.systemPrompt}\n\n${prompt}\n\nAvailable subagent_type values:\n${roster}${workflowRoster(core.workflows)}`,
    };
  });

  pi.registerTool({
    name: "agent",
    label: "Agent",
    description:
      "Launch a subagent in its own context. Only its final report comes back. Optional: do simple work yourself. " +
      "subagent_type picks the agent (default general-purpose). fork: true gives it a copy of this conversation so a short directive is enough. " +
      "background: true returns immediately; the report arrives later as a message. isolation: \"worktree\" runs it in its own git worktree.",
    promptSnippet: "agent: launch an optional subagent (explore / implementor / ...) with its own context; see 'Working with subagents'.",
    parameters: Type.Object({
      description: Type.String({ description: "Short (3-5 word) summary of the task" }),
      prompt: Type.String({ description: "The task. Without fork, include all context the agent needs." }),
      subagent_type: Type.Optional(Type.String({ description: "Agent name; omit for general-purpose" })),
      fork: Type.Optional(Type.Boolean({ description: "Give the agent a copy of this conversation" })),
      background: Type.Optional(Type.Boolean({ description: "Return at once; report arrives as a message" })),
      isolation: Type.Optional(Type.String({ description: "\"worktree\" to run in a separate git worktree" })),
      cwd: Type.Optional(Type.String({ description: "Working directory inside the project" })),
      model: Type.Optional(Type.String({ description: "Override model as provider/model" })),
    }),
    async execute(toolCallId: string, params: Json, signal: AbortSignal | undefined, onUpdate: Json, ctx: Json) {
      const c = ensureCore();
      const spawnParams: Json = {
        description: params.description,
        prompt: params.prompt,
        subagentType: params.subagent_type,
        isolation: params.isolation,
        cwd: params.cwd,
        model: params.model,
      };
      if (params.fork) spawnParams.fork = forkPoint(ctx, toolCallId);
      const started = await c.call("spawn", spawnParams);
      const id: string = started.id;
      if (params.background) {
        c.detach(id);
        return text(`Started agent ${id} (${started.agentType}${started.model ? `, ${started.model}` : ""}) in the background. Its report will arrive as a message; do not poll for it.`, { agent: id });
      }
      let calls = 0;
      const onAbort = () => void c.call("stop", { id }).catch(() => {});
      signal?.addEventListener("abort", onAbort, { once: true });
      try {
        const ev = await c.wait(id, (p) => {
          if (p.tool) {
            calls++;
            onUpdate?.(text(progressLine(started.agentType, calls, `${p.tool} ${p.summary ?? ""}`.trim()), { agent: id }));
          }
        });
        return { ...text(resultText(ev), { agent: id, status: ev.status }), isError: ev.status === "failed" };
      } finally {
        signal?.removeEventListener("abort", onAbort);
      }
    },
  });

  pi.registerTool({
    name: "agent_send",
    label: "Agent send",
    description: "Continue a finished agent (by id) with a follow-up message; it keeps its previous context.",
    parameters: Type.Object({
      id: Type.String({ description: "Agent id (or unique prefix)" }),
      message: Type.String({ description: "Follow-up instruction" }),
      background: Type.Optional(Type.Boolean()),
    }),
    async execute(_toolCallId: string, params: Json, signal: AbortSignal | undefined, onUpdate: Json) {
      const c = ensureCore();
      const { id } = await c.call("send", { id: params.id, message: params.message });
      if (params.background) {
        c.detach(id);
        return text(`Agent ${id} is working on the follow-up in the background.`, { agent: id });
      }
      let calls = 0;
      const onAbort = () => void c.call("stop", { id }).catch(() => {});
      signal?.addEventListener("abort", onAbort, { once: true });
      try {
        const ev = await c.wait(id, (p) => {
          if (p.tool) onUpdate?.(text(progressLine("agent", ++calls, `${p.tool} ${p.summary ?? ""}`.trim()), { agent: id }));
        });
        return { ...text(resultText(ev), { agent: id, status: ev.status }), isError: ev.status === "failed" };
      } finally {
        signal?.removeEventListener("abort", onAbort);
      }
    },
  });

  pi.registerTool({
    name: "agent_status",
    label: "Agent status",
    description: "Show this session's agents, or one agent by id. Not needed to wait for background agents.",
    parameters: Type.Object({ id: Type.Optional(Type.String()) }),
    async execute(_toolCallId: string, params: Json) {
      const res = await ensureCore().call("status", params.id ? { id: params.id } : {});
      return text(JSON.stringify(res, null, 2));
    },
  });

  pi.registerTool({
    name: "agent_stop",
    label: "Agent stop",
    description: "Stop a running agent by id.",
    parameters: Type.Object({ id: Type.String() }),
    async execute(_toolCallId: string, params: Json) {
      const res = await ensureCore().call("stop", { id: params.id });
      return text(`Stopping agent ${res.id}.`);
    },
  });

  const runWorkflow = async (
    c: Core,
    params: { name?: string; inputs?: Json; resume?: string; background?: boolean },
    signal: AbortSignal | undefined,
    onUpdate: Json,
  ) => {
    const started = await c.call("run_workflow", { name: params.name, inputs: params.inputs, resume: params.resume });
    const run: string = started.runId;
    if (params.background) {
      c.detachRun(run);
      return text(`Started workflow ${started.workflow} as ${run} in the background. Its result will arrive as a message; do not poll for it.`, { run });
    }
    const onAbort = () => void c.call("workflow_stop", { runId: run }).catch(() => {});
    signal?.addEventListener("abort", onAbort, { once: true });
    const done = new Set<string>();
    try {
      const ev = await c.waitRun(run, (p) => {
        if (p.status === "ok" || p.status === "failed" || p.status === "skipped" || p.status === "reused") done.add(p.step);
        const label = p.status === "iteration" ? `${p.step} iteration ${p.iteration}` : `${p.step} ${p.status}`;
        onUpdate?.(text(`workflow ${started.workflow} · ${done.size} step(s) finished · ${label} · $${Number(p.cost ?? 0).toFixed(4)}`, { run }));
      });
      return { ...text(runResultText(ev), { run, status: ev.status }), isError: ev.status !== "done" };
    } finally {
      signal?.removeEventListener("abort", onAbort);
    }
  };

  pi.registerTool({
    name: "workflow",
    label: "Workflow",
    description:
      "Run a named multi-step workflow (YAML) in the pi-agents core. All intermediate agent reports and command output stay out of your context; " +
      "only the workflow's final output comes back. See 'Available workflows' in the system prompt for names and inputs. " +
      "background: true returns immediately and the result arrives as a message. resume: <run id> continues a failed or stopped run, reusing finished steps.",
    promptSnippet: "workflow: run a named multi-step workflow; only its final output enters your context.",
    parameters: Type.Object({
      name: Type.Optional(Type.String({ description: "Workflow name (optional with resume)" })),
      inputs: Type.Optional(Type.Record(Type.String(), Type.Any(), { description: "Workflow inputs by name" })),
      background: Type.Optional(Type.Boolean({ description: "Return at once; result arrives as a message" })),
      resume: Type.Optional(Type.String({ description: "Run id to resume" })),
    }),
    async execute(_toolCallId: string, params: Json, signal: AbortSignal | undefined, onUpdate: Json) {
      return runWorkflow(ensureCore(), params, signal, onUpdate);
    },
  });

  pi.registerTool({
    name: "code",
    label: "Code",
    description:
      "Run a short JavaScript program in a sandbox inside the project and get back only what it prints or returns. " +
      "Use it instead of many read/grep calls when you need an aggregate (counts, lists, a summary table) rather than the raw text, " +
      "or to fan out several subagents and combine their reports. Host functions (synchronous): " +
      "read(path, {offset, limit}) → string; ls(path) → [{name, dir, size}]; glob(pattern, {path, max}) → [path]; " +
      "grep(regex | /re/i, {path, glob, max}) → [{file, line, text}] (respects .gitignore); " +
      "agent(prompt, {type, model, description}) → {ok, text, cost}; agents([{prompt, type}, ...]) → same, in parallel; " +
      "workflow(name, inputs) → {runId, status, output, cost}; " +
      "exec(cmd, {timeout}) → {code, output} (only if enabled in config); print(...). " +
      "Use `return` for structured results. Paths are relative to the project. No network, no file writes: make edits with the normal tools.",
    promptSnippet: "code: run a JS script over read/grep/glob/agents; only its printed/returned result enters your context.",
    parameters: Type.Object({
      description: Type.String({ description: "Short (3-6 word) summary of what the script does" }),
      script: Type.String({ description: "JavaScript body; may use return and await" }),
      timeout_ms: Type.Optional(Type.Number({ description: "Execution time limit, default 60000 (waiting on agents does not count)" })),
      cwd: Type.Optional(Type.String({ description: "Working directory inside the project" })),
    }),
    async execute(_toolCallId: string, params: Json, signal: AbortSignal | undefined, onUpdate: Json) {
      const c = ensureCore();
      const runId = `code-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
      const onAbort = () => void c.call("code_stop", { runId }).catch(() => {});
      signal?.addEventListener("abort", onAbort, { once: true });
      onUpdate?.(text(`running script: ${params.description}`));
      try {
        const r = await c.call("code_run", { script: params.script, timeoutMs: params.timeout_ms, cwd: params.cwd, runId });
        const parts: string[] = [];
        if (r.output) parts.push(r.output);
        if (r.result !== null && r.result !== undefined) {
          parts.push(typeof r.result === "string" ? r.result : JSON.stringify(r.result, null, 2));
        }
        if (r.error) parts.push(`Error: ${r.error}`);
        const st = r.stats ?? {};
        const counts = ["reads", "greps", "globs", "agents", "execs"]
          .filter((k) => st[k])
          .map((k) => `${st[k]} ${k}`)
          .join(", ");
        parts.push(`— code · ${r.elapsed_ms}ms${counts ? ` · ${counts}` : ""}${st.cost ? ` · $${Number(st.cost).toFixed(4)}` : ""}${st.truncated ? " · output truncated" : ""}`);
        return { ...text(parts.join("\n\n"), { ok: r.ok }), isError: !r.ok };
      } finally {
        signal?.removeEventListener("abort", onAbort);
      }
    },
  });

  pi.registerTool({
    name: "memory",
    label: "Memory",
    description:
      "Local project memory: past decisions, notes, finished agent reports and workflow outputs, with full-text search. " +
      "action search (query; optional kinds, limit, all_projects) → best matches with ids; list → newest entries; get (id) → one entry in full; " +
      "save (title, body; kind note|decision, default note) → stores an entry; forget (id) → deletes one. " +
      "Kinds: note, decision, agent, workflow.",
    promptSnippet: "memory: search or save local project memory (decisions, notes, earlier agent and workflow reports).",
    parameters: Type.Object({
      action: Type.String({ description: "search | list | get | save | forget" }),
      query: Type.Optional(Type.String({ description: "search: words to look for" })),
      kinds: Type.Optional(Type.Array(Type.String(), { description: "search/list: only these kinds" })),
      limit: Type.Optional(Type.Number({ description: "search/list: max results (default 10, max 50)" })),
      all_projects: Type.Optional(Type.Boolean({ description: "search/list: include other projects (trusted projects only)" })),
      id: Type.Optional(Type.Number({ description: "get/forget: entry id" })),
      title: Type.Optional(Type.String({ description: "save: one-line title" })),
      body: Type.Optional(Type.String({ description: "save: the content (what, why, what was rejected)" })),
      kind: Type.Optional(Type.String({ description: "save: note or decision" })),
    }),
    async execute(_toolCallId: string, params: Json) {
      const c = ensureCore();
      switch (params.action) {
        case "search":
        case "list": {
          const r = await c.call(`memory_${params.action}`, {
            query: params.query ?? "",
            kinds: params.kinds,
            limit: params.limit,
            allProjects: params.all_projects,
          });
          return text(r.text || "No memories found.", { count: r.hits.length });
        }
        case "get": {
          const e = await c.call("memory_get", { id: params.id });
          return text(`# ${e.title}\n${e.kind} · ${new Date(e.createdAt).toISOString().slice(0, 10)}${e.source ? ` · ${e.source}` : ""}\n\n${e.body}`);
        }
        case "save": {
          const r = await c.call("memory_save", { kind: params.kind, title: params.title ?? "", body: params.body ?? "" });
          return text(`Saved memory #${r.id}.`);
        }
        case "forget": {
          const r = await c.call("memory_forget", { id: params.id });
          return text(r.removed ? `Forgot memory #${params.id}.` : `No memory #${params.id}.`);
        }
        default:
          return { ...text(`unknown action ${params.action}`), isError: true };
      }
    },
  });

  pi.registerCommand("workflow", {
    description: "Run a workflow: /workflow <name> [key=value ...]  (or /workflow resume <run-id>)",
    handler: async (args: string, ctx: Json) => {
      try {
        const c = ensureCore();
        const { name, inputs } = parseWorkflowArgs(args);
        if (!name) return ctx.ui.notify("usage: /workflow <name> [key=value ...]; /workflows lists them", "info");
        const resumeId = name === "resume" ? (args ?? "").trim().split(/\s+/)[1] : undefined;
        const res = await runWorkflow(c, resumeId ? { resume: resumeId, background: true } : { name, inputs, background: true }, undefined, undefined);
        ctx.ui.notify(res.content[0].text, "info");
      } catch (err: Json) {
        ctx.ui.notify(err?.message ?? String(err), "error");
      }
    },
  });

  pi.registerCommand("workflows", {
    description: "List workflows and this session's recent workflow runs",
    handler: async (_args: string, ctx: Json) => {
      try {
        const c = ensureCore();
        const list = await c.call("list_workflows", {});
        const runs: Json[] = await c.call("workflow_status", {});
        const lines = (list.workflows ?? []).map((w: Json) => `${w.name.padEnd(20)} [${w.source}] ${w.description}`);
        for (const b of list.broken ?? []) lines.push(`✗ ${b.path}: ${b.error}`);
        if (runs.length) {
          lines.push("", "Recent runs:");
          for (const r of runs) lines.push(`${r.runId}  ${String(r.status).padEnd(16)} ${r.workflow}  $${Number(r.cost ?? 0).toFixed(4)}`);
        }
        ctx.ui.notify(lines.length ? lines.join("\n") : "no workflows found", "info");
      } catch (err: Json) {
        ctx.ui.notify(err?.message ?? String(err), "error");
      }
    },
  });

  pi.registerCommand("agents", {
    description: "List subagents of this session",
    handler: async (_args: string, ctx: Json) => {
      try {
        const list: Json[] = await ensureCore().call("status", {});
        const lines = list.length
          ? list.map((a) => `${a.id}  ${a.status.padEnd(7)}  ${a.agentType}  ${a.description}  $${(a.usage?.cost ?? 0).toFixed(4)}`)
          : ["no agents in this session"];
        ctx.ui.notify(lines.join("\n"), "info");
      } catch (err: Json) {
        ctx.ui.notify(err?.message ?? String(err), "error");
      }
    },
  });

  pi.registerCommand("review", {
    description: "Review the diff (or `plan <file>`) in leaf, beside pi in Rex",
    handler: async (args: string, ctx: Json) => {
      const binary = findBinary();
      if (!binary) return ctx.ui.notify(INSTALL_HINT, "error");
      const parts = (args ?? "").trim().split(/\s+/).filter(Boolean);
      const cliArgs = parts[0] === "plan" && parts[1] ? ["review", "--plan", parts[1]] : ["review", ...(parts.length ? ["--", ...parts] : [])];
      const proc = spawn(binary, cliArgs, { cwd: ctx.cwd, stdio: ["ignore", "pipe", "pipe"], env: process.env });
      let out = "";
      proc.stdout.on("data", (d) => (out += d));
      proc.stderr.on("data", (d) => (out += d));
      proc.on("close", (code) => ctx.ui.notify(out.trim() || `review exited with ${code}`, code === 0 ? "info" : "error"));
    },
  });
}

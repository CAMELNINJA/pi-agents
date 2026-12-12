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

interface Waiter {
  onProgress: (ev: Json) => void;
  resolve: (ev: DoneEvent) => void;
}

class Core {
  private proc?: ChildProcessWithoutNullStreams;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: Json) => void; reject: (e: Error) => void }>();
  private waiters = new Map<string, Waiter>();
  private finished = new Map<string, DoneEvent>();
  private background = new Set<string>();
  private stderr = "";
  agents: Json[] = [];

  constructor(
    private binary: string,
    private onBackgroundDone: (ev: DoneEvent) => void,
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
    const c = new Core(binary, deliver);
    c.start();
    try {
      const info = await c.call("init", {
        piCommand: piCommand(),
        bundledAgentsDir: BUNDLED_AGENTS,
        parentSessionId: ctx.sessionManager.getSessionId(),
        projectCwd: ctx.cwd,
        projectTrusted: !!ctx.isProjectTrusted?.(),
        parentProvider: ctx.model?.provider,
        parentModel: ctx.model?.id,
        parentThinking: pi.getThinkingLevel?.() ?? ctx.thinkingLevel,
      });
      c.agents = info.agents ?? [];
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
    return { systemPrompt: `${event.systemPrompt}\n\n${prompt}\n\nAvailable subagent_type values:\n${roster}` };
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

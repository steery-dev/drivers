// Replays recorded pi sessions through the observer, offline, to measure what it writes
// against what the session's own model wrote live.
//
//   node observer-replay.ts --model <provider>/<id> --skill <SKILL.md> --tool <describe.json> \
//     --out <dir> <session.jsonl>...
//
// Each session's branch is read entry by entry on its own clock: every turn's end and the
// run's end call the observer as pi's hooks would, and each run is awaited before the next
// entry. The session's own `sessions_describe` line fields are cut from the transcript first,
// as the observer note asks the session's model, so the observer never reads the answer.
// Steery is a local stand-in: `tools/list` answers `--tool` (the `sessions_describe` entry of
// a real `tools/list`), and each describe is checked for the rules Steery enforces in code
// (shown length, bare ids, `work` kinds), then recorded. Nothing reaches a real Steery.
// The models are pi's own: the person's settings, credentials and extensions.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { basename, join } from "node:path";
import { parseArgs } from "node:util";
import { createAgentSession, ModelRegistry, ModelRuntime, SessionManager } from "@earendil-works/pi-coding-agent";
import type { Api, Context } from "./extension/api.ts";
import { observer } from "./extension/observer.ts";
import { skillBlock } from "./extension/skill.ts";

type Entry = Record<string, any>;

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    model: { type: "string" },
    skill: { type: "string" },
    tool: { type: "string" },
    out: { type: "string", default: "replay-out" },
  },
});
if (!values.model || !values.skill || !values.tool || !positionals.length) {
  console.error("usage: node observer-replay.ts --model <provider>/<id> --skill <SKILL.md> --tool <describe.json> [--out <dir>] <session.jsonl>...");
  process.exit(64);
}
const tool = JSON.parse(readFileSync(values.tool, "utf8"));
const skill = skillBlock(values.skill);
mkdirSync(values.out!, { recursive: true });

// --- The branch as pi holds it: the path from the session's last entry back to its root.
function branchOf(file: string): Entry[] {
  const entries: Entry[] = readFileSync(file, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
  const byId = new Map(entries.filter((e) => typeof e.id === "string").map((e) => [e.id, e]));
  const leaf = [...entries].reverse().find((e) => e.type !== "session" && typeof e.id === "string");
  const path: Entry[] = [];
  for (let at: Entry | undefined = leaf; at; at = at.parentId ? byId.get(at.parentId) : undefined) path.push(at);
  return path.reverse();
}

const LINE_FIELDS = ["text", "work", "done", "next", "chapter", "outcome", "until"];
const KEPT_FIELDS = ["topic", "workstream", "abstract", "pointers", "wait", "park"];

/** The describe arguments a tool call carries, direct or through pi-mcp-adapter's `mcp` tool. */
function describeArgs(block: Entry): Entry | undefined {
  if (block?.type !== "toolCall") return undefined;
  if (typeof block.name === "string" && block.name.endsWith("sessions_describe")) return block.arguments ?? {};
  const args = block.arguments;
  if (typeof args?.tool === "string" && args.tool.endsWith("sessions_describe")) return args.args ?? {};
  return undefined;
}

/**
 * A call to Steery through pi-mcp-adapter's `mcp` tool, named as Steery's plugin names its
 * own tools (`mcp__steery__<tool>`), with its arguments; or nothing.
 */
function gateway(block: Entry): { name: string; arguments: Entry } | undefined {
  if (block?.type !== "toolCall" || (block.name !== "mcp" && block.name !== "mcp__steery")) return undefined;
  const args = block.arguments ?? {};
  const tool = typeof args.tool === "string" ? args.tool.replace(/^steery_/, "") : undefined;
  const steery =
    block.name === "mcp__steery" ||
    args.server === "steery" ||
    args.tool?.startsWith?.("steery_") ||
    tool === "sessions_describe" ||
    JSON.stringify(args).includes("steery");
  if (!steery) return undefined;
  return tool ? { name: `mcp__steery__${tool}`, arguments: args.args ?? {} } : { name: "mcp__steery__list", arguments: args };
}

/**
 * The session as the observer would have found it: its model's line fields cut from each
 * describe, a describe with nothing left dropped with its result. Returns the lines cut.
 */
function observedSession(branch: Entry[]): { branch: Entry[]; lines: { at: string; fields: Entry }[] } {
  const lines: { at: string; fields: Entry }[] = [];
  const dropped = new Set<string>();
  const renamed = new Map<string, string>();
  const out: Entry[] = [];
  for (const original of branch) {
    let entry = original;
    if (entry.type === "message" && entry.message?.role === "toolResult" && dropped.has(entry.message.toolCallId))
      continue;
    if (entry.type === "message" && entry.message?.role === "toolResult" && renamed.has(entry.message.toolCallId))
      entry = { ...entry, message: { ...entry.message, toolName: renamed.get(entry.message.toolCallId) } };
    if (entry.type === "message" && entry.message?.role === "assistant" && Array.isArray(entry.message.content))
      entry = {
        ...entry,
        message: {
          ...entry.message,
          content: entry.message.content.map((block: Entry) => {
            const steery = gateway(block);
            if (!steery) return block;
            renamed.set(block.id, steery.name);
            return { ...block, ...steery };
          }),
        },
      };
    if (entry.type !== "message" || entry.message?.role !== "assistant" || !Array.isArray(entry.message.content)) {
      out.push(entry);
      continue;
    }
    const content: Entry[] = [];
    for (const block of entry.message.content) {
      const args = describeArgs(block);
      if (!args) {
        content.push(block);
        continue;
      }
      const said = Object.fromEntries(LINE_FIELDS.filter((key) => key in args).map((key) => [key, args[key]]));
      if (Object.keys(said).length) lines.push({ at: entry.timestamp, fields: said });
      const kept = Object.fromEntries(Object.entries(args).filter(([key]) => !LINE_FIELDS.includes(key)));
      if (!KEPT_FIELDS.some((key) => key in kept)) {
        dropped.add(block.id);
        continue;
      }
      content.push(
        block.name.endsWith("sessions_describe")
          ? { ...block, arguments: kept }
          : { ...block, arguments: { ...block.arguments, args: kept } },
      );
    }
    if (content.length) out.push({ ...entry, message: { ...entry.message, content } });
  }
  return { branch: out, lines };
}

// --- Steery's stand-in.
const shown = (text: string) => text.replace(/\[([^\]]*)\]\([^)]*\)/g, "$1");
const BARE = [
  /(^|[^\w/[])#\d+\b/,
  /\b(issue|row|pr|pull request|ticket|bug|card|commit|session|run|job)\s+#?\d{2,}\b/i,
  /\b[0-9a-f]{7,40}\b/,
  /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/i,
];
/** Why Steery would refuse a describe in code, or nothing. */
function refusal(fields: Entry, works: string[]): string | undefined {
  const texts: [string, unknown, number][] = [
    ["text", fields.text, 120],
    ["outcome", fields.outcome, 120],
    ["chapter", fields.chapter, 60],
    ["next.text", fields.next?.text, 120],
    ["next.chapter", fields.next?.chapter, 60],
  ];
  for (const [name, value, most] of texts) {
    if (typeof value !== "string") continue;
    const plain = shown(value);
    if (plain.length > most) return `${name}: ${plain.length} shown characters, at most ${most}.`;
    const linkless = value.replace(/\[[^\]]*\]\([^)]*\)/g, " ");
    const hex = /\b[0-9a-f]{7,40}\b/.exec(linkless);
    if (BARE.some((rule) => rule !== BARE[2] && rule.test(linkless)) || (hex && /\d/.test(hex[0]) && /[a-f]/.test(hex[0])))
      return `${name}: a bare id that a person cannot read. Name each thing as a mention: \`[label](address)\`. Link it, or do not name it.`;
  }
  for (const work of [fields.work, fields.next?.work])
    if (work !== undefined && works.length && !works.includes(work)) return `work: ${String(work)} is not a kind of work.`;
  return undefined;
}

type Said = { at: number; fields: Entry; ok: boolean; why?: string };

async function steery(said: Said[], clock: () => number): Promise<{ url: string; close(): void }> {
  const works: string[] = tool.inputSchema?.properties?.work?.enum ?? [];
  const server = createServer((request, response) => {
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const call = JSON.parse(body);
      const answer = (result: unknown) => {
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({ jsonrpc: "2.0", id: call.id, result }));
      };
      if (call.method === "tools/list") return answer({ tools: [tool] });
      const fields = call.params?.arguments ?? {};
      const why = refusal(fields, works);
      said.push({ at: clock(), fields, ok: !why, ...(why ? { why } : {}) });
      answer(
        why
          ? { isError: true, content: [{ type: "text", text: why }] }
          : { content: [{ type: "text", text: JSON.stringify({ id: `line-${said.length}` }) }] },
      );
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return { url: `http://127.0.0.1:${(server.address() as AddressInfo).port}/mcp`, close: () => server.close() };
}

// --- The run.
const runtime = await ModelRuntime.create();
// pi's extensions (a proxy's providers among them) register their models on a session's start.
const { session: host } = await createAgentSession({ modelRuntime: runtime, sessionManager: SessionManager.inMemory() });
await (host as unknown as { bindExtensions?(bindings: object): Promise<void> }).bindExtensions?.({});
const registry = new ModelRegistry(runtime);

let pending = 0;
const realFetch = globalThis.fetch;
globalThis.fetch = async (...args: Parameters<typeof fetch>) => {
  pending++;
  try {
    const response = await realFetch(...args);
    const body = await response.text();
    return new Response(body, { status: response.status, headers: response.headers });
  } finally {
    pending--;
  }
};
/** Wait until the observer's run and what it started are over. */
async function idle(): Promise<void> {
  for (let quiet = 0; quiet < 30; ) {
    await new Promise((resolve) => setImmediate(resolve));
    quiet = pending === 0 ? quiet + 1 : 0;
  }
}

const realNow = Date.now;
for (const file of positionals) {
  const id = basename(file, ".jsonl");
  const { branch, lines } = observedSession(branchOf(file));
  let now = Date.parse(branch[0]?.timestamp ?? new Date().toISOString());
  Date.now = () => now;
  const said: Said[] = [];
  const usage: Entry[] = [];
  const prompts: { at: number; system: number; user: number; text: string; answer?: string; stop?: string; error?: string }[] = [];
  const stand = await steery(said, () => now);
  const visible: Entry[] = [];
  const sessionId = branch.find((e) => e.type === "session")?.id ?? id;
  const ctx = {
    cwd: process.cwd(),
    sessionManager: { getSessionId: () => sessionId, getBranch: () => visible.slice() },
    modelRegistry: {
      find: (provider: string, model: string) => registry.find(provider, model),
      hasConfiguredAuth: (model: any) => registry.hasConfiguredAuth(model),
      streamSimple: (model: any, context: any, options: any) => {
        const user = context.messages.map((m: Entry) => (typeof m.content === "string" ? m.content : "")).join("\n");
        const asked: (typeof prompts)[number] = { at: now, system: context.systemPrompt?.length ?? 0, user: user.length, text: user };
        prompts.push(asked);
        pending++;
        const stream = registry.streamSimple(model, context, options);
        return {
          result: () =>
            stream
              .result()
              .then((answer: Entry) => {
                asked.stop = answer.stopReason;
                asked.error = answer.errorMessage;
                asked.answer = (answer.content ?? []).map((part: Entry) => part.text ?? "").join("");
                return answer;
              })
              .finally(() => pending--),
        };
      },
    },
  } as unknown as Context;
  const pi = {
    getSettings: () => ({ steery: { observer: { model: values.model } } }),
    appendEntry: (customType: string, data: unknown) =>
      visible.push({ type: "custom", customType, data, id: `observer-${visible.length}`, timestamp: new Date(now).toISOString() }),
    appendUsage: (record: Entry) => usage.push(record),
  } as unknown as Api;
  const watcher = observer({ pi, url: stand.url, headers: () => ({}), skill: () => skill, keeps: () => true });
  watcher.restore(ctx);
  let waiting = new Set<string>();
  const started = realNow();
  for (const entry of branch) {
    visible.push(entry);
    now = Date.parse(entry.timestamp ?? "") || now;
    const message = entry.type === "message" ? entry.message : undefined;
    if (message?.role === "assistant") {
      const calls = (message.content ?? []).filter((b: Entry) => b?.type === "toolCall").map((b: Entry) => b.id);
      if (calls.length) {
        waiting = new Set(calls);
        continue;
      }
      watcher.turn(ctx);
      await idle();
      // A turn whose only calls were cut describes goes on; any other stop ends the run.
      if (message.stopReason === "toolUse") continue;
      watcher.settled(ctx);
      await idle();
    } else if (message?.role === "toolResult" && waiting.delete(message.toolCallId) && !waiting.size) {
      watcher.turn(ctx);
      await idle();
    }
  }
  stand.close();
  Date.now = realNow;
  const cost = usage.reduce((sum, one) => sum + (one.usage?.cost?.total ?? 0), 0);
  const result = {
    session: id,
    model: values.model,
    span: { from: branch[0]?.timestamp, to: branch.at(-1)?.timestamp },
    calls: usage.length,
    cost,
    seconds: Math.round((realNow() - started) / 1000),
    reference: lines,
    observer: said.map((one) => ({ ...one, at: new Date(one.at).toISOString() })),
    prompts: prompts.map((one) => ({ ...one, at: new Date(one.at).toISOString() })),
  };
  const out = join(values.out!, `${id}.${values.model!.replace(/\W+/g, "_")}.json`);
  writeFileSync(out, JSON.stringify(result, null, 1));
  const accepted = said.filter((one) => one.ok).length;
  console.log(
    `${id}: ${usage.length} calls, $${cost.toFixed(3)}, ${accepted} describes taken, ${said.length - accepted} refused, ${lines.length} reference lines -> ${out}`,
  );
}
host.dispose();
process.exit(0);

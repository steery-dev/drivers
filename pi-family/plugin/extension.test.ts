import assert from "node:assert/strict";
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const PLUGIN_DIR = dirname(fileURLToPath(import.meta.url));
const EXTENSION = join(PLUGIN_DIR, "extension");

type Handler = (event: Record<string, unknown>, ctx: FakeCtx) => unknown;
type Running = { stop(): Promise<unknown> };
type ExtensionModule = {
  default(pi: FakeApi, carried?: { ctx?: FakeCtx; kept?: unknown }): Running;
};

type FakeCtx = {
  cwd: string;
  mode: string;
  hasUI: boolean;
  ui?: {
    getEditorText?(): string;
    select?(title: string, options: string[], opts?: { signal?: AbortSignal; timeout?: number }): Promise<string | undefined>;
    confirm?(title: string, message: string, opts?: { signal?: AbortSignal; timeout?: number }): Promise<boolean>;
    input?(title: string, placeholder?: string, opts?: { signal?: AbortSignal; timeout?: number }): Promise<string | undefined>;
    editor?(title: string, prefill?: string): Promise<string | undefined>;
  };
  sessionManager: {
    getSessionId(): string;
    getSessionFile(): string | undefined;
    getEntries(): unknown[];
    getBranch(): unknown[];
  };
  model: { provider: string; id: string; api: string };
  modelRegistry: { hasConfiguredAuth(): boolean };
  isIdle(): boolean;
  hasPendingMessages(): boolean;
  getContextUsage(): { tokens: number; contextWindow: number };
  abort(): void;
  setActive(active: boolean): void;
  setIdle(idle: boolean): void;
  setPending(pending: boolean): void;
  staleCalls(): string[];
};

// A lead inherited from the shell (tests run inside a Steery session) would make every
// conversation here a sub-agent's: each copy reads it once per process.
delete process.env.STEERY_LEAD;

type FakeApi = {
  on(event: string, handler: Handler): void;
  emit(event: string, payload: Record<string, unknown>, ctx: FakeCtx): Promise<unknown[]>;
  getAllTools(): unknown[];
  sendUserMessage(content: unknown, options?: { deliverAs: string }): void;
  getThinkingLevel(): string;
  getFlag(): undefined;
  registerMcpServer(): void;
  unregisterMcpServer(): void;
  appendEntry(): void;
};

function makeCtx(sessionId: string, opts: { idle?: boolean; pending?: boolean } = {}): FakeCtx {
  let active = true;
  let idle = opts.idle ?? false;
  let pending = opts.pending ?? false;
  const stale: string[] = [];

  const assertActive = (method: string) => {
    if (!active) {
      stale.push(method);
      throw new Error(
        `This extension ctx is stale after session replacement or reload (${method}).`,
      );
    }
  };

  return {
    cwd: "/tmp",
    mode: "print",
    hasUI: false,
    sessionManager: {
      getSessionId: () => sessionId,
      getSessionFile: () => undefined,
      getEntries: () => [],
      getBranch: () => [],
    },
    model: { provider: "anthropic", id: "claude-sonnet-4-5", api: "anthropic-messages" },
    modelRegistry: { hasConfiguredAuth: () => true },
    isIdle() {
      assertActive("isIdle");
      return idle;
    },
    hasPendingMessages() {
      assertActive("hasPendingMessages");
      return pending;
    },
    getContextUsage() {
      assertActive("getContextUsage");
      return { tokens: 1000, contextWindow: 200_000 };
    },
    abort() {
      assertActive("abort");
    },
    setActive(next: boolean) {
      active = next;
    },
    setIdle(next: boolean) {
      idle = next;
    },
    setPending(next: boolean) {
      pending = next;
    },
    staleCalls() {
      return [...stale];
    },
  };
}

function makeApi(): FakeApi {
  const handlers = new Map<string, Handler[]>();
  return {
    on(event, handler) {
      const list = handlers.get(event) ?? [];
      list.push(handler);
      handlers.set(event, list);
    },
    async emit(event, payload, ctx) {
      const results: unknown[] = [];
      for (const handler of handlers.get(event) ?? []) {
        results.push(await handler(payload, ctx));
      }
      return results;
    },
    getAllTools: () => [],
    sendUserMessage: () => {},
    getThinkingLevel: () => "medium",
    getFlag: () => undefined,
    registerMcpServer: () => {},
    unregisterMcpServer: () => {},
    appendEntry: () => {},
  };
}

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  readyState = 0;
  sent: Record<string, unknown>[] = [];
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  onclose?: (event: { code: number }) => void;
  onerror?: () => void;

  constructor(_url: string) {
    FakeWebSocket.instances.push(this);
  }

  open() {
    this.readyState = 1;
    this.onopen?.();
  }

  receive(frame: Record<string, unknown>) {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  send(raw: string) {
    this.sent.push(JSON.parse(raw) as Record<string, unknown>);
  }

  close(code = 1000) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code });
  }
}

async function loadExtension(
  harness: "pi" | "omp",
  given: { mcp?: Record<string, unknown>; skill?: string } = {},
): Promise<{ mod: ExtensionModule; cleanup: () => void }> {
  const dir = mkdtempSync(join(tmpdir(), `steery-ext-${harness}-`));
  cpSync(EXTENSION, dir, { recursive: true });
  const config = join(dir, "config.ts");
  const rendered = readFileSync(config, "utf8")
    .replaceAll("__STEERY_HARNESS__", harness)
    .replaceAll("__STEERY_SKILL__", given.skill ?? "")
    .replaceAll("__STEERY_WORDS__", "yes")
    .replaceAll("__STEERY_DOOR__", "ws://127.0.0.1:1/door")
    .replaceAll("__STEERY_MCP__", JSON.stringify(given.mcp ?? {}).replaceAll("\\", "\\\\").replaceAll('"', '\\"'));
  writeFileSync(config, rendered, "utf8");
  const file = join(dir, "index.ts");
  const mod = (await import(pathToFileURL(file).href)) as ExtensionModule;
  return {
    mod,
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

function withFakeWebSocket<T>(fn: () => Promise<T>): Promise<T> {
  const orig = globalThis.WebSocket;
  FakeWebSocket.instances = [];
  (globalThis as unknown as { WebSocket: unknown }).WebSocket = FakeWebSocket;
  return fn().finally(() => {
    for (const ws of FakeWebSocket.instances) ws.close();
    FakeWebSocket.instances = [];
    (globalThis as unknown as { WebSocket: unknown }).WebSocket = orig;
  });
}

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

test("piCompacted timer stops on session_shutdown and does not crash on stale ctx", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-compact-shutdown", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("session_before_compact", { reason: "manual" }, ctx);
      await pi.emit("session_compact", { reason: "manual" }, ctx);

      // Shut down the session, then mark ctx stale as pi tears down the replaced runner.
      await pi.emit("session_shutdown", { reason: "exit" }, ctx);
      ctx.setActive(false);

      await delay(50);
      assert.deepEqual(ctx.staleCalls(), []);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("piCompacted timer does not call isIdle if ctx goes stale mid-shutdown", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-compact-mid-shutdown", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("session_before_compact", { reason: "manual" }, ctx);
      await pi.emit("session_compact", { reason: "manual" }, ctx);

      const shutdown = pi.emit("session_shutdown", { reason: "exit" }, ctx);
      ctx.setActive(false);
      await shutdown;

      await delay(50);
      assert.equal(ctx.staleCalls().includes("isIdle"), false);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("pi reload shutdown stops compaction and deliver polling timers before ctx retires", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-reload-stop", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("session_before_compact", { reason: "manual" }, ctx);
      await pi.emit("session_compact", { reason: "manual" }, ctx);

      await pi.emit("session_shutdown", { reason: "reload" }, ctx);
      ctx.setActive(false);

      await delay(50);
      assert.deepEqual(ctx.staleCalls(), []);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("sendState timer survives stale ctx inside dropping and strand", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-state-stale", { idle: true, pending: false });
      ctx.mode = "rpc";
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // Start preparing a turn so dropping(ctx) calls ctx.isIdle() on the next stateTimer tick.
      const beforeStart = pi.emit("before_agent_start", { prompt: "hi", systemPrompt: "sys" }, ctx);
      await delay(5);
      // Mark ctx stale before the throttled stateTimer fires sendState().
      ctx.setActive(false);
      await delay(50);
      await beforeStart;
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("piCompacted does not spin or crash when session_compact fires without prior session_before_compact", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-compact-nogate", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      // No session_before_compact before session_compact: compacting gate is undefined.
      await pi.emit("session_compact", { reason: "manual" }, ctx);
      await pi.emit("session_shutdown", { reason: "exit" }, ctx);
      ctx.setActive(false);

      await delay(50);
      assert.deepEqual(ctx.staleCalls(), []);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("piCompacted timer survives ctx becoming stale before session_shutdown arrives", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-compact-stale-early", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("session_before_compact", { reason: "manual" }, ctx);
      await pi.emit("session_compact", { reason: "manual" }, ctx);

      // Mark ctx stale before shutdown (e.g. pi replaced the runner before teardown completed).
      ctx.setActive(false);
      await delay(50);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("piCompacted still resolves manual compaction when ctx becomes idle normally", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-compact-normal", { idle: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      await pi.emit("session_before_compact", { reason: "manual" }, ctx);
      await pi.emit("session_compact", { reason: "manual" }, ctx);

      await delay(15);
      ctx.setIdle(true);
      await delay(60);

      const states = ws.sent
        .filter((f) => f.t === "state")
        .map((f) => (f.state as Record<string, unknown>).compacting);
      assert.equal(states.at(-1), false);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("deliver look timer and sendState stop cleanly when session replaces or ctx goes stale", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      const pi = makeApi();
      const ctx = makeCtx("pi-deliver-stale", { idle: true, pending: false });
      ctx.mode = "rpc";
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // Ask to deliver words while idle; sendUserMessage does not flip isIdle, so look() polls.
      ws.receive({ t: "ask", id: "say-1", op: "say", words: "hello", mode: "steer", idle: false });
      await delay(5);

      // Mark ctx stale while look() and stateTimer are pending, then shut down.
      ctx.setActive(false);
      await delay(50);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("omp session_switch stops polling timers bound to the previous session ctx", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      const pi = makeApi();
      const ctx1 = makeCtx("omp-session-1", { idle: true, pending: false });
      ctx1.mode = "rpc";
      const ctx2 = makeCtx("omp-session-2", { idle: true, pending: false });
      ctx2.mode = "rpc";
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx1);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      ws.receive({ t: "ask", id: "say-omp-1", op: "say", words: "hello", mode: "steer", idle: false });
      await delay(5);

      // Switch to a new session and retire ctx1.
      await pi.emit("session_switch", { reason: "new" }, ctx2);
      ctx1.setActive(false);
      await delay(50);

      assert.deepEqual(ctx1.staleCalls(), []);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("pi Steery-started RPC relays ctx.ui dialogs over the door with cancel, reconnect, and passthrough guards", async () => {
  const prevStarted = process.env.STEERY_STARTED;
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    try {
      // 1. Steery-started headless RPC run relays select, confirm, input, editor, abort, and reconnect.
      process.env.STEERY_STARTED = "test-turn";
      const pi = makeApi();
      const ctx = makeCtx("pi-dialog-relay", { idle: false, pending: false });
      ctx.mode = "rpc";
      ctx.hasUI = true;
      let fallbackCalls = 0;
      const origSelect = async () => {
        fallbackCalls += 1;
        return "fallback";
      };
      ctx.ui = {
        getEditorText: () => "",
        select: origSelect,
        confirm: async () => {
          fallbackCalls += 1;
          return false;
        },
        input: async () => {
          fallbackCalls += 1;
          return "fallback-input";
        },
        editor: async () => {
          fallbackCalls += 1;
          return "fallback-editor";
        },
      };

      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws1 = FakeWebSocket.instances.at(-1);
      assert.ok(ws1);
      ws1.open();
      ws1.receive({ t: "welcome", door: 1, dialog: true });

      // Select dialog
      const selectP = ctx.ui.select!("Pick DB", ["SQLite", "Postgres"], { timeout: 60_000 });
      await delay(5);
      const selectFrame = ws1.sent.find((f) => f.t === "dialog");
      assert.ok(selectFrame);
      assert.deepEqual(selectFrame.prompt, {
        kind: "select",
        title: "Pick DB",
        options: ["SQLite", "Postgres"],
      });
      assert.equal(selectFrame.timeout_ms, 60_000);
      ws1.receive({
        t: "dialog",
        id: selectFrame.id,
        reply: { outcome: "value", value: "Postgres" },
      });
      assert.equal(await selectP, "Postgres");

      // Confirm dialog
      const confirmP = ctx.ui.confirm!("Deploy?", "Ship to prod");
      await delay(5);
      const confirmFrame = ws1.sent.filter((f) => f.t === "dialog").at(-1);
      assert.ok(confirmFrame);
      assert.deepEqual(confirmFrame.prompt, {
        kind: "confirm",
        title: "Deploy?",
        message: "Ship to prod",
      });
      ws1.receive({
        t: "dialog",
        id: confirmFrame.id,
        reply: { outcome: "confirmed", confirmed: true },
      });
      assert.equal(await confirmP, true);

      // Input and editor dialogs
      const inputP = ctx.ui.input!("Service name", "billing-api");
      await delay(5);
      const inputFrame = ws1.sent.filter((f) => f.t === "dialog").at(-1);
      assert.ok(inputFrame);
      ws1.receive({ t: "dialog", id: inputFrame.id, reply: { outcome: "value", value: "edge-api" } });
      assert.equal(await inputP, "edge-api");

      const editorP = ctx.ui.editor!("Notes", "draft");
      await delay(5);
      const editorFrame = ws1.sent.filter((f) => f.t === "dialog").at(-1);
      assert.ok(editorFrame);
      ws1.receive({ t: "dialog", id: editorFrame.id, reply: { outcome: "value", value: "final" } });
      assert.equal(await editorP, "final");

      // AbortSignal cancels in-flight dialog and sends dialog_cancel
      const ac = new AbortController();
      const abortP = ctx.ui.select!("Cancelled choice", ["A", "B"], { signal: ac.signal });
      await delay(5);
      const abortFrame = ws1.sent.filter((f) => f.t === "dialog").at(-1);
      assert.ok(abortFrame);
      ac.abort();
      assert.equal(await abortP, undefined);
      const cancelFrame = ws1.sent.find((f) => f.t === "dialog_cancel" && f.id === abortFrame.id);
      assert.ok(cancelFrame);

      // Door drop + reconnect re-sends active dialog with the same id and settles on new socket
      const reconnectP = ctx.ui.input!("Survives drop", "hint");
      await delay(5);
      const reconnectFrame = ws1.sent.filter((f) => f.t === "dialog").at(-1);
      assert.ok(reconnectFrame);
      ws1.onclose?.({ code: 1006 });
      await delay(300);
      const ws2 = FakeWebSocket.instances.at(-1);
      assert.ok(ws2 && ws2 !== ws1);
      ws2.open();
      ws2.receive({ t: "welcome", door: 1, dialog: true });
      await delay(5);
      const resent = ws2.sent.find((f) => f.t === "dialog" && f.id === reconnectFrame.id);
      assert.ok(resent, "in-flight dialog must be re-sent with the same id after reconnect");
      ws2.receive({ t: "dialog", id: reconnectFrame.id, reply: { outcome: "value", value: "after-reconnect" } });
      assert.equal(await reconnectP, "after-reconnect");
      assert.equal(fallbackCalls, 0);

      // Stop restores original ctx.ui methods
      await running.stop();
      assert.equal(ctx.ui.select, origSelect);

      // 2. Without STEERY_STARTED, ctx.ui passes straight through to the original RPC implementation.
      delete process.env.STEERY_STARTED;
      const pi2 = makeApi();
      const ctx2 = makeCtx("pi-external-rpc", { idle: false, pending: false });
      ctx2.mode = "rpc";
      ctx2.hasUI = true;
      ctx2.ui = { select: origSelect };
      const running2 = mod.default(pi2);
      await pi2.emit("session_start", { reason: "startup" }, ctx2);
      assert.equal(await ctx2.ui.select!("External", ["X"]), "fallback");
      assert.equal(fallbackCalls, 1);
      await running2.stop();
    } finally {
      if (prevStarted === undefined) delete process.env.STEERY_STARTED;
      else process.env.STEERY_STARTED = prevStarted;
      cleanup();
    }
  });
});

test("observed reads thinking, leaves Steery's own calls out but offers their addresses, and keeps words over tool output", async () => {
  const { observed } = (await import(pathToFileURL(join(EXTENSION, "observed.ts")).href)) as {
    observed(
      branch: unknown[],
      after: string | undefined,
    ): { text: string; last?: string; asked?: string; links: string[] };
  };
  const session = "steery://session/0198?workspace=01";
  const branch = [
    { type: "message", id: "u1", message: { role: "user", content: "Why do jobs vanish?" } },
    {
      type: "message",
      id: "a1",
      message: {
        role: "assistant",
        content: [
          { type: "thinking", thinking: "The retry count looks off by one." },
          { type: "toolCall", id: "c1", name: "mcp__steery__sessions_describe", arguments: { topic: "Jobs" } },
          { type: "toolCall", id: "c2", name: "bash", arguments: { command: "gh pr view 12" } },
        ],
      },
    },
    { type: "message", id: "r1", message: { role: "toolResult", toolCallId: "c1", toolName: "mcp__steery__sessions_describe", content: [{ type: "text", text: `{"near": "[the queue session](${session})"}` }] } },
    { type: "message", id: "r2", message: { role: "toolResult", toolCallId: "c2", toolName: "bash", content: [{ type: "text", text: `${"x".repeat(2000)} https://github.com/acme/api/pull/12 https://registry.npmjs.org/left-pad 3 passed` }] } },
  ];
  const seen = observed(branch, "u1");
  assert.equal(seen.asked, "Why do jobs vanish?");
  assert.match(seen.text, /^THINK: The retry count looks off by one\.$/m);
  assert.doesNotMatch(seen.text, /sessions_describe|near/);
  // A result keeps its end, where a command says how it went.
  assert.match(seen.text, /RESULT bash: x+ … .*3 passed$/m);
  assert.deepEqual(seen.links, [`[the queue session](${session})`, "https://github.com/acme/api/pull/12"]);
  assert.equal(seen.last, "r2");

  // A long window keeps the agent's words and drops the oldest tool output first.
  const long = [
    ...branch,
    ...Array.from({ length: 200 }, (_, at) => ({
      type: "message",
      id: `t${at}`,
      message: { role: "toolResult", toolCallId: `c${at + 3}`, toolName: "read", content: [{ type: "text", text: "y".repeat(400) }] },
    })),
    { type: "message", id: "a2", message: { role: "assistant", content: [{ type: "text", text: "The retry count is off by one." }] } },
  ];
  const trimmed = observed(long, undefined);
  assert.ok(trimmed.text.length <= 24_000);
  assert.match(trimmed.text, /^PERSON: Why do jobs vanish\?\n\[Entries left out\.\]/);
  assert.match(trimmed.text, /THINK: The retry count looks off by one\./);
  assert.match(trimmed.text, /AGENT: The retry count is off by one\.$/);
  assert.equal(trimmed.asked, undefined);
});

/** Wait until `done` holds, for at most 2 s. */
async function until(done: () => boolean): Promise<void> {
  for (let waited = 0; !done() && waited < 2000; waited += 10) await delay(10);
}

test("pi observer writes a turn's lines through Steery's MCP entry, not the session's model", async () => {
  // Steery's MCP entry: answers tools/list with the kinds of work and the rule for a line,
  // refuses a line over 120 characters, and records each describe it takes.
  const described: { headers: Record<string, unknown>; fields: Record<string, unknown> }[] = [];
  const refused: string[] = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => {
      const call = JSON.parse(body) as { method: string; params: { name?: string; arguments?: Record<string, unknown> } };
      const text = String(call.params.arguments?.text ?? "");
      if (call.method === "tools/call" && text.length > 120) {
        refused.push(text);
        res.statusCode = 400;
        res.end(JSON.stringify({ error: "invalid", why: `a line reads ${text.length} characters, at most 120` }));
        return;
      }
      const properties = { work: { enum: ["read-code", "fix-bug"] }, text: { description: "At most 120 characters." } };
      const result =
        call.method === "tools/list"
          ? { tools: [{ name: "sessions_describe", inputSchema: { properties } }] }
          : (described.push({ headers: req.headers, fields: call.params.arguments ?? {} }), { content: [{ type: "text", text: "{}" }] });
      res.setHeader("content-type", "text/event-stream");
      res.end(`data: ${JSON.stringify({ jsonrpc: "2.0", id: 1, result })}\n\n`);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}/mcp`;
  const skillDir = mkdtempSync(join(tmpdir(), "steery-skill-"));
  const skill = join(skillDir, "SKILL.md");
  writeFileSync(skill, "---\nname: steery\n---\nKeep the record.\n");
  try {
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi", { mcp: { url, type: "http" }, skill });
      try {
        const pi = makeApi() as FakeApi & { getSettings(): unknown; appendUsage(): void };
        const branch: Record<string, unknown>[] = [];
        pi.getSettings = () => ({ steery: { observer: { model: "fake/observer" } } });
        pi.appendUsage = () => {};
        pi.appendEntry = ((customType: string, data: unknown) => {
          branch.push({ type: "custom", customType, data, id: `mark-${branch.length}` });
        }) as FakeApi["appendEntry"];
        // The observer's model: the first answer opens a line. At the run's end, the second
        // answer concludes nothing, the third concludes in too many words, and the fourth,
        // told Steery's refusal, in few enough.
        const answers = [
          { open: { text: "Reading the retry code in queue.ts.", work: "read-code", chapter: "Map the retry queue" } },
          {},
          { conclude: { text: `The retry queue drops jobs after 3 tries.${" More.".repeat(20)}` } },
          { conclude: { text: "The retry queue drops jobs after 3 tries." } },
        ];
        const asked: string[] = [];
        const systems: string[] = [];
        const told: string[] = [];
        let calls = 0;
        let failing = false;
        const ctx = makeCtx("pi-observer");
        ctx.mode = "rpc";
        ctx.sessionManager.getBranch = () => branch;
        const fake = { provider: "fake", id: "observer" };
        Object.assign(ctx.modelRegistry, {
          find: () => fake,
          streamSimple: (
            _model: unknown,
            context: { systemPrompt: string; messages: { role: string; content: string; usage?: unknown }[] },
          ) => ({
            result: async () => {
              calls++;
              // As a provider whose safeguards refuse the conversation.
              if (failing) return { content: [], stopReason: "error", errorMessage: "Cyber safeguards flagged this message." };
              // As a provider does: an answer of the model goes back with its usage, or the call fails.
              if (context.messages.some((one) => one.role === "assistant" && !one.usage)) {
                return { content: [], stopReason: "error", errorMessage: "Cannot read properties of undefined" };
              }
              asked.push(context.messages[0].content);
              if (context.messages.length > 1) told.push(String(context.messages.at(-1)?.content));
              systems.push(context.systemPrompt);
              const next = answers.shift();
              const text = JSON.stringify(next ?? {});
              return { role: "assistant", content: [{ type: "text", text }], stopReason: "stop", usage: { totalTokens: 1 } };
            },
          }),
        });
        const running = mod.default(pi);
        await pi.emit("session_start", { reason: "startup" }, ctx);

        // The session's own model reads that the observer keeps its lines.
        const [prepared] = (await pi.emit("before_agent_start", { prompt: "Why do jobs vanish?", systemPrompt: "sys" }, ctx)) as {
          systemPrompt?: string;
        }[];
        assert.match(prepared?.systemPrompt ?? "", /<steery-observer>/);

        branch.push({ type: "message", id: "u1", message: { role: "user", content: "Why do jobs vanish?" } });
        branch.push({
          type: "message",
          id: "a1",
          message: { role: "assistant", content: [{ type: "toolCall", name: "read", arguments: { path: "queue.ts" } }] },
        });
        await pi.emit("turn_end", { turnIndex: 0 }, ctx);
        await until(() => described.length === 1);
        assert.deepEqual(described.map((one) => one.fields), [
          { text: "Reading the retry code in queue.ts.", work: "read-code", chapter: "Map the retry queue" },
        ]);
        assert.equal(described[0].headers["steery-external-id"], "pi-observer");
        assert.match(asked[0], /PERSON: Why do jobs vanish\?/);
        assert.match(systems[0], /Steery holds each text to this:\nAt most 120 characters\./);

        branch.push({ type: "message", id: "a2", message: { role: "assistant", content: [{ type: "text", text: "Jobs drop after 3 tries." }] } });
        await pi.emit("agent_settled", { aborted: false }, ctx);
        await until(() => described.length === 2);
        assert.equal(refused.length, 1);
        assert.match(told[0], /Trigger "end" concludes the line in hand/);
        assert.match(told[1], /Steery refused that describe: .*at most 120/);
        assert.deepEqual(described[1]?.fields, { text: "The retry queue drops jobs after 3 tries.", done: true });
        // The second run reads only what came after the line opened.
        assert.doesNotMatch(asked[1], /PERSON:/);
        assert.match(asked[1], /AGENT: Jobs drop after 3 tries\./);

        // The next run reads the chapter's concluded lines and the agent's thinking.
        branch.push({ type: "message", id: "u2", message: { role: "user", content: "And the dead letters?" } });
        branch.push({
          type: "message",
          id: "a3",
          message: {
            role: "assistant",
            content: [
              { type: "thinking", thinking: "The dead letter table never gets read back." },
              { type: "toolCall", name: "read", arguments: { path: "dead.ts" } },
            ],
          },
        });
        const runs = asked.length;
        await pi.emit("turn_end", { turnIndex: 1 }, ctx);
        await until(() => asked.length === runs + 1);
        assert.match(asked[runs], /Lines the chapter in hand concluded:\n- The retry queue drops jobs after 3 tries\./);
        assert.match(asked[runs], /THINK: The dead letter table never gets read back\./);

        // A model that keeps failing gives the timeline back to the session's model.
        failing = true;
        const before = calls;
        await pi.emit("agent_settled", { aborted: false }, ctx);
        await until(() => calls === before + 1);
        await pi.emit("agent_settled", { aborted: false }, ctx);
        await until(() => calls === before + 2);
        await pi.emit("agent_settled", { aborted: false }, ctx);
        await until(() => calls === before + 3);
        const [unobserved] = (await pi.emit("before_agent_start", { prompt: "Go on.", systemPrompt: "sys" }, ctx)) as {
          systemPrompt?: string;
        }[];
        assert.doesNotMatch(unobserved?.systemPrompt ?? "", /<steery-observer>/);
        await pi.emit("agent_settled", { aborted: false }, ctx);
        await delay(50);
        assert.equal(calls, before + 3);

        await pi.emit("session_shutdown", { reason: "exit" }, ctx);
        await running.stop();
      } finally {
        cleanup();
      }
    });
  } finally {
    rmSync(skillDir, { recursive: true, force: true });
    await new Promise((resolve) => server.close(resolve));
  }
});

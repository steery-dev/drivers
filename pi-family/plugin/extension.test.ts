import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const PLUGIN_DIR = dirname(fileURLToPath(import.meta.url));
const SOURCE = readFileSync(join(PLUGIN_DIR, "extension.ts"), "utf8");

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

async function loadExtension(harness: "pi" | "omp"): Promise<{ mod: ExtensionModule; cleanup: () => void }> {
  const dir = mkdtempSync(join(tmpdir(), `steery-ext-${harness}-`));
  const file = join(dir, `${harness}.ts`);
  const rendered = SOURCE.replaceAll("__STEERY_HARNESS__", harness)
    .replaceAll("__STEERY_SKILL__", "")
    .replaceAll("__STEERY_WORDS__", "yes")
    .replaceAll("__STEERY_DOOR__", "ws://127.0.0.1:1/door")
    .replaceAll("__STEERY_MCP__", "{}");
  writeFileSync(file, rendered, "utf8");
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

test("omp session.compacting fetches PreCompact keep-brief and preserves it across mid-turn compaction without shifting provider blocks", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      const pi = makeApi();
      const ctx = makeCtx("omp-precompact-1", { idle: false, pending: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // Start a turn so turning === true.
      await pi.emit("agent_start", {}, ctx);

      // Emit session.compacting; respond to the PreCompact moment over the door.
      const compactingP = pi.emit("session.compacting", {}, ctx);
      await delay(5);
      const momentFrame = ws.sent.find((f) => f.t === "moment" && f.event === "PreCompact");
      assert.ok(momentFrame, "omp session.compacting must send PreCompact moment");
      ws.receive({
        t: "answer",
        id: momentFrame.id,
        ok: { say: "Keep rule: never push to main; rejected card: skip prod restart" },
      });
      const compactingResults = await compactingP;
      const hookOut = compactingResults.find((r) => r && typeof r === "object") as
        | { context?: string[] }
        | undefined;
      assert.ok(hookOut?.context?.length === 1);
      assert.match(hookOut.context[0], /Keep rule: never push to main/);

      // Mid-turn compaction finishes; context hook attaches pinned brief to plain compactionSummary.
      await pi.emit("session_compact", { compactionEntry: { type: "compaction", details: {} } }, ctx);
      const [ctxOut] = (await pi.emit(
        "context",
        {
          messages: [
            { role: "compactionSummary", summary: "Earlier work summary", timestamp: 1234 },
            { role: "user", content: [{ type: "text", text: "continue" }], timestamp: 1235 },
          ],
        },
        ctx,
      )) as [{ messages?: Array<{ role: string; summary?: string }> } | undefined];
      assert.ok(ctxOut?.messages);
      const summaryMsg = ctxOut.messages.find((m) => m.role === "compactionSummary");
      assert.ok(summaryMsg?.summary?.includes("Earlier work summary"));
      assert.ok(summaryMsg?.summary?.includes("Keep rule: never push to main"));

      // Provider-owned compaction block stays untouched (returns undefined).
      const [providerOut] = await pi.emit(
        "context",
        {
          messages: [
            {
              role: "compactionSummary",
              summary: "Provider summary",
              providerPayload: { opaque: true },
              timestamp: 1234,
            },
          ],
        },
        ctx,
      );
      assert.equal(providerOut, undefined);

      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("omp session.compacting fails open when door is disconnected", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      const pi = makeApi();
      const ctx = makeCtx("omp-precompact-down", { idle: false, pending: false });
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      // Do not open or welcome WebSocket; session.compacting must time out cleanly and return undefined.
      const results = await pi.emit("session.compacting", {}, ctx);
      assert.deepEqual(results, [undefined]);
      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("session_before_compact strips stale steery-pinned block from previousSummary before chaining", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      const pi = makeApi();
      const ctx = makeCtx("omp-strip-pinned", { idle: true, pending: false });
      (ctx as unknown as { compact?: (opts: { customInstructions?: string }) => void }).compact = (opts) => {
        void opts;
      };
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // Trigger Steery's own compaction via door `ask` (`op: "compact"`) with pinned block.
      ctx.sessionManager.getBranch = () => [
        { type: "message", id: "e1", timestamp: "2026-12-20T00:00:01.000Z", message: { role: "user", content: "old ".repeat(200) } },
        { type: "message", id: "e2", timestamp: "2026-12-20T00:00:02.000Z", message: { role: "assistant", content: "old reply ".repeat(200) } },
        { type: "message", id: "e3", timestamp: "2026-12-20T00:00:06.000Z", message: { role: "user", content: "recent" } },
      ];
      let capturedInstructions: string | undefined;
      let compactionResult: { compaction?: { summary: string } } | undefined;
      (ctx as unknown as { compact?: (marker?: string) => Promise<void> }).compact = async (marker) => {
        capturedInstructions = marker;
        const [res] = (await pi.emit(
          "session_before_compact",
          {
            customInstructions: marker,
            preparation: {
              previousSummary:
                "Older recap\n\n<!-- steery-pinned:start -->\nStale pin\n<!-- steery-pinned:end -->\n\nTrailing note",
              tokensBefore: 50_000,
            },
            branchEntries: [],
          },
          ctx,
        )) as [{ compaction?: { summary: string } } | undefined];
        compactionResult = res;
      };
      ws.receive({
        t: "ask",
        id: "cmp-1",
        op: "compact",
        before: Date.parse("2026-12-20T00:00:05.000Z"),
        summary: "<!-- steery-pinned:start -->\nFresh pin\n<!-- steery-pinned:end -->\n\nNew summary body",
        least: 0,
      });
      await delay(20);
      assert.ok(capturedInstructions, "own compaction must request ctx.compact");
      assert.ok(compactionResult?.compaction);
      assert.ok(compactionResult.compaction.summary.includes("Older recap"));
      assert.ok(compactionResult.compaction.summary.includes("Trailing note"));
      assert.ok(compactionResult.compaction.summary.includes("Fresh pin"));
      assert.equal(compactionResult.compaction.summary.includes("Stale pin"), false);
      assert.equal(compactionResult.compaction.summary.split("<!-- steery-pinned:start -->").length - 1, 1);

      await running.stop();
    } finally {
      cleanup();
    }
  });
});

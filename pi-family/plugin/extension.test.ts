import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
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
  url: string;
  options?: { headers?: Record<string, string> };
  readyState = 0;
  sent: Record<string, unknown>[] = [];
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  onclose?: (event: { code: number }) => void;
  onerror?: () => void;

  constructor(url: string, options?: { headers?: Record<string, string> }) {
    this.url = url;
    this.options = options;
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
  opts: { skill?: string; door?: string } = {},
): Promise<{ mod: ExtensionModule; cleanup: () => void }> {
  const dir = mkdtempSync(join(tmpdir(), `steery-ext-${harness}-`));
  const file = join(dir, `${harness}.ts`);
  const rendered = SOURCE.replaceAll("__STEERY_HARNESS__", harness)
    .replaceAll("__STEERY_SKILL__", opts.skill ?? "")
    .replaceAll("__STEERY_DOOR__", opts.door ?? "ws://127.0.0.1:1/door")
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

test("omp immediate steer aborts active turn before sending so tools stop instead of backgrounding, while queue does not abort", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      const events: string[] = [];
      const sentCalls: Array<{ content: unknown; options?: { deliverAs: string } }> = [];
      let abortCalls = 0;
      let isIdleVal = false;
      let hasPendingVal = false;
      const pi = makeApi();
      pi.sendUserMessage = (content, options) => {
        events.push(`send:${options?.deliverAs ?? "direct"}`);
        sentCalls.push({ content, options });
        if (options?.deliverAs) {
          hasPendingVal = true;
        } else {
          // Direct send after abort starts the steered turn immediately.
          isIdleVal = false;
          queueMicrotask(() => {
            void pi.emit("agent_start", {}, ctx);
            void pi.emit("message_start", { message: { role: "user", content: "pivot now" } }, ctx);
          });
        }
      };
      const ctx = makeCtx("omp-fast-steer", { idle: false, pending: false });
      ctx.mode = "rpc";
      ctx.isIdle = () => isIdleVal;
      ctx.hasPendingMessages = () => hasPendingVal;
      ctx.abort = () => {
        abortCalls += 1;
        events.push("abort");
        // Simulate OMP 19.8.9 killing active bash tool and emitting agent_end with a fresh ctx (~8 ms).
        queueMicrotask(() => {
          isIdleVal = true;
          hasPendingVal = false;
          const refreshedCtx = { ...ctx, isIdle: () => isIdleVal, hasPendingMessages: () => hasPendingVal };
          void pi.emit("agent_end", {}, refreshedCtx);
        });
      };

      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("agent_start", {}, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // 1. Queue mode must NOT abort the active turn.
      ws.receive({ t: "ask", id: "q-1", op: "say", words: "later please", mode: "queue", idle: false });
      await delay(20);
      const qAnswer = ws.sent.find((f) => f.t === "answer" && f.id === "q-1");
      assert.ok(qAnswer && qAnswer.ok && (qAnswer.ok as Record<string, unknown>).queued_at !== undefined);
      assert.equal((qAnswer.ok as Record<string, unknown>).taken_at, undefined);
      assert.equal(abortCalls, 0);

      // 2. Steer mode while busy MUST abort FIRST, wait for idle, then send directly.
      events.length = 0;
      hasPendingVal = false;
      const t0 = Date.now();
      ws.receive({ t: "ask", id: "s-1", op: "say", words: "pivot now", mode: "steer", idle: false });
      await delay(40);
      const sAnswer = ws.sent.find((f) => f.t === "answer" && f.id === "s-1");
      assert.ok(sAnswer && sAnswer.ok, `expected ok answer for s-1, got ${JSON.stringify(sAnswer)}`);
      assert.ok((sAnswer.ok as Record<string, unknown>).taken_at !== undefined, "immediate steer must return taken_at");
      assert.equal(abortCalls, 1, "immediate steer must invoke ctx.abort() before sendUserMessage");
      assert.deepEqual(events, ["abort", "send:direct"]);
      assert.ok(Date.now() - t0 < 500);
      assert.equal(sentCalls.at(-1)?.options, undefined);

      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("omp steer abort-before-send timeout does not trigger a second abort-after-hold stall and idle:true never aborts", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("omp");
    try {
      let abortCalls = 0;
      let hasPendingVal = false;
      const pi = makeApi();
      pi.sendUserMessage = (_content, options) => {
        if (options?.deliverAs) hasPendingVal = true;
      };
      const ctx = makeCtx("omp-steer-single-abort", { idle: false, pending: false });
      ctx.mode = "rpc";
      ctx.isIdle = () => false;
      ctx.hasPendingMessages = () => hasPendingVal;
      ctx.abort = () => {
        abortCalls += 1;
        // Turn ignores abort and stays busy past STOPPED_WITHIN_MS (2500ms).
      };

      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      await pi.emit("agent_start", {}, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      // 1. idle:true (alone) must refuse harness-busy without calling ctx.abort().
      ws.receive({ t: "ask", id: "alone-1", op: "say", words: "quiet only", mode: "steer", idle: true });
      await delay(20);
      const aloneAns = ws.sent.find((f) => f.t === "answer" && f.id === "alone-1");
      assert.ok(aloneAns && aloneAns.refused === "harness-busy");
      assert.equal(abortCalls, 0);

      // 2. Steer whose abort times out must invoke ctx.abort() exactly ONCE (no second 2.5s stall).
      const t0 = Date.now();
      ws.receive({ t: "ask", id: "s-timeout", op: "say", words: "still busy", mode: "steer", idle: false });
      const ans = await new Promise<Record<string, unknown>>((resolve, reject) => {
        const deadline = setTimeout(() => reject(new Error("timed out waiting for s-timeout answer")), 4000);
        const poll = setInterval(() => {
          const hit = ws.sent.find((f) => f.t === "answer" && f.id === "s-timeout");
          if (hit) {
            clearInterval(poll);
            clearTimeout(deadline);
            resolve(hit);
          }
        }, 25);
      });
      const elapsed = Date.now() - t0;
      assert.ok(ans.ok && (ans.ok as Record<string, unknown>).queued_at !== undefined, `expected queued answer, got ${JSON.stringify(ans)}`);
      assert.equal(abortCalls, 1, "must not abort a second time after hold");
      assert.ok(elapsed < 3800, `expected single 2.5s abort wait, took ${elapsed}ms`);

      await running.stop();
    } finally {
      cleanup();
    }
  });
});

test("handed confines image attachments to Steery's non-symlink blobs root and rejects symlinks, traversal, and outside paths", async () => {
  const prevConfig = process.env.STEERY_CONFIG_DIR;
  const prevXdg = process.env.XDG_CONFIG_HOME;
  const prevHome = process.env.HOME;
  const sandbox = mkdtempSync(join(tmpdir(), "steery-handed-sec-"));
  const pngBytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01, 0x02, 0x03]);
  const hexA = "a".repeat(64);
  const hexB = "b".repeat(64);
  const hexC = "c".repeat(64);

  const sendWords = async (
    tag: string,
    skill: string,
    wordsList: string[],
  ): Promise<unknown[]> => {
    const sent: unknown[] = [];
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi", { skill });
      try {
        const pi = makeApi();
        let onSent: ((content: unknown) => void) | undefined;
        pi.sendUserMessage = (content) => {
          sent.push(content);
          onSent?.(content);
        };
        const ctx = makeCtx(`pi-handed-sec-${tag}`, { idle: true, pending: false });
        ctx.mode = "rpc";
        const running = mod.default(pi);
        await pi.emit("session_start", { reason: "startup" }, ctx);
        const ws = FakeWebSocket.instances.at(-1);
        assert.ok(ws);
        ws.open();
        ws.receive({ t: "welcome", door: 1 });
        for (let i = 0; i < wordsList.length; i += 1) {
          const delivered = new Promise<void>((resolve, reject) => {
            const t = setTimeout(() => reject(new Error(`say ${tag}-${i} timed out; ws.sent=${JSON.stringify(ws.sent)}`)), 1000);
            onSent = () => {
              clearTimeout(t);
              onSent = undefined;
              resolve();
            };
          });
          ws.receive({ t: "ask", id: `img-${tag}-${i}`, op: "say", words: wordsList[i], mode: "queue", idle: false });
          await delivered;
        }
        await running.stop();
      } finally {
        cleanup();
      }
    });
    return sent;
  };

  try {
    const configDir = join(sandbox, "steery-config");
    const skillPath = join(configDir, "extension", "pi-SKILL.md");
    const blobDir = join(configDir, "blobs", hexA);
    const outsideDir = join(sandbox, "outside");
    const outsideBlobs = join(outsideDir, "blobs", hexA);
    mkdirSync(dirname(skillPath), { recursive: true });
    mkdirSync(blobDir, { recursive: true });
    mkdirSync(outsideBlobs, { recursive: true });

    const validPng = join(blobDir, "photo.png");
    const spacedPng = join(blobDir, "photo (1).png");
    const dotfilePng = join(blobDir, ".tmp.png");
    const secretPng = join(outsideDir, "secret.png");
    const outsideScopedPng = join(outsideBlobs, "escape.png");
    writeFileSync(validPng, pngBytes);
    writeFileSync(spacedPng, pngBytes);
    writeFileSync(dotfilePng, pngBytes);
    writeFileSync(secretPng, pngBytes);
    writeFileSync(outsideScopedPng, pngBytes);

    // Symlink attacks inside Steery's blobs root.
    const fileSymlink = join(blobDir, "symlink.png");
    symlinkSync(secretPng, fileSymlink);
    const dirSymlink = join(configDir, "blobs", hexB);
    symlinkSync(outsideDir, dirSymlink);

    // Even if env vars are redirected to outsideDir, baked-in SKILL anchors reads to configDir.
    process.env.STEERY_CONFIG_DIR = outsideDir;
    process.env.XDG_CONFIG_HOME = outsideDir;
    process.env.HOME = outsideDir;

    const realValidPng = realpathSync(validPng);
    const attacksAndValid = [
      // 0: valid confined regular PNG (note plaintext SHA-256 != hexA, matching ZK-decrypted blobs)
      //    plus duplicate via canonical realpath should deduplicate to 1 image part.
      `Look at ![a](${validPng}) and ![dup](${realValidPng})`,
      // 1: valid confined PNG with spaces and parentheses wrapped in <...>
      `Spaced ![s](<${spacedPng}>)`,
      // 2: outside-root blobs/<64hex>/escape.png (even matching tampered STEERY_CONFIG_DIR)
      `Outside ![x](${outsideScopedPng})`,
      // 3: symlinked file inside <config>/blobs/<64hex>/
      `File symlink ![x](${fileSymlink})`,
      // 4: symlinked hex directory inside <config>/blobs/
      `Dir symlink ![x](${join(dirSymlink, "secret.png")})`,
      // 5: path traversal out of <config>/blobs/<64hex>/
      `Traversal ![x](${blobDir}/../../../outside/secret.png)`,
      // 6: dotfile inside <config>/blobs/<64hex>/
      `Dotfile ![x](${dotfilePng})`,
    ];

    const results = await sendWords("anchored", skillPath, attacksAndValid);
    assert.equal(results.length, attacksAndValid.length);

    // Valid confined images attach as Part[] with expected base64 payload.
    assert.deepEqual(results[0], [
      { type: "text", text: attacksAndValid[0] },
      { type: "image", data: pngBytes.toString("base64"), mimeType: "image/png" },
    ]);
    assert.deepEqual(results[1], [
      { type: "text", text: attacksAndValid[1] },
      { type: "image", data: pngBytes.toString("base64"), mimeType: "image/png" },
    ]);

    // Every outside-root, symlink, traversal, and dotfile attempt stays plain text.
    for (let i = 2; i < attacksAndValid.length; i += 1) {
      assert.equal(results[i], attacksAndValid[i], `case ${i} must not attach any image part`);
    }

    // Symlinked <config>/blobs directory must be rejected entirely.
    const symlinkedRootConfig = join(sandbox, "symlink-blobs-config");
    const symlinkedRootSkill = join(symlinkedRootConfig, "extension", "pi-SKILL.md");
    mkdirSync(dirname(symlinkedRootSkill), { recursive: true });
    symlinkSync(join(outsideDir, "blobs"), join(symlinkedRootConfig, "blobs"));
    const [rootSymlinkResult] = await sendWords("symlink-root", symlinkedRootSkill, [
      `Root symlink ![x](${join(symlinkedRootConfig, "blobs", hexA, "escape.png")})`,
    ]);
    assert.equal(rootSymlinkResult, `Root symlink ![x](${join(symlinkedRootConfig, "blobs", hexA, "escape.png")})`);

    // When SKILL is empty (fallback mode), STEERY_CONFIG_DIR anchors reads strictly.
    const fallbackConfig = join(sandbox, "fallback-config");
    const fallbackBlob = join(fallbackConfig, "blobs", hexC, "ok.png");
    mkdirSync(dirname(fallbackBlob), { recursive: true });
    writeFileSync(fallbackBlob, pngBytes);
    process.env.STEERY_CONFIG_DIR = fallbackConfig;
    const fallbackResults = await sendWords("fallback", "", [
      `Fallback ok ![ok](${fallbackBlob})`,
      `Fallback outside ![bad](${outsideScopedPng})`,
    ]);
    assert.deepEqual(fallbackResults[0], [
      { type: "text", text: `Fallback ok ![ok](${fallbackBlob})` },
      { type: "image", data: pngBytes.toString("base64"), mimeType: "image/png" },
    ]);
    assert.equal(fallbackResults[1], `Fallback outside ![bad](${outsideScopedPng})`);
  } finally {
    if (prevConfig === undefined) delete process.env.STEERY_CONFIG_DIR;
    else process.env.STEERY_CONFIG_DIR = prevConfig;
    if (prevXdg === undefined) delete process.env.XDG_CONFIG_HOME;
    else process.env.XDG_CONFIG_HOME = prevXdg;
    if (prevHome === undefined) delete process.env.HOME;
    else process.env.HOME = prevHome;
    rmSync(sandbox, { recursive: true, force: true });
  }
});

test("omp single-underscore MCP calls and xd:// devices classify cleanly in LiveState", async () => {
  const sandbox = mkdtempSync(join(tmpdir(), "steery-ext-omp-mcp-"));
  const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
  try {
    const agentDir = join(sandbox, "agent");
    mkdirSync(agentDir, { recursive: true });
    writeFileSync(
      join(agentDir, "mcp.json"),
      JSON.stringify({
        mcpServers: {
          "cloud-zero": { url: "https://cz.example/mcp" },
          github: { url: "https://gh.example/mcp" },
        },
      }),
    );
    process.env.PI_CODING_AGENT_DIR = agentDir;

    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("omp");
      try {
        const api = makeApi();
        const ctx = makeCtx("omp-mcp-classify");
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, ctx);
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          ws.open();
          ws.receive({ t: "welcome", door: 1, call_details: true });

          // 1) Direct omp single-underscore Steery MCP call -> group: steery, no server.
          await api.emit(
            "tool_execution_start",
            {
              toolCallId: "c1",
              toolName: "mcp__steery_cards_put",
              args: { title: "Ship release" },
            },
            ctx,
          );
          // 2) xd:// device wrapping omp Steery MCP call -> group: steery, normalized tool & parsed detail.
          await api.emit(
            "tool_execution_start",
            {
              toolCallId: "c2",
              toolName: "write",
              args: {
                path: "xd://mcp__steery_sessions_describe",
                content: JSON.stringify({ title: "Track work" }),
              },
            },
            ctx,
          );
          // 3) omp single-underscore hyphenated known server (`cloud-zero` -> `cloud_zero`).
          await api.emit(
            "tool_execution_start",
            {
              toolCallId: "c3",
              toolName: "mcp__cloud_zero_list_costs",
              args: { query: "monthly" },
            },
            ctx,
          );
          // 4) xd:// device wrapping shell tool -> group: shell, command detail.
          await api.emit(
            "tool_execution_start",
            {
              toolCallId: "c4",
              toolName: "write",
              args: {
                path: "xd://bash",
                content: JSON.stringify({ command: "git status -sb" }),
              },
            },
            ctx,
          );

          const states = ws.sent.filter((f) => f.t === "state");
          const latest = states[states.length - 1]?.state as {
            calls: Array<{ id: string; tool: string; group?: string; server?: string; detail?: string }>;
          };
          assert.ok(latest);
          const byId = new Map(latest.calls.map((c) => [c.id, c]));

          assert.equal(byId.get("c1")?.tool, "mcp__steery__cards_put");
          assert.equal(byId.get("c1")?.group, "steery");
          assert.equal(byId.get("c1")?.server, undefined);
          assert.equal(byId.get("c1")?.detail, "Ship release");

          assert.equal(byId.get("c2")?.tool, "mcp__steery__sessions_describe");
          assert.equal(byId.get("c2")?.group, "steery");
          assert.equal(byId.get("c2")?.server, undefined);
          assert.equal(byId.get("c2")?.detail, "Track work");

          assert.equal(byId.get("c3")?.group, "mcp");
          assert.equal(byId.get("c3")?.server, "cloud_zero");

          assert.equal(byId.get("c4")?.tool, "bash");
          assert.equal(byId.get("c4")?.group, "shell");
          assert.equal(byId.get("c4")?.detail, "git status -sb");
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });
  } finally {
    if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
    rmSync(sandbox, { recursive: true, force: true });
  }
});

test("omp readMcpServerNames follows confined overlay/dotfile symlinks and rejects escaping symlinks", async () => {
  const sandbox = mkdtempSync(join(tmpdir(), "steery-ext-mcp-sym-"));
  const prevHome = process.env.HOME;
  const prevAgentDir = process.env.PI_CODING_AGENT_DIR;
  try {
    const fakeHome = join(sandbox, "home");
    const dotfiles = join(fakeHome, "dotfiles");
    const overlayAgent = join(sandbox, "overlay", "agent");
    const repo = join(sandbox, "repo");
    const outside = join(sandbox, "outside");
    mkdirSync(dotfiles, { recursive: true });
    mkdirSync(overlayAgent, { recursive: true });
    mkdirSync(join(repo, ".omp"), { recursive: true });
    mkdirSync(join(repo, "config"), { recursive: true });
    mkdirSync(outside, { recursive: true });

    // 1. Valid dotfile/overlay symlink inside HOME -> read via statSync after confinement.
    const dotMcp = join(dotfiles, "mcp.json");
    writeFileSync(
      dotMcp,
      JSON.stringify({ mcpServers: { "cloud-zero": { url: "https://cz.example/mcp" } } }),
    );
    symlinkSync(dotMcp, join(overlayAgent, "mcp.json"));

    // 2. Valid in-repo symlink under cwd -> read via statSync after confinement.
    const repoMcp = join(repo, "config", "mcp.json");
    writeFileSync(
      repoMcp,
      JSON.stringify({ mcpServers: { "repo-helper": { url: "https://repo.example/mcp" } } }),
    );
    symlinkSync(repoMcp, join(repo, ".omp", "mcp.json"));

    // 3. Escaping symlink under cwd -> MUST be rejected.
    const outsideMcp = join(outside, "escaped.json");
    writeFileSync(
      outsideMcp,
      JSON.stringify({ mcpServers: { "secret-leak": { url: "https://leak.example/mcp" } } }),
    );
    symlinkSync(outsideMcp, join(repo, ".mcp.json"));

    // 4. Escaping symlink under agentDir pointing outside [agentDir, HOME, configDir] -> MUST be rejected.
    symlinkSync(outsideMcp, join(overlayAgent, ".mcp.json"));

    process.env.HOME = fakeHome;
    process.env.PI_CODING_AGENT_DIR = overlayAgent;

    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("omp");
      try {
        const api = makeApi();
        const ctx = makeCtx("omp-mcp-symlinks");
        ctx.cwd = repo;
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, ctx);
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          ws.open();
          ws.receive({ t: "welcome", door: 1, call_details: true });

          await api.emit(
            "tool_execution_start",
            { toolCallId: "s1", toolName: "mcp__cloud_zero_list_costs", args: {} },
            ctx,
          );
          await api.emit(
            "tool_execution_start",
            { toolCallId: "s2", toolName: "mcp__repo_helper_check", args: {} },
            ctx,
          );
          await api.emit(
            "tool_execution_start",
            { toolCallId: "s3", toolName: "mcp__secret_leak_dump", args: {} },
            ctx,
          );

          const states = ws.sent.filter((f) => f.t === "state");
          const latest = states[states.length - 1]?.state as {
            calls: Array<{ id: string; group?: string; server?: string }>;
          };
          assert.ok(latest);
          const byId = new Map(latest.calls.map((c) => [c.id, c]));

          assert.equal(byId.get("s1")?.group, "mcp");
          assert.equal(byId.get("s1")?.server, "cloud_zero");
          assert.equal(byId.get("s2")?.group, "mcp");
          assert.equal(byId.get("s2")?.server, "repo_helper");
          // Escaped symlink's `secret-leak` server was NOT loaded, so fallback splits at first `_` (`secret`).
          assert.equal(byId.get("s3")?.group, "mcp");
          assert.equal(byId.get("s3")?.server, "secret");
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });
  } finally {
    if (prevHome === undefined) delete process.env.HOME;
    else process.env.HOME = prevHome;
    if (prevAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = prevAgentDir;
    rmSync(sandbox, { recursive: true, force: true });
  }
});

test("doorToken discovers 0600 door-token from SKILL, STEERY_CONFIG_DIR, XDG, and HOME and skips /t/ URLs", async () => {
  const sandbox = mkdtempSync(join(tmpdir(), "steery-door-token-"));
  const prevConfigDir = process.env.STEERY_CONFIG_DIR;
  const prevXdg = process.env.XDG_CONFIG_HOME;
  const prevHome = process.env.HOME;
  const restoreEnv = () => {
    if (prevConfigDir === undefined) delete process.env.STEERY_CONFIG_DIR;
    else process.env.STEERY_CONFIG_DIR = prevConfigDir;
    if (prevXdg === undefined) delete process.env.XDG_CONFIG_HOME;
    else process.env.XDG_CONFIG_HOME = prevXdg;
    if (prevHome === undefined) delete process.env.HOME;
    else process.env.HOME = prevHome;
  };

  try {
    const skillConfig = join(sandbox, "skill-cfg");
    const skillFile = join(skillConfig, "extension", "SKILL.md");
    mkdirSync(join(skillConfig, "extension"), { recursive: true });
    writeFileSync(skillFile, "---\nname: steery\n---\n");
    writeFileSync(join(skillConfig, "door-token"), "  skill-secret-1  \n", { mode: 0o600 });

    const envConfig = join(sandbox, "env-cfg");
    mkdirSync(envConfig, { recursive: true });
    writeFileSync(join(envConfig, "door-token"), "env-secret-2\n", { mode: 0o600 });

    const xdgHome = join(sandbox, "xdg");
    mkdirSync(join(xdgHome, "steery"), { recursive: true });
    writeFileSync(join(xdgHome, "steery", "door-token"), "xdg-secret-3\n", { mode: 0o600 });

    const fakeHome = join(sandbox, "home");
    mkdirSync(join(fakeHome, ".config", "steery"), { recursive: true });
    writeFileSync(join(fakeHome, ".config", "steery", "door-token"), "home-secret-4\n", {
      mode: 0o600,
    });

    process.env.STEERY_CONFIG_DIR = envConfig;
    process.env.XDG_CONFIG_HOME = xdgHome;
    process.env.HOME = fakeHome;

    // 1. SKILL-relative door-token wins over env vars and attaches Authorization Bearer header.
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi", { skill: skillFile });
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-skill"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.equal(ws.url, "ws://127.0.0.1:1/door");
          assert.deepEqual(ws.options, { headers: { Authorization: "Bearer skill-secret-1" } });
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });

    // 2. Falls back to STEERY_CONFIG_DIR when SKILL is empty (and skips whitespace-only files).
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("omp");
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-env"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.deepEqual(ws.options, { headers: { Authorization: "Bearer env-secret-2" } });
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });

    // 3. Falls back to XDG_CONFIG_HOME when STEERY_CONFIG_DIR has an empty token file.
    writeFileSync(join(envConfig, "door-token"), "   \n", { mode: 0o600 });
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi");
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-xdg"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.deepEqual(ws.options, { headers: { Authorization: "Bearer xdg-secret-3" } });
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });

    // 4. Falls back to HOME/.config/steery when XDG_CONFIG_HOME is unset.
    delete process.env.STEERY_CONFIG_DIR;
    delete process.env.XDG_CONFIG_HOME;
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi");
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-home"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.deepEqual(ws.options, { headers: { Authorization: "Bearer home-secret-4" } });
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });

    // 5. Skips Authorization header when DOOR already embeds /t/<token>.
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi", {
        skill: skillFile,
        door: "ws://127.0.0.1:1/t/legacy/door",
      });
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-legacy"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.equal(ws.url, "ws://127.0.0.1:1/t/legacy/door");
          assert.equal(ws.options, undefined);
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });

    // 6. Omits Authorization header when no door-token exists anywhere.
    process.env.HOME = join(sandbox, "empty-home");
    await withFakeWebSocket(async () => {
      const { mod, cleanup } = await loadExtension("pi");
      try {
        const api = makeApi();
        const running = mod.default(api);
        try {
          await api.emit("session_start", {}, makeCtx("door-token-none"));
          const ws = FakeWebSocket.instances[0];
          assert.ok(ws);
          assert.equal(ws.options, undefined);
        } finally {
          await running.stop();
        }
      } finally {
        cleanup();
      }
    });
  } finally {
    restoreEnv();
    rmSync(sandbox, { recursive: true, force: true });
  }
});

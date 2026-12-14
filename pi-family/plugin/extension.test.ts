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
  events: {
    on(channel: string, handler: (data: unknown) => void): () => void;
    emit(channel: string, data: unknown): void;
    listenerCount(channel: string): number;
  };
  getAllTools(): unknown[];
  sendUserMessage(content: unknown, options?: { deliverAs: string }): void;
  getThinkingLevel(): string;
  getFlag(): undefined;
  registerMcpServer(): void;
  unregisterMcpServer(): void;
  appendEntry(): void;
};

function makeCtx(
  sessionId: string,
  opts: { idle?: boolean; pending?: boolean; sessionFile?: string } = {},
): FakeCtx {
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
      getSessionFile: () => opts.sessionFile,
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
  const bus = new Map<string, Set<(data: unknown) => void>>();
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
    events: {
      on(channel, handler) {
        let set = bus.get(channel);
        if (!set) bus.set(channel, (set = new Set()));
        set.add(handler);
        return () => {
          set.delete(handler);
        };
      },
      emit(channel, data) {
        for (const handler of [...(bus.get(channel) ?? [])]) handler(data);
      },
      listenerCount(channel) {
        return bus.get(channel)?.size ?? 0;
      },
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
  const prevLead = process.env.STEERY_LEAD;
  delete process.env.STEERY_LEAD;
  let mod: ExtensionModule;
  try {
    mod = (await import(pathToFileURL(file).href)) as ExtensionModule;
  } finally {
    if (prevLead === undefined) delete process.env.STEERY_LEAD;
    else process.env.STEERY_LEAD = prevLead;
  }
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

test("pi rpc reports active async subagents and background-work providers in LiveState.jobs", async () => {
  await withFakeWebSocket(async () => {
    const { mod, cleanup } = await loadExtension("pi");
    const bgKey = Symbol.for("pi-subagents.background-work.v1");
    const globals = globalThis as unknown as Record<symbol, unknown>;
    const prevRegistry = globals[bgKey];
    try {
      const sessionFile = "/tmp/pi-rpc-subagent-test.jsonl";
      const pi = makeApi();
      const ctx = makeCtx("pi-async-jobs", { idle: true, pending: false, sessionFile });
      ctx.mode = "rpc";
      const running = mod.default(pi);
      await pi.emit("session_start", { reason: "startup" }, ctx);
      const ws = FakeWebSocket.instances.at(-1);
      assert.ok(ws);
      ws.open();
      ws.receive({ t: "welcome", door: 1 });

      const lastState = (sock: FakeWebSocket) =>
        [...sock.sent].reverse().find((frame) => frame.t === "state")?.state as
          | Record<string, unknown>
          | undefined;

      // Idle session with no async subagents omits `jobs`.
      assert.equal(lastState(ws)?.jobs, undefined);

      // Async workflow start immediately pushes `LiveState.jobs = 1` even while parent is idle.
      pi.events.emit("subagent:async-started", {
        id: "run-wf-1",
        pid: process.pid,
        mode: "workflow",
        agent: "workflow",
        description: "Split extension closure",
        sessionId: sessionFile,
      });
      assert.equal(lastState(ws)?.jobs, 1);

      // Abort/stop while idle reports the active async subagent in `running`.
      ws.receive({ t: "ask", id: "stop-1", op: "stop" });
      await delay(10);
      const stopAnswer = ws.sent.find((frame) => frame.t === "answer" && frame.id === "stop-1") as
        | { ok?: { stopped?: boolean; running?: string[] } }
        | undefined;
      assert.equal(stopAnswer?.ok?.stopped, false);
      assert.deepEqual(stopAnswer?.ok?.running, ["Split extension closure"]);

      // A run whose detached child PID already exited is pruned on read without pinning `jobs`.
      pi.events.emit("subagent:async-started", {
        id: "run-dead-pid",
        pid: 2_147_483_000,
        agent: "worker",
        sessionId: sessionFile,
      });
      assert.equal(lastState(ws)?.jobs, 1);

      // Registered `pi-subagents.background-work.v1` providers count only this session's items.
      const providers = new Map<string, unknown>();
      providers.set("custom-bg", {
        name: "custom-bg",
        listActiveWork: () => [
          { id: "bg-ours", sessionId: sessionFile },
          { id: "bg-other", sessionId: "/tmp/some-other-session.jsonl" },
        ],
      });
      globals[bgKey] = { version: 1, providers };
      pi.events.emit("subagent:jobs-changed", { version: 1 });
      await delay(300);
      assert.equal(lastState(ws)?.jobs, 2);

      // Hot-reload preserves in-flight async runs via `Kept` and unsubscribes old bus listeners.
      const kept = await running.stop();
      assert.equal(pi.events.listenerCount("subagent:async-started"), 0);
      const pi2 = makeApi();
      const running2 = mod.default(pi2, { ctx, kept });
      const ws2 = FakeWebSocket.instances.at(-1);
      assert.ok(ws2);
      ws2.open();
      ws2.receive({ t: "welcome", door: 1 });
      assert.equal(lastState(ws2)?.jobs, 2);

      // Clearing provider and completing the workflow returns `jobs` to absent.
      providers.clear();
      pi2.events.emit("subagent:async-complete", { runId: "run-wf-1", id: "run-wf-1" });
      await delay(300);
      assert.equal(lastState(ws2)?.jobs, undefined);

      await running2.stop();
      assert.equal(pi2.events.listenerCount("subagent:async-started"), 0);
    } finally {
      if (prevRegistry === undefined) delete globals[bgKey];
      else globals[bgKey] = prevRegistry;
      cleanup();
    }
  });
});

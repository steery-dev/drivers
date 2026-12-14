// The harness's API as Steery's extension reads it, the same in pi and omp where pi's fork
// kept it: a session's context, its events, and which of its tools are Steery's.

import type { Part } from "./pictures.ts";

type Usage = { tokens?: number | null; contextWindow?: number } | undefined;

/** A model as both harnesses hold one; Steery names it `<provider>/<id>`. */
export type Model = { provider: string; id: string; /** The wire its provider speaks. */ api?: string };

/** Options passed by pi extensions to `ctx.ui` dialog methods. */
export type DialogOptions = { signal?: AbortSignal; timeout?: number };

/** The session's own input line and dialog methods, where it has them. */
export type Ui = {
  getEditorText?(): string;
  select?(title: string, options: string[], opts?: DialogOptions): Promise<string | undefined>;
  confirm?(title: string, message: string, opts?: DialogOptions): Promise<boolean>;
  input?(title: string, placeholder?: string, opts?: DialogOptions): Promise<string | undefined>;
  editor?(title: string, prefill?: string): Promise<string | undefined>;
};

export type Context = {
  cwd: string;
  /** `tui`, `rpc`, `json` or `print` in both harnesses; the last two are one-shot runs. */
  mode?: string;
  /** omp only: which agent this session runs. A `sub` one is another's sub-agent. */
  agent?: { kind?: string; id?: string };
  /** Whether a person can type into this session: a terminal or a client's dialogs. */
  hasUI?: boolean;
  /** The session's own input line, where it has one. */
  ui?: Ui;
  sessionManager: {
    getSessionId(): string;
    getSessionFile?(): string | undefined;
    /** Both: every entry of the session but its `session` header, in the order appended. */
    getEntries?(): unknown[];
    /** Both: the entries from the first to where the conversation stands now, oldest first. */
    getBranch?(): unknown[];
  };
  getContextUsage?(): Usage;
  isIdle?(): boolean;
  hasPendingMessages?(): boolean;
  abort?(): void;
  /**
   * Compact the conversation now; a string is omp's `customInstructions`. omp 18.10 settles
   * once it compacted and rejects where it would not; pi 1.0 returns at once and says so
   * through `onComplete` or `onError`.
   */
  compact?(
    options?:
      | string
      | { customInstructions?: string; onComplete?: (result: unknown) => void; onError?: (error: Error) => void },
  ): Promise<void> | void;
  /**
   * omp: what it runs past a turn — background jobs, async sub-agents — which an abort
   * leaves running, and which wake the conversation when they end; and how many of their
   * results still wait to be handed to it (`delivery`).
   */
  getAsyncJobSnapshot?():
    | {
        running?: { id?: string; type?: string; label?: string }[];
        delivery?: { queued?: number; delivering?: boolean };
      }
    | undefined;
  /** The session's model now: a getter in both harnesses. */
  model?: Model;
  /** omp: its own lookup, which reads a selector the way `--model` does. */
  models?: { current?(): Model | undefined; resolve?(spec: string): Model | undefined };
  /**
   * Its catalog, by provider and id, and what it knows of each model's credentials: in
   * both harnesses the same calls, and the two questions each asks itself before it starts
   * a turn.
   */
  modelRegistry?: {
    find?(provider: string, id: string): Model | undefined;
    hasConfiguredAuth?(model: Model): boolean;
    /** pi 1.0+: resolves provider auth directly; returns undefined when unconfigured. */
    getProviderAuth?(provider: string): Promise<unknown>;
    getApiKeyAndHeaders?(model: Model): Promise<{ ok: boolean; error?: string }>;
    /**
     * Read the model files again and rebuild the catalog from them, the session, its
     * model and its turn left as they are: pi 1.0.0 re-reads `models.json` and composes
     * its providers again, an extension's among them, and takes a `signal`; omp 18.4.12
     * re-reads `models.yml`, reads its first argument as a strategy, and takes no signal.
     * omp watches its `config.yml` itself.
     */
    refresh?(options?: { signal?: AbortSignal }): Promise<unknown>;
    /**
     * pi: one call of a model, apart from the session's, with provider-neutral options:
     * no `reasoning` asks for no thinking, where `complete` lets a model think by default.
     */
    streamSimple?(
      model: Model,
      context: { systemPrompt?: string; messages: unknown[] },
      options?: { maxTokens?: number; signal?: AbortSignal; sessionId?: string },
    ): {
      result(): Promise<{ content?: unknown; stopReason?: string; provider?: string; model?: string; usage?: unknown }>;
    };
  };
};

/** The fields of the harness's events this reads; every other field is read for nothing. */
export type Event = {
  toolName?: unknown;
  toolCallId?: unknown;
  /** pi: set on a call another tool made, a codemode script's among them. */
  parentToolCallId?: unknown;
  input?: unknown;
  isError?: unknown;
  /** omp's `tool_execution_update`: the call's result so far. */
  partialResult?: unknown;
  /** A call's result: its text parts, and in pi any structured payload preserved alongside content edits. */
  content?: unknown;
  structuredContent?: unknown;
  stop_hook_active?: unknown;
  text?: unknown;
  source?: unknown;
  message?: unknown;
  prompt?: unknown;
  /** pi's `agent_before_settle`: how the run's last answer ended. */
  outcome?: unknown;
  /** omp's `session_stop`: the run's last answer, whose `stopReason` says how it ended. */
  last_assistant_message?: unknown;
  /** omp's `agent_end`: the run goes on by itself. */
  willContinue?: unknown;
  /**
   * pi's `session_start` and `session_shutdown`, omp's `session_switch`: why. omp's
   * `auto_compaction_start` and pi's `session_before_compact`: why it compacts.
   */
  reason?: unknown;
  /** omp's `session_switch`: the conversation it left. */
  previousSessionFile?: unknown;
  /** pi's `session_compact_failed`: the compaction was cancelled, not refused. */
  aborted?: unknown;
  /** pi's `ui_prompt_start`: which dialog waits on its person, and its title. */
  kind?: unknown;
  title?: unknown;
  /** `session_before_compact`: what the harness would compact, the branch, and who asked with what. */
  preparation?: unknown;
  branchEntries?: unknown;
  customInstructions?: unknown;
  /** `session_compact`: the entry it wrote. */
  compactionEntry?: unknown;
  /** `context`: the messages the model is handed on this call, a copy the handler may change. */
  messages?: unknown;
  /** `before_provider_request`: what goes to the model's provider, the harness's to send unless replaced. */
  payload?: unknown;
  /** `before_agent_start`: the turn's system prompt so far, omp's as parts, pi's as one text. */
  systemPrompt?: unknown;
};

export type Api = {
  on(event: string, handler: (event: Event, ctx: Context) => unknown): void;
  getAllTools(): unknown[];
  /**
   * pi returns nothing; omp a promise that settles when the turn the words start ends. Both
   * take the words as one text or as parts, text and pictures (pi-ai's `TextContent`, `ImageContent`).
   */
  sendUserMessage(content: string | Part[], options?: { deliverAs: string }): unknown;
  /** `false` where the model's provider has no credentials. */
  setModel?(model: Model): Promise<boolean>;
  getThinkingLevel?(): string | undefined;
  /** Clamped by the harness to what the model can do. */
  setThinkingLevel?(level: string): void;
  /** pi: the value a command-line flag of the extension's own was given (registered by the loader). */
  getFlag?(name: string): boolean | string | undefined;
  /** pi: an MCP server for this session, replacing one of the same name this extension registered. */
  registerMcpServer?(name: string, config: Record<string, unknown>): void;
  /** A custom entry written into the conversation's own transcript, never sent to its model. */
  appendEntry?(customType: string, data?: unknown): void;
  /** pi: what a model apart from the session's spent, counted in the session's cost. */
  appendUsage?(record: { kind: string; provider?: string; model?: string; usage?: unknown; note?: string }): void;
  /** pi: the person's settings, global and project merged. */
  getSettings?(): unknown;
  unregisterMcpServer?(name: string): void;
};

/**
 * What a copy answers an ask of the runtime's (§4.4): `ok` with what the op says, or
 * `refused` with one of the op's refusal words — `no-answer` (words handed to the harness
 * and not yet seen held, so on their way in; a turn still running after a stop or a force),
 * `refused` (the harness threw, let held words go unseen, or the copy takes no such ask), `model-missing`,
 * `signed-out` (the model's provider has no credentials),
 * `selection-unsupported` (a harness call this copy lacks), `harness-busy`, `other-turn`
 * when a stop names a say whose turn is not the one running, or `ending` when the
 * conversation stopped here, or this copy moved to another, before anything was handed
 * over — and the harness's own line (`error`).
 */
export type Said = { ok: Record<string, unknown> } | { refused: string; error?: string };

/** One frame of the door, either way: a JSON object with its kind in `t`. */
export type Frame = { t: string; [field: string]: unknown };

/**
 * A tool's name as Steery's catalog spells it, or nothing where the tool is not Steery's.
 * Both harnesses name an MCP server's tools after the server: pi `mcp__<server>__<tool>`,
 * omp `mcp__<server>_<tool>` (and has spelled it with two underscores).
 */
export function steerys(name: unknown): string | undefined {
  if (typeof name !== "string") return undefined;
  for (const prefix of ["mcp__steery__", "mcp__steery_"]) {
    if (name.startsWith(prefix)) return name.slice(prefix.length);
  }
  return undefined;
}

/**
 * Whether this session can call the tool every conversation is listed, the one its line of
 * work is told with. pi 1.0 keeps an MCP server's tools listed while the server is away and
 * connects again at the next call, so a listed tool is reached; but a server taken away
 * hides its tools and keeps them listed as `exposure: "hidden"`, which no call reaches, and
 * they stay so until a registration connects again. Hidden is not reached.
 */
export function reached(pi: Api): boolean {
  try {
    return pi
      .getAllTools()
      .some(
        (tool) =>
          !!tool &&
          typeof tool === "object" &&
          "name" in tool &&
          steerys(tool.name) === "sessions_describe" &&
          (tool as { exposure?: unknown }).exposure !== "hidden",
      );
  } catch {
    return false;
  }
}

/** The one-shot runs, whose process ends with the turn it was started for. */
export function oneShot(ctx: Context): boolean {
  return ctx.mode === "print" || ctx.mode === "json";
}

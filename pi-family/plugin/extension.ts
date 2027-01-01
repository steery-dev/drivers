// Steery's extension, written by the runtime once per version, and run by the loader
// `steery setup` writes into each harness's `extensions/` (`loader.ts`).
//
// One module for pi and for omp, which is pi's fork and keeps its extension API: one copy
// per harness, naming the harness below, and the loader moves every session of a process
// onto a newer copy as soon as the runtime names one: a copy lets go of all it holds when
// it is stopped, and the next takes the session up where it stood ([`Carried`]).
//
// Each conversation's copy opens one door: a WebSocket to this machine's runtime on its
// loopback listener, speaking the plugin door, version 1 (PROTOCOL.md §4.4). Over it the
// copy says what the conversation is doing as it changes (`state`, a LiveState) and the
// harness's moments as they happen (`moment`, the hook document the driver's `hook/read`
// reads), and, where the runtime asks, the session's entries as the harness appends them
// (`entries`, which the driver's `sessions/fold` reads) and the agent's messages as the
// model writes them (`live`); at each turn the person starts
// the runtime answers the one paragraph Steery has for its agent (`say`), and at a turn's
// end (`settle`) the words that keep it going. In a
// conversation Steery started, the runtime asks the copy over the same door to hand words
// to it (`say`: the words, and each picture they show from a file the runtime wrote for a
// Steery blob read in beside them, [`handed`]), switch its model (`pick`), stop a turn
// (`stop`) and compact it (`compact`). The copy draws nothing in the harness and takes no
// answer there: a person answers Steery on Steery's own surfaces. pi's copy also carries
// Steery's MCP entry, registering it for each conversation with headers naming it; omp
// lets no extension register one, so its copy carries none and omp reaches Steery through
// the entry `steery setup` writes into its own `mcp.json`. Each place the two harnesses'
// APIs differ is a branch on `HARNESS`, here and nowhere else. Nothing here decides
// anything or stands in a call's way: every handler
// observes, the only waits are short and bounded — a moment's answer, a settle's, and a
// conversation's last moments as it closes — a failure is swallowed, and a Steery that
// is gone leaves the harness exactly as it would be without this file.

import { randomBytes } from "node:crypto";
import {
  closeSync,
  constants,
  existsSync,
  fstatSync,
  lstatSync,
  openSync,
  readFileSync,
  readSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, isAbsolute, join, sep } from "node:path";
import { stripVTControlCharacters } from "node:util";

/** `O_CLOEXEC` from `<fcntl.h>`, which `node:fs` does not export. */
const O_CLOEXEC = process.platform === "darwin" ? 0x1000000 : 0o2000000;

/** `pi` or `omp`: the harness this copy was written for. */
const HARNESS: string = "__STEERY_HARNESS__";

/**
 * Steery's skill, where `steery setup` wrote it: beside this copy, outside the harness's own
 * skills folder, so the harness lists it nowhere and only this copy's block carries it.
 */
const SKILL: string = "__STEERY_SKILL__";

/** Steery's words as the agent reads every moment's: a reminder the harness gives, named Steery's. */
function enveloped(line: string): string {
  return `<system-reminder reason="steery">\n${line}\n</system-reminder>`;
}

/**
 * The skill's body, frontmatter cut, in one block that names it, or nothing where the file
 * is missing or empty. The block goes last in the system prompt of every turn
 * ([`skilled`]): read once per session, it is the same text each turn, so the provider's
 * cached prefix holds.
 */
function skillBlock(file: string): string | undefined {
  let text: string;
  try {
    text = readFileSync(file, "utf8");
  } catch {
    return undefined;
  }
  const front = /^---\r?\n[\s\S]*?\r?\n---[ \t]*(?:\r?\n|$)/.exec(text);
  const body = (front ? text.slice(front[0].length) : text).trim();
  return body ? `<skill name="steery">\n${body}\n</skill>` : undefined;
}

/** The turn's system prompt with the skill's block after it: omp's is parts, pi's one text. */
function skilled(system: unknown, block: string): string | string[] | undefined {
  if (HARNESS === "omp") return Array.isArray(system) ? [...system, block] : undefined;
  return typeof system === "string" ? `${system}\n\n${block}` : undefined;
}

/** The plugin door version this copy speaks (PROTOCOL.md §4.4). */
const DOOR_VERSION = 1;

/** The most bytes of records one `entries` frame carries, and the largest entry sent whole (PROTOCOL.md §9). */
const RECORDS_MAX = 8 << 20;

/** An entry's id, as both harnesses name every entry after the `session` header. */
function entryId(entry: unknown): string | undefined {
  if (!entry || typeof entry !== "object" || !("id" in entry)) return undefined;
  return typeof entry.id === "string" && entry.id ? entry.id : undefined;
}

/**
 * One voice's whole text of an assistant message: its non-blank `kind` blocks' `field`
 * joined with `"\n"`, as the driver's fold joins them (`events.rs` `answer`), so the live
 * text and the recorded words agree.
 */
function voiced(blocks: readonly unknown[], kind: string, field: string): string {
  const said: string[] = [];
  for (const block of blocks) {
    if (!block || typeof block !== "object") continue;
    const one = block as Record<string, unknown>;
    const text = one[field];
    if (one.type === kind && typeof text === "string" && text.trim()) said.push(text);
  }
  return said.join("\n");
}

function highSurrogate(unit: number): boolean {
  return unit >= 0xd800 && unit <= 0xdbff;
}

/** The length of `text` in Unicode scalar values, as the door counts `from`. */
function scalars(text: string): number {
  let count = 0;
  for (let at = 0; at < text.length; at++) {
    if (highSurrogate(text.charCodeAt(at)) && at + 1 < text.length) at++;
    count++;
  }
  return count;
}

/** How many leading UTF-16 units `a` and `b` share, never ending inside a character. */
function shared(a: string, b: string): number {
  if (b.startsWith(a)) {
    const len = a.length;
    return len > 0 && highSurrogate(b.charCodeAt(len - 1)) ? len - 1 : len;
  }
  const most = Math.min(a.length, b.length);
  let at = 0;
  while (at < most && a.charCodeAt(at) === b.charCodeAt(at)) at++;
  if (at > 0 && highSurrogate(b.charCodeAt(at - 1))) at--;
  return at;
}

/** The longest start of `text` whose JSON takes at most `room` bytes, never ending inside a character. */
function fitted(text: string, room: number): string {
  const size = Buffer.byteLength(JSON.stringify(text));
  if (size <= room) return text;
  let end = Math.floor((text.length * room) / size);
  while (end > 0) {
    if (highSurrogate(text.charCodeAt(end - 1))) end--;
    const cut = text.slice(0, end);
    if (Buffer.byteLength(JSON.stringify(cut)) <= room) return cut;
    end = Math.floor(end * 0.9);
  }
  return "";
}

/** The runtime's door. */
const DOOR: string = "__STEERY_DOOR__";

/**
 * Steery's MCP entry, as `steery setup` would have written it into `mcp.json`, where this
 * copy registers it itself (pi); none where the harness reads its own file (omp).
 */
const MCP: Record<string, unknown> = entry("__STEERY_MCP__");

/** Whether this copy registers Steery's MCP entry for each conversation. */
const REGISTERS = Object.keys(MCP).length > 0;

/** How many of Steery's says the door keeps until it sees their words go in. */
const SAYS_KEPT = 32;

/**
 * How long words put in through the door may take to be held by the harness — queued
 * into its running turn, or a turn starting with them — before the door says they were
 * not: under the ten seconds the runtime waits for its answer. Once held, they are waited
 * on for as long as the harness takes to take them in.
 */
const HELD_WITHIN_MS = 8000;

/**
 * How long words handed to start a turn are held as the harness's before it takes them: a
 * first turn waits for its MCP servers to connect.
 */
const STARTING_WITHIN_MS = 60_000;

/**
 * How long a stop waits for the conversation to go idle before it says a turn still runs:
 * under the 2.8 s the runtime waits for its answer, inside the one stop's 3 s graceful
 * window, after which the runtime ends the process anyway (`attach/native.rs` `GRACEFUL`).
 */
const STOPPED_WITHIN_MS = 2500;

/**
 * How long a `compact` ask may take the harness ([`compact`]): under the thirty seconds the
 * runtime waits for its answer.
 */
const COMPACTED_WITHIN_MS = 25_000;

/** What Steery's own compaction carries as the harness's `customInstructions`, before the ask's id. */
const COMPACT_MARK = "steery-compact:";

/** What pi counts an image as, in characters, for its four-to-a-token estimate. */
const IMAGE_CHARS = 4800;

/** Characters to a token where a branch's model counted none of it ([`tokenRate`]): pi's own estimate. */
const CHARS_PER_TOKEN = 4;

/**
 * The least share of what the context holds after a compaction that the compaction must
 * forget while the provider still caches the context ([`worth`]). Every call after it then
 * reads what it forgot no more, at a cache read each, but the first writes all that stays to
 * the cache again, twenty times a read for Anthropic's one-hour entries. Over Steery's 145
 * compactions on one Mac on 2026-10-15, the 27 a half would have stopped lost $7.37 in 18
 * and saved $2.57 in 9.
 */
const WARM_SHARE = 0.5;

/** How long a provider caches a context after its last call: five minutes, or an hour where its writes say so ([`worth`]). */
const CACHED_MS = 5 * 60_000;
const CACHED_HOUR_MS = 60 * 60_000;

/**
 * The turn and its answer a compacted context opens with, before its summary ([`opened`]).
 * A proxy that cloaks the harness as Claude Code on a Claude subscription (CLIProxyAPI) sends
 * the system prompt as a turn after the first person's turn, so a compaction changed what
 * comes before it and the call after wrote it to the cache again; after these it stays
 * cached, its breakpoint kept ([`unanchored`]). Through omp on 2026-10-16, the call after a
 * new summary read 22,427 tokens from the cache and wrote 1,369 with both; with either
 * missing it read 8,339, the tools alone, and wrote about 15,400. A bare marker: the summary
 * after it, Steery's or the harness's own, says what it is.
 */
const OPENING = "Earlier work follows.";
const OPENED = "Understood.";

/** The fields of a message and its parts whose characters a model reads. */
const READ_FIELDS: Record<string, true> = {
  content: true,
  text: true,
  thinking: true,
  name: true,
  command: true,
  output: true,
  summary: true,
};

/**
 * How long a pick waits for the harness to read its model files again ([`reread`]): with
 * the rest of the pick, under the ten seconds the runtime waits for its answer.
 */
const REREAD_MS = 5000;

/** How many answered asks the door remembers, so an ask sent again is answered once. */
const REMEMBERED = 256;

/** How long a turn the person starts waits for Steery's paragraph before going on without it. */
const PROMPT_MS = 1500;

/** How long a call waits for what Steery has to say beside it before going on without it. */
const CALL_MS = 500;

/**
 * How long a call to one of Steery's own tools waits for the runtime to have written it
 * down: which conversation makes it, where the MCP connection names none, and its place
 * among the calls of its message. The runtime answers a moment once it has; a call sent
 * before that is made as nobody's where no connection names it, in the machine's
 * Personal workspace, and may be applied out of its order. Under a busy runtime the answer
 * was measured 1.3–6.5 s late on 2026-10-15.
 */
const STAMP_MS = 15_000;

/** How long a turn's end waits for Steery's words to keep it going before ending without them. */
const SETTLE_MS = 1000;

/** How long a conversation's end waits for its moments to reach the runtime. */
const FLUSH_MS = 500;

/**
 * The custom entry a pi run that settled with its context full ends on: pi's own overflow
 * recovery failed. The machine's witness reads it by this name (`PI_CONTEXT_FULL`).
 */
const CONTEXT_FULL = "steery-context-full";

/**
 * The custom entry written just before a compaction that is not Steery's, saying who made
 * it: `{by: "harness", reason}` where the harness compacted on its own, `{by: "person"}`
 * where it was asked. The driver's reader takes it by this name (`COMPACTION`) for the
 * compaction entry after it.
 */
const COMPACTION = "steery-compaction";

/** The first wait before dialing the door again, doubled at each failure up to the next. */
const REDIAL_MIN_MS = 250;
const REDIAL_MAX_MS = 2000;

/** The wait after the runtime refused this copy's door version: by then a newer copy may be loaded. */
const OTHER_DOOR_MS = 5000;

/** The close code of a hello the runtime could not read, or that names no plugin driver: never dialed again. */
const UNHEARD = 4400;

/** The close code of a runtime that does not speak this copy's door version. */
const OTHER_DOOR = 4409;

/** The close code of a door a newer one of the same process and conversation replaced. */
const REPLACED = 4410;

/** The close code this copy closes its door with: its conversation ended here or moved. */
const LET_GO = 1000;

/** At most one `state` per this many milliseconds; changes in between go in the next. */
const STATE_EVERY_MS = 25;

/** At most one `live` frame of a message per this many milliseconds (PROTOCOL.md §4.4). */
const LIVE_EVERY_MS = 12;

/** The most bytes of one `live` frame: longer text goes on in the next. */
const LIVE_FRAME_MAX = 64 << 10;

/** How many ended messages the door remembers, to drop the pieces omp queued for them after their end. */
const LIVE_ENDED_KEPT = 16;

/** The door's word for each way omp's model stops a message. */
const LIVE_STOPS: Record<string, string> = {
  stop: "stop",
  length: "length",
  toolUse: "tool_use",
  aborted: "aborted",
  error: "error",
};

/**
 * How many ended calls the door's `state` names, newest kept: pi writes the results of a
 * batch of calls run side by side only once the whole batch is over, so the runtime reads
 * when each really ended here.
 */
const ENDED_KEPT = 64;

/**
 * How many of Steery's turns that ended the door's `state` names, newest kept: how each
 * ended is the run its say's aim reports, and a runtime that was away reads it here.
 */
const SETTLED_KEPT = 16;

/**
 * How often what nothing announces — somebody typing, words queued, omp's model and
 * thinking switched — is looked at again while the door is open. Sent only when it changed.
 */
const LOOK_EVERY_MS = 1000;

/** The most background jobs a call's entry in the `state` names, oldest kept (LiveState `jobs`). */
const JOBS_KEPT = 8;

/** The longest job label the `state` says, in characters. */
const JOB_LABEL_MAX = 120;

/** The longest line of a job's output the `state` says, in characters. */
const JOB_OUTPUT_MAX = 200;

/** The longest error a retry's `state` says, in characters (LiveState `retry`). */
const RETRY_ERROR_MAX = 600;

/**
 * At most one change of a call's jobs' output per this many milliseconds reaches the
 * `state`: omp says a wait's jobs every 500 ms, and a busy build's newest line changes at
 * each.
 */
const JOB_OUTPUT_EVERY_MS = 1000;

/** How many moments the process keeps while no door is open, oldest dropped first. */
const MOMENTS_KEPT = 256;

/** The MCP entry this copy carries, or none where it carries none. */
function entry(json: string): Record<string, unknown> {
  try {
    const parsed: unknown = JSON.parse(json);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? (parsed as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}

type Usage = { tokens?: number | null; contextWindow?: number } | undefined;

/** A model as both harnesses hold one; Steery names it `<provider>/<id>`. */
type Model = { provider: string; id: string; /** The wire its provider speaks. */ api?: string };

/** Options passed by pi extensions to `ctx.ui` dialog methods. */
type DialogOptions = { signal?: AbortSignal; timeout?: number };

/** A harness UI dialog prompt relayed over the door (`PluginFrame::Dialog`). */
type DialogPrompt =
  | { kind: "select"; title: string; options: string[] }
  | { kind: "confirm"; title: string; message?: string }
  | { kind: "input"; title: string; placeholder?: string }
  | { kind: "editor"; title: string; prefill?: string };

/** The runtime's answer to a relayed dialog (`RuntimeFrame::Dialog`). */
type DialogReply =
  | { outcome: "value"; value: string }
  | { outcome: "confirmed"; confirmed: boolean }
  | { outcome: "cancelled"; why?: string };

/** The session's own input line and dialog methods, where it has them. */
type Ui = {
  getEditorText?(): string;
  select?(title: string, options: string[], opts?: DialogOptions): Promise<string | undefined>;
  confirm?(title: string, message: string, opts?: DialogOptions): Promise<boolean>;
  input?(title: string, placeholder?: string, opts?: DialogOptions): Promise<string | undefined>;
  editor?(title: string, prefill?: string): Promise<string | undefined>;
};

/** Generate an RFC 9562 UUIDv7 so the runtime can use the dialog id directly as its card id. */
function uuidv7(): string {
  const bytes = randomBytes(16);
  const ms = BigInt(Date.now());
  bytes[0] = Number((ms >> 40n) & 0xffn);
  bytes[1] = Number((ms >> 32n) & 0xffn);
  bytes[2] = Number((ms >> 24n) & 0xffn);
  bytes[3] = Number((ms >> 16n) & 0xffn);
  bytes[4] = Number((ms >> 8n) & 0xffn);
  bytes[5] = Number(ms & 0xffn);
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

type Context = {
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
  };
};

/** Why the harness would not take words or a pick: its refusal word, and the line it gives. */
type Unready = { word: "model-missing" | "signed-out"; error: string };

/** What a `signed-out` line tells its person to do, as the driver's own sign-in says it. */
function signIn(provider: string): string {
  const how =
    HARNESS === "pi"
      ? "run `pi auth login <provider>` in a terminal, or `pi` and type /login"
      : "run `omp login` in a terminal";
  return `sign ${HARNESS} in to ${provider} on this machine: ${how}`;
}

/**
 * Why the harness would refuse to start a turn from words given now, or nothing where it
 * would start one or cannot be asked. Each asks this itself before it starts one — a
 * model, and credentials its provider can find — and drops the words where either is
 * missing: pi after its `input` event, out of sight of whoever handed them over (pi 1.0.0
 * `AgentSession.prompt`), omp by throwing from the call that handed them, before it takes
 * them (omp 18.4.12 `AgentSession.prompt`). No model is `model-missing`; a model whose
 * provider has no credentials is `signed-out`.
 */
async function unstartable(ctx: Context): Promise<Unready | undefined> {
  let model: Model | undefined;
  let registry: Context["modelRegistry"];
  try {
    model = ctx.model;
    registry = ctx.modelRegistry;
  } catch {
    return undefined;
  }
  if (!model) return { word: "model-missing", error: `${HARNESS} has no model selected` };
  if (!registry?.hasConfiguredAuth) return undefined;
  const signedOut = (why: string): Unready => ({
    word: "signed-out",
    error: `${HARNESS} has no credentials for ${model.provider}/${model.id}: ${why}; ${signIn(model.provider)}`,
  });
  try {
    if (registry.hasConfiguredAuth(model)) return undefined;
    // pi's getApiKeyAndHeaders returns { ok: true } with no apiKey for unauthenticated
    // built-in providers where compatibility authHeader is false; getProviderAuth matches
    // AgentSession._validateModelAndAuth and returns undefined when credentials are missing.
    if (registry.getProviderAuth) {
      const auth = await registry.getProviderAuth(model.provider);
      return auth ? undefined : signedOut(`No API key found for ${model.provider}`);
    }
    if (!registry.getApiKeyAndHeaders) return undefined;
    const auth = await registry.getApiKeyAndHeaders(model);
    return auth.ok ? undefined : signedOut(auth.error ?? "none found");
  } catch (error) {
    return signedOut(String(error));
  }
}

/**
 * Why the harness threw before it took words handed to it: asked again the way it asks
 * ([`unstartable`]), else `model-missing` with its own line.
 */
async function unstarted(ctx: Context, error: unknown): Promise<Unready> {
  return (await unstartable(ctx)) ?? { word: "model-missing", error: String(error) };
}

/**
 * Have the harness read its model files again in place, as its own `/model` does when it
 * opens ([`Context`]'s `modelRegistry.refresh`), for [`REREAD_MS`] at most: whether it
 * could be asked. A read that fails, or runs past the bound, leaves the catalog as far as
 * it got, and the lookup after it says what it holds. Never throws.
 */
async function reread(ctx: Context): Promise<boolean> {
  const registry = ctx.modelRegistry;
  if (!registry?.refresh) return false;
  const { promise: late, resolve } = Promise.withResolvers<void>();
  const timer = setTimeout(resolve, REREAD_MS);
  timer.unref?.();
  try {
    const read = HARNESS === "pi" ? registry.refresh({ signal: AbortSignal.timeout(REREAD_MS) }) : registry.refresh();
    await Promise.race([Promise.resolve(read).catch(() => undefined), late]);
  } catch {
    // It threw as it was asked: the catalog is as it was.
  } finally {
    clearTimeout(timer);
  }
  return true;
}

/** The fields of the harness's events this reads; every other field is read for nothing. */
type Event = {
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

type Api = {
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
type Said = { ok: Record<string, unknown> } | { refused: string; error?: string };

/** One frame of the door, either way: a JSON object with its kind in `t`. */
type Frame = { t: string; [field: string]: unknown };

// ── which tools are Steery's ─────────────────────────────────────────────────

/**
 * A tool's name as Steery's catalog spells it, or nothing where the tool is not Steery's.
 * Both harnesses name an MCP server's tools after the server: pi `mcp__<server>__<tool>`,
 * omp `mcp__<server>_<tool>` (and has spelled it with two underscores).
 */
function steerys(name: unknown): string | undefined {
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
function reached(pi: Api): boolean {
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

// ── moments ──────────────────────────────────────────────────────────────────

/**
 * How much of its context window the conversation has left, 0 to 1, where it is known.
 *
 * The harness's own figure is an estimate wherever it stops trusting the model's count:
 * pi, after any edit to the context, counts four characters to a token, and read 630,362
 * tokens for a conversation the model had counted at 1,000,920 — 63% used while the model
 * refused every request as too long. The model's own count stands until a compaction or a
 * branch summary replaces what it read ([`newest`]), so the larger of the two is used.
 */
function left(ctx: Context): number | undefined {
  try {
    const usage = ctx.getContextUsage?.();
    const window = usage?.contextWindow;
    if (typeof window !== "number" || !(window > 0)) return undefined;
    const estimate = typeof usage?.tokens === "number" ? usage.tokens : undefined;
    const model = newest(ctx.sessionManager.getBranch?.() ?? [])?.total;
    const tokens = estimate === undefined ? model : Math.max(estimate, model ?? 0);
    if (tokens === undefined) return undefined;
    return Math.min(1, Math.max(0, 1 - tokens / window));
  } catch {
    return undefined;
  }
}

/**
 * What the model counted for a response of the assistant's: the tokens it read (`read`),
 * all it read and wrote (`total`), and whether it wrote the cache's one-hour entries (omp's
 * `usage.cttl`). None for a failed or aborted response, or one that counted nothing.
 */
function countedOf(entry: Entry): { read: number; total: number; hour: boolean } | undefined {
  if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return undefined;
  const message = entry.message as { role?: unknown; stopReason?: unknown; usage?: Record<string, unknown> };
  if (message.role !== "assistant" || message.stopReason === "error" || message.stopReason === "aborted") return undefined;
  const usage = message.usage ?? {};
  const n = (key: string) => (typeof usage[key] === "number" ? (usage[key] as number) : 0);
  const read = n("input") + n("cacheRead") + n("cacheWrite");
  const total = n("totalTokens") || read + n("output");
  if (!(total > 0)) return undefined;
  const ttl = usage.cttl && typeof usage.cttl === "object" ? (usage.cttl as Record<string, unknown>) : {};
  return { read, total, hour: typeof ttl.ephemeral1h === "number" && ttl.ephemeral1h > 0 };
}

/**
 * The newest response of a branch while it is still what the conversation holds — none once
 * a compaction or a branch summary came after it — at its index, with all its model counted.
 */
function newest(branch: readonly unknown[]): { at: number; entry: Entry; total: number } | undefined {
  for (let at = branch.length - 1; at >= 0; at--) {
    const entry = branch[at];
    if (!entry || typeof entry !== "object" || !("type" in entry)) continue;
    const one = entry as Entry;
    if (one.type === "compaction" || one.type === "branch_summary") return undefined;
    const counted = countedOf(one);
    if (counted) return { at, entry: one, total: counted.total };
  }
  return undefined;
}

/** A branch entry as both harnesses write one, its fields as far as they are read here. */
type Entry = {
  id?: unknown;
  type?: unknown;
  timestamp?: unknown;
  message?: unknown;
  firstKeptEntryId?: unknown;
  summary?: unknown;
  /** A compaction's: what its writer kept beside it, Steery's ask id for its own. */
  details?: unknown;
};

function entriesOf(list: unknown): Entry[] {
  return Array.isArray(list) ? list.filter((one): one is Entry => !!one && typeof one === "object") : [];
}

/** When an entry was written, in milliseconds: both harnesses stamp it in ISO 8601. */
function writtenAt(entry: Entry | undefined): number | undefined {
  const at = typeof entry?.timestamp === "string" ? Date.parse(entry.timestamp) : Number.NaN;
  return Number.isFinite(at) ? at : undefined;
}

/** The characters of what a model reads of an entry, as pi counts them for its estimate. */
function chars(value: unknown): number {
  if (typeof value === "string") return value.length;
  if (Array.isArray(value)) return value.reduce((sum: number, one) => sum + chars(one), 0);
  if (!value || typeof value !== "object") return 0;
  let sum = 0;
  for (const [key, field] of Object.entries(value)) {
    if (key === "type" && field === "image") return IMAGE_CHARS;
    if (key === "arguments") sum += JSON.stringify(field)?.length ?? 0;
    else if (READ_FIELDS[key]) sum += chars(field);
  }
  return sum;
}

/**
 * Tokens to a character of what the model reads of a branch, as its own model counted them:
 * how much more each response read than the one before it in the same context, over the
 * characters of the entries between ([`chars`]). Code and tool output run near two
 * characters a token, and pi's four counted about half of what Steery's compactions forgot.
 * Where the branch's model counted no such growth, pi's four ([`CHARS_PER_TOKEN`]).
 */
function tokenRate(branch: Entry[]): number {
  let tokens = 0;
  let read = 0;
  let previous: { at: number; read: number } | undefined;
  for (let at = 0; at < branch.length; at++) {
    const entry = branch[at];
    if (entry.type === "compaction" || entry.type === "branch_summary") {
      previous = undefined;
      continue;
    }
    const counted = countedOf(entry);
    if (!counted || !(counted.read > 0)) continue;
    if (previous) {
      let between = 0;
      for (let one = previous.at; one < at; one++) between += chars(branch[one].message ?? branch[one]);
      const grew = counted.read - previous.read;
      if (grew > 0 && between > 0) {
        tokens += grew;
        read += between;
      }
    }
    previous = { at, read: counted.read };
  }
  return tokens > 0 ? tokens / read : 1 / CHARS_PER_TOKEN;
}

/**
 * Where Steery's compaction of a branch would cut ([`compact`]). The context starts at the
 * first entry the latest compaction kept, else at the first entry (`from`). The cut is the
 * last message of the person's or the assistant's — never a tool result — written at or
 * before `before`, after the latest compaction and the context's start; what it forgets is
 * every entry from the start to the cut but that compaction, at `rate` tokens a character
 * ([`tokenRate`]).
 */
function cutOf(branch: Entry[], before: number, rate: number): { from: number; cut?: Entry; forgot: number } {
  const latest = branch.findLastIndex((entry) => entry.type === "compaction");
  const kept = latest < 0 ? 0 : branch.findIndex((entry) => entry.id === branch[latest]?.firstKeptEntryId);
  const start = kept < 0 ? latest : kept;
  const from = writtenAt(branch[start]) ?? Date.now();
  for (let at = branch.length - 1; at > Math.max(latest, start); at--) {
    const entry = branch[at];
    const message = entry?.message;
    const role = message && typeof message === "object" && "role" in message ? message.role : undefined;
    const when = writtenAt(entry);
    if (entry?.type !== "message" || (role !== "user" && role !== "assistant") || when === undefined || when > before) {
      continue;
    }
    let read = 0;
    for (const one of branch.slice(start, at)) read += one.type === "compaction" ? 0 : chars(one.message ?? one);
    return { from, cut: entry, forgot: Math.ceil(read * rate) };
  }
  return { from, forgot: 0 };
}

/**
 * Whether forgetting `forgot` tokens for a summary of `summary` tokens pays for itself
 * ([`WARM_SHARE`]). Always where the provider caches nothing of the context: no response
 * since the latest compaction ([`newest`]), or the newest written longer ago than the cache
 * lives — an hour where a response of the context wrote one-hour entries, else five
 * minutes. Else only where it forgets at least that share of what the context holds after.
 */
function worth(branch: Entry[], forgot: number, summary: number, now: number): boolean {
  const last = newest(branch);
  const at = writtenAt(last?.entry);
  if (!last || at === undefined || now - at >= CACHED_HOUR_MS) return true;
  let cached = now - at < CACHED_MS;
  for (let one = last.at; !cached && one >= 0; one--) {
    const entry = branch[one];
    if (entry.type === "compaction" || entry.type === "branch_summary") break;
    cached = countedOf(entry)?.hour === true;
  }
  return !cached || forgot >= WARM_SHARE * (last.total - forgot + summary);
}

function hasCompactionBlock(value: unknown): boolean {
  return (
    Array.isArray(value) &&
    value.some((block) => !!block && typeof block === "object" && "type" in block && block.type === "compaction")
  );
}

/**
 * Whether a `compactionSummary` message carries a provider-owned compaction payload or
 * native `compaction` block. Providers require their own compaction block to stay first in
 * the request (Anthropic rejects a shifted block with `compaction_block_misplaced`), so
 * [`opened`] must leave it untouched.
 */
function hasProviderCompaction(message: object): boolean {
  if ("providerPayload" in message && message.providerPayload != null) return true;
  if ("content" in message && hasCompactionBlock(message.content)) return true;
  if ("blocks" in message && hasCompactionBlock(message.blocks)) return true;
  return false;
}

/**
 * The messages a call hands `model`, opened with [`OPENING`] and its answer where they start
 * with a plain compaction's summary; else nothing, and the call goes as it was. A summary
 * carrying a provider's own compaction payload or block stays first unchanged.
 */
function opened(messages: unknown, model: Model | undefined): unknown[] | undefined {
  if (!Array.isArray(messages) || !model?.api) return undefined;
  const first: unknown = messages[0];
  if (!first || typeof first !== "object" || !("role" in first) || first.role !== "compactionSummary") return undefined;
  if (hasProviderCompaction(first)) return undefined;
  const timestamp = "timestamp" in first && typeof first.timestamp === "number" ? first.timestamp : Date.now();
  const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
  const usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost };
  return [
    { role: "user", content: [{ type: "text", text: OPENING }], timestamp },
    {
      role: "assistant",
      content: [{ type: "text", text: OPENED }],
      api: model.api,
      provider: model.provider,
      model: model.id,
      usage,
      stopReason: "stop",
      timestamp,
    },
    ...messages,
  ];
}

/**
 * A provider request with no cache breakpoint on its tools, else nothing where none carries
 * one. A request takes at most four; omp spends one on its tools, which every breakpoint
 * after them covers too. A proxy that cloaks it as Claude Code (CLIProxyAPI) adds its own and
 * then drops the earliest message's, the system prompt it moved into a turn ([`OPENING`]).
 */
function unanchored(payload: unknown): unknown {
  if (!payload || typeof payload !== "object" || !("tools" in payload) || !Array.isArray(payload.tools)) return undefined;
  const anchored = (tool: unknown): tool is { cache_control: unknown } =>
    !!tool && typeof tool === "object" && "cache_control" in tool;
  if (!payload.tools.some(anchored)) return undefined;
  const tools = payload.tools.map((tool: unknown) => {
    if (!anchored(tool)) return tool;
    const { cache_control: _, ...rest } = tool;
    return rest;
  });
  return { ...payload, tools };
}

/**
 * Whose moment this is: the conversation, and for a sub-agent omp filed inside another's
 * transcript — `<lead>/<AgentId>.jsonl`, nested at most eight deep — the lead, with the
 * sub-agent's own identifier beside it, as the probe reads it. A sub-agent the lead marker
 * says ([`LEAD`]) is named by the document's `lead`.
 */
function speaker(ctx: Context): { session_id: string; agent_id?: string } {
  const own = ctx.sessionManager.getSessionId();
  const file = ctx.sessionManager.getSessionFile?.();
  if (!file) return { session_id: own };
  let root = file;
  for (let depth = 0; depth < 8 && existsSync(`${dirname(root)}.jsonl`); depth++) {
    root = `${dirname(root)}.jsonl`;
  }
  const stem = basename(root, ".jsonl");
  const cut = stem.lastIndexOf("_");
  if (root === file || cut < 0) return { session_id: own };
  return { session_id: stem.slice(cut + 1), agent_id: own };
}

/**
 * The variable naming the conversation that leads every process started from it,
 * `<harness>:<session id>`: the runtime reads a harness process that inherited one naming
 * another conversation as that one's sub-agent, and files its Steery calls under it.
 */
const LEAD = "STEERY_LEAD";

/**
 * The variable naming a file that holds a `compact` ask, exactly as the door carries one,
 * for a turn the runtime starts: the door opens only as its prompt runs, and the ask must be
 * answered before. The answer goes to `compacted.json` beside it (PROTOCOL.md §4.4).
 */
const COMPACT_ASK = "STEERY_COMPACT";

/**
 * The lead this process inherited from whatever started it, read before any session here
 * says one. The first copy to read it keeps it on the process: a copy that takes over from
 * an earlier one reads what the process inherited, not what that one's lead set.
 */
const INHERITED: string | undefined = inherited();

function inherited(): string | undefined {
  const shared = globalThis as unknown as Record<symbol, { lead?: string } | undefined>;
  const key = Symbol.for("steery.inherited");
  shared[key] ??= { lead: process.env[LEAD] || undefined };
  return shared[key].lead;
}

/**
 * The session in this process that leads it: the first one no other leads. omp runs its
 * sub-agents in the same process, and every one of them is led by it.
 */
let leading: object | undefined;

/** What the lead marker says of the conversation open in `ctx`. */
function marker(ctx: Context): string {
  return `${HARNESS}:${ctx.sessionManager.getSessionId()}`;
}

/** A conversation as Steery names one across harnesses. */
type Named = { harness: string; external_id: string };

/** The conversation the lead marker of this process names, where it names one other than `ctx`'s. */
function marked(ctx: Context): Named | undefined {
  const said = process.env[LEAD];
  if (!said || said === marker(ctx)) return undefined;
  const cut = said.indexOf(":");
  if (cut <= 0 || cut === said.length - 1) return undefined;
  return { harness: said.slice(0, cut), external_id: said.slice(cut + 1) };
}

/**
 * The conversation leading the one open in `ctx`: the one omp filed it inside, else the
 * one the lead marker names.
 */
function leadOf(ctx: Context): Named | undefined {
  const who = speaker(ctx);
  if (who.agent_id !== undefined) return { harness: HARNESS, external_id: who.session_id };
  return marked(ctx);
}

/**
 * The hook document the driver's `hook/read` reads for a moment, in the fields every
 * harness's document shares, stamped with when it happened (`at`, milliseconds since 1970):
 * a moment kept while no door was open reaches the runtime late, and is placed when it
 * happened. It also names the conversation's file, `transcript_path` as Claude Code names
 * it, for any session that is not a sub-agent, pi's or omp's: both keep their
 * conversations wherever a flag, a project setting or a variable of their person's shell
 * says, and the runtime sees none of those. A sub-agent's does not: its document names its
 * lead, and its own file would be another conversation's. The lead the process inherited
 * is said once, in the door's `hello`, never here.
 */
function document(ctx: Context, extra: Record<string, unknown> = {}): Record<string, unknown> {
  // Naming the sub-agent is how the runtime knows the conversation is its lead's.
  const who = speaker(ctx);
  const context_left = left(ctx);
  const transcript_path = who.agent_id === undefined ? ctx.sessionManager.getSessionFile?.() : undefined;
  return {
    ...who,
    cwd: ctx.cwd,
    ...(context_left === undefined ? {} : { context_left }),
    ...(typeof transcript_path === "string" && transcript_path ? { transcript_path } : {}),
    at: Date.now(),
    ...extra,
  };
}

/**
 * What a start's document adds: the harness's word for why it started (`reason`), and the
 * transcript of the conversation it came from (`previous_session_file`), where it names
 * them. The driver reads a fork's parent from that transcript's name.
 */
function startOf(reason: unknown, previous: unknown): Record<string, unknown> {
  return {
    ...(typeof reason === "string" && reason ? { reason } : {}),
    ...(typeof previous === "string" && previous ? { previous_session_file: previous } : {}),
  };
}

/** A document written as a call's arguments, or nothing where it is not one. */
function parsed(text: unknown): unknown {
  if (typeof text !== "string") return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

/**
 * The tool a call reaches, as Steery spells it. A harness calls a tool directly by its
 * name, or — where omp mounts tools behind paths — by writing its arguments to
 * `xd://<name>`.
 */
function called(event: Event): string | undefined {
  const input = event.input && typeof event.input === "object" ? event.input : {};
  const path = "path" in input ? input.path : undefined;
  if (event.toolName === "write" && typeof path === "string" && path.startsWith("xd://")) {
    return steerys(path.slice("xd://".length));
  }
  return steerys(event.toolName);
}

/** The shell command a call runs, where it runs one: a `bash` tool's `command`, in both harnesses. */
function commandOf(input: unknown): string | undefined {
  const command = input && typeof input === "object" && "command" in input ? input.command : undefined;
  return typeof command === "string" && command.trim() ? command : undefined;
}

/**
 * The signal ending this pi process, once one arrived. pi says `quit` for its person's
 * own `/quit`, Ctrl+C and Ctrl+D and for a signal alike; this is what tells them apart.
 *
 * Listened for once per process, from the first session's start. pi's interactive mode
 * listens for both signals itself and shuts down; a run that does not would be kept
 * alive by a listener of Steery's alone, so that one steps aside and raises the signal
 * again, and the process ends as it would have without this file.
 */
function signals(): { by?: string } {
  const shared = globalThis as unknown as Record<symbol, { by?: string } | undefined>;
  const key = Symbol.for("steery.signalled");
  const known = shared[key];
  if (known) return known;
  const state: { by?: string } = {};
  shared[key] = state;
  for (const signal of ["SIGTERM", "SIGHUP"] as const) {
    const heard = () => {
      state.by = signal;
      if (process.listenerCount(signal) === 1) {
        process.off(signal, heard);
        process.kill(process.pid, signal);
      }
    };
    process.on(signal, heard);
  }
  return state;
}

/**
 * Why this conversation is closing, in the harness's own word, for the runtime to judge
 * whether its person closed it ([`Harness::closes`]). pi says it on the event. omp says
 * nothing there, but writes its reason down as the session's last entry just before: the
 * `session_exit` it records, `dispose` for a keypress or `/exit`, a signal's name for a
 * signal. An older entry of that name is an earlier run's, so only the last entry is read.
 */
function closing(event: Event, ctx: Context): unknown {
  if (HARNESS === "pi") return event.reason;
  const entries = ctx.sessionManager.getEntries?.() ?? [];
  const last: unknown = entries[entries.length - 1];
  if (!last || typeof last !== "object" || !("type" in last) || last.type !== "custom") return undefined;
  if (!("customType" in last) || last.customType !== "session_exit" || !("data" in last)) return undefined;
  const data = last.data;
  return data && typeof data === "object" && "reason" in data ? data.reason : undefined;
}

/**
 * One moment for the runtime, by an id unique on this machine (`<pid>.<nonce>.<n>`, the
 * nonce drawn once per process, so a recycled pid resuming the same conversation never
 * repeats an id): what its answer comes back under, the same however often it is sent, so
 * the runtime reads a moment sent again once. `event` is the hook event it is.
 */
type Moment = { id: string; event: string; document: Record<string, unknown> };

/**
 * What the process keeps of its moments: the ones no door has carried yet, oldest first;
 * the next id; and what waits for an answer, by id. A moment said while the runtime is
 * away, or as a copy hands over to the next — a `/reload`, a session replaced, a newer
 * copy — goes with the next door any copy here opens, in the order it happened, and its
 * answer reaches the copy that asked whichever door carried it. Every copy in a process
 * is the same harness's, and a moment's document names its own conversation.
 */
type Moments = {
  queue: Moment[];
  nonce: string;
  next: number;
  waiting: Map<string, (frame: Frame | undefined) => void>;
};

function moments(): Moments {
  const shared = globalThis as unknown as Record<symbol, Moments | undefined>;
  const key = Symbol.for("steery.moments");
  shared[key] ??= {
    queue: [],
    nonce: Math.random().toString(36).slice(2, 10),
    next: 0,
    waiting: new Map(),
  };
  return shared[key];
}

/** A fresh id, unique on this machine, for a frame it sends and awaits an answer to. */
function nextId(): string {
  const kept = moments();
  kept.next += 1;
  return `${process.pid}.${kept.nonce}.${kept.next}`;
}

/** Keep moments for the next door, oldest dropped first past the bound. */
function keep(...said: Moment[]): void {
  const queue = moments().queue;
  queue.push(...said);
  if (queue.length > MOMENTS_KEPT) queue.splice(0, queue.length - MOMENTS_KEPT);
}

/**
 * The runtime's asks this conversation answered, by id, kept on the process by the
 * conversation's id: an ask sent again — on this door, or on the next after a reconnect,
 * a `/reload` or a newer copy — is answered from the first, and what it did is never done
 * twice.
 */
function answeredIn(session: string): Map<string, Promise<Said>> {
  const shared = globalThis as unknown as Record<symbol, Map<string, Map<string, Promise<Said>>> | undefined>;
  const key = Symbol.for("steery.answered");
  shared[key] ??= new Map();
  const all = shared[key];
  let one = all.get(session);
  if (!one) {
    one = new Map();
    all.set(session, one);
  }
  return one;
}

/** Forget what a conversation that ended here answered. */
function forgotten(session: string): void {
  const shared = globalThis as unknown as Record<symbol, Map<string, Map<string, Promise<Said>>> | undefined>;
  shared[Symbol.for("steery.answered")]?.delete(session);
}

// ── OSC 7501 Program Status Protocol (rev 0.4) ───────────────────────────────

type ProgramStatusState = "idle" | "working" | "done" | "blocked" | "error";
type ProgramStatusKind = "permission" | "question" | "auth";
type ProgramStatus = {
  id?: string;
  state: ProgramStatusState;
  kind?: ProgramStatusKind;
  progress?: number;
  app?: string;
  title?: string;
  msg?: string;
  since: number;
  updated_at: number;
};

type Osc7501Report = {
  state: ProgramStatusState | "clear";
  id?: string;
  kind?: ProgramStatusKind;
  progress?: number;
  app?: string;
  title?: string;
  msg?: string;
};

const OSC7501_MAX_SEQ = 4096;
const OSC7501_MAX_BODY = OSC7501_MAX_SEQ - 9;
const OSC7501_MAX_RECORDS = 256;
const OSC7501_SEG_RE = /^[A-Za-z0-9_.+-]{1,32}$/;
const OSC7501_B64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const OSC7501_CTRL_RE = /[\u0000-\u001f\u007f-\u009f]/;
const OSC7501_UTF8 = new TextDecoder("utf-8", { fatal: true });

function osc7501ValidId(id: string): boolean {
  if (!id || id.length > 128) return false;
  const parts = id.split("/");
  if (parts.length > 8) return false;
  return parts.every((seg) => OSC7501_SEG_RE.test(seg));
}

function osc7501DecodeText(encoded: string, maxEncoded: number, maxDecoded: number): string | undefined {
  if (encoded.length > maxEncoded) return undefined;
  if (encoded.length === 0) return "";
  if (!OSC7501_B64_RE.test(encoded)) return undefined;
  const padMatch = /=*$/.exec(encoded);
  const pad = padMatch ? padMatch[0].length : 0;
  if (pad > 2 || (pad > 0 && encoded.length % 4 !== 0)) return undefined;
  const trimmed = pad > 0 ? encoded.slice(0, encoded.length - pad) : encoded;
  const rem = trimmed.length % 4;
  if (rem === 1) return undefined;
  const b64Idx = (ch: string): number => {
    const c = ch.charCodeAt(0);
    if (c >= 65 && c <= 90) return c - 65;
    if (c >= 97 && c <= 122) return c - 71;
    if (c >= 48 && c <= 57) return c + 4;
    return c === 43 ? 62 : 63;
  };
  // Reject non-zero trailing pad bits per strict standard base64.
  if (rem === 2 && (b64Idx(trimmed[trimmed.length - 1]) & 0x0f) !== 0) return undefined;
  if (rem === 3 && (b64Idx(trimmed[trimmed.length - 1]) & 0x03) !== 0) return undefined;
  const padded = rem === 0 ? trimmed : trimmed + "=".repeat(4 - rem);
  const bytes = Buffer.from(padded, "base64");
  if (bytes.length > maxDecoded) return undefined;
  let text: string;
  try {
    text = OSC7501_UTF8.decode(bytes);
  } catch {
    return undefined;
  }
  if (OSC7501_CTRL_RE.test(text)) return undefined;
  return text;
}

function parseOsc7501Body(body: string): Osc7501Report | undefined {
  if (!body || body.length > OSC7501_MAX_BODY || body.startsWith("?")) return undefined;
  let state: ProgramStatusState | "clear" | undefined;
  let id: string | undefined;
  let kind: ProgramStatusKind | undefined;
  let progress: number | undefined;
  let app: string | undefined;
  let title: string | undefined;
  let msg: string | undefined;
  for (const part of body.split(":")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const key = part.slice(0, eq);
    const val = part.slice(eq + 1);
    if (key.length > 16) return undefined;
    switch (key) {
      case "state":
        if (val === "idle" || val === "working" || val === "done" || val === "blocked" || val === "error" || val === "clear") {
          state = val;
        } else {
          return undefined;
        }
        break;
      case "id":
        if (!osc7501ValidId(val)) return undefined;
        id = val;
        break;
      case "kind":
        kind = val === "permission" || val === "question" || val === "auth" ? val : undefined;
        break;
      case "progress":
        if (/^\d{1,3}$/.test(val)) {
          const n = Number(val);
          progress = n <= 100 ? n : undefined;
        } else {
          progress = undefined;
        }
        break;
      case "app":
        if (val.length > 32) return undefined;
        app = OSC7501_SEG_RE.test(val) ? val : undefined;
        break;
      case "title": {
        const decoded = osc7501DecodeText(val, 256, 192);
        if (decoded === undefined) return undefined;
        title = decoded;
        break;
      }
      case "msg": {
        const decoded = osc7501DecodeText(val, 2732, 2048);
        if (decoded === undefined) return undefined;
        msg = decoded;
        break;
      }
      default:
        break;
    }
  }
  if (!state) return undefined;
  if (state !== "blocked") kind = undefined;
  if (state !== "working" && state !== "blocked") progress = undefined;
  return { state, id, kind, progress, app, title, msg };
}

type Osc7501Bus = {
  snapshot(): ProgramStatus[];
  activeChildCount(): number;
  onExit(): void;
  subscribe(listener: () => void): () => void;
};

/**
 * Process-global passive OSC 7501 rev 0.4 stdout tap. Wraps `process.stdout.write` once per
 * process (surviving `/reload`), forwards every byte synchronously untouched, and maintains
 * the bounded 256-entry LRU Program Status record table.
 */
function osc7501(): Osc7501Bus {
  const shared = globalThis as unknown as Record<symbol, Osc7501Bus | undefined>;
  const key = Symbol.for("steery.osc7501");
  const existing = shared[key];
  if (existing) return existing;

  const records = new Map<string, ProgramStatus>();
  const listeners = new Set<() => void>();
  const notify = () => {
    for (const listener of listeners) {
      try {
        listener();
      } catch {
        // Never let a listener disrupt stdout.
      }
    }
  };

  const inheritedApp = (id: string | undefined): string | undefined => {
    let cur = id;
    while (cur !== undefined) {
      const slash = cur.lastIndexOf("/");
      cur = slash >= 0 ? cur.slice(0, slash) : undefined;
      const ancestor = records.get(cur ?? "");
      if (ancestor?.app) return ancestor.app;
      if (cur === undefined) break;
    }
    return undefined;
  };

  const sameStatus = (a: ProgramStatus, b: ProgramStatus): boolean =>
    a.id === b.id &&
    a.state === b.state &&
    a.kind === b.kind &&
    a.progress === b.progress &&
    a.app === b.app &&
    a.title === b.title &&
    a.msg === b.msg;

  const applyReport = (report: Osc7501Report, now: number): boolean => {
    if (report.state === "clear") {
      if (report.id === undefined) {
        if (records.size === 0) return false;
        records.clear();
        return true;
      }
      const prefix = `${report.id}/`;
      let removed = false;
      for (const k of [...records.keys()]) {
        if (k === report.id || k.startsWith(prefix)) {
          records.delete(k);
          removed = true;
        }
      }
      return removed;
    }
    const idKey = report.id ?? "";
    const prev = records.get(idKey);
    const app = report.app ?? prev?.app ?? inheritedApp(report.id);
    const since =
      prev && (prev.state === "working" || prev.state === "blocked") && (report.state === "working" || report.state === "blocked")
        ? prev.since
        : now;
    if (!prev && records.size >= OSC7501_MAX_RECORDS) {
      let evictKey: string | undefined;
      let evictAt = Number.POSITIVE_INFINITY;
      for (const [k, rec] of records) {
        if (rec.updated_at < evictAt) {
          evictAt = rec.updated_at;
          evictKey = k;
        }
      }
      if (evictKey !== undefined) records.delete(evictKey);
    }
    const next: ProgramStatus = {
      ...(report.id !== undefined ? { id: report.id } : {}),
      state: report.state,
      ...(report.kind !== undefined ? { kind: report.kind } : {}),
      ...(report.progress !== undefined ? { progress: report.progress } : {}),
      ...(app !== undefined ? { app } : {}),
      ...(report.title !== undefined ? { title: report.title } : {}),
      ...(report.msg !== undefined ? { msg: report.msg } : {}),
      since,
      updated_at: now,
    };
    const changed = !prev || !sameStatus(prev, next);
    records.set(idKey, next);
    return changed;
  };

  const onPrompt = (): boolean => {
    let removed = false;
    for (const [k, rec] of [...records.entries()]) {
      if (rec.state === "working" || rec.state === "blocked") {
        records.delete(k);
        removed = true;
      }
    }
    return removed;
  };

  const onReset = (): boolean => {
    if (records.size === 0) return false;
    records.clear();
    return true;
  };

  const onExit = (): void => {
    let removed = false;
    for (const [k, rec] of [...records.entries()]) {
      if (rec.state === "working" || rec.state === "blocked" || rec.state === "idle") {
        records.delete(k);
        removed = true;
      }
    }
    if (removed) notify();
  };

  // Streaming byte-level scanner (handles escape sequences split across writes).
  let mode: "normal" | "esc" | "osc" | "oscEsc" = "normal";
  let oscBuf = "";
  let oscOverflow = false;

  const finishOsc = (): boolean => {
    if (oscOverflow) return false;
    if (oscBuf.startsWith("7501;")) {
      const report = parseOsc7501Body(oscBuf.slice(5));
      return report ? applyReport(report, Date.now()) : false;
    }
    if (oscBuf === "133;A" || oscBuf.startsWith("133;A;")) {
      return onPrompt();
    }
    return false;
  };

  const feedText = (text: string): void => {
    if (mode === "normal" && !text.includes("\x1b")) return;
    let changed = false;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (mode === "normal") {
        if (ch === "\x1b") mode = "esc";
      } else if (mode === "esc") {
        if (ch === "]") {
          mode = "osc";
          oscBuf = "";
          oscOverflow = false;
        } else if (ch === "c") {
          mode = "normal";
          if (onReset()) changed = true;
        } else if (ch === "\x1b") {
          mode = "esc";
        } else {
          mode = "normal";
        }
      } else if (mode === "osc") {
        if (ch === "\x07") {
          mode = "normal";
          if (finishOsc()) changed = true;
        } else if (ch === "\x1b") {
          mode = "oscEsc";
        } else if (!oscOverflow) {
          if (oscBuf.length < OSC7501_MAX_SEQ) oscBuf += ch;
          else oscOverflow = true;
        }
      } else {
        // oscEsc
        if (ch === "\\") {
          mode = "normal";
          if (finishOsc()) changed = true;
        } else if (ch === "]") {
          mode = "osc";
          oscBuf = "";
          oscOverflow = false;
        } else if (ch === "c") {
          mode = "normal";
          if (onReset()) changed = true;
        } else if (ch === "\x1b") {
          mode = "esc";
        } else {
          mode = "normal";
        }
      }
    }
    if (changed) notify();
  };

  try {
    const stdout = process.stdout;
    const origWrite = stdout.write.bind(stdout);
    const wrapped: typeof stdout.write = function (
      chunk: Uint8Array | string,
      encodingOrCb?: BufferEncoding | ((err?: Error | null) => void),
      cb?: (err?: Error | null) => void,
    ): boolean {
      try {
        if (typeof chunk === "string") {
          feedText(chunk);
        } else if (chunk instanceof Uint8Array) {
          feedText(Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength).toString("utf8"));
        }
      } catch {
        // Never disrupt stdout writes.
      }
      if (typeof encodingOrCb === "function") return origWrite(chunk, encodingOrCb);
      if (encodingOrCb !== undefined) return origWrite(chunk, encodingOrCb, cb);
      return origWrite(chunk);
    };
    stdout.write = wrapped;
  } catch {
    // Non-writable stdout: bus still works with empty store.
  }

  const bus: Osc7501Bus = {
    snapshot() {
      const list = [...records.values()];
      list.sort((a, b) => (a.id ?? "").localeCompare(b.id ?? ""));
      return list;
    },
    activeChildCount() {
      let count = 0;
      for (const rec of records.values()) {
        if (rec.id !== undefined && (rec.state === "working" || rec.state === "blocked")) count++;
      }
      return count;
    },
    onExit,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
  shared[key] = bus;
  return bus;
}

// ── the door ─────────────────────────────────────────────────────────────────

/** The one-shot runs, whose process ends with the turn it was started for. */
function oneShot(ctx: Context): boolean {
  return ctx.mode === "print" || ctx.mode === "json";
}

/** A user message's words, as the text the harness took. */
function spoken(message: unknown): string | undefined {
  if (!message || typeof message !== "object" || !("role" in message) || message.role !== "user") return undefined;
  const content = "content" in message ? message.content : undefined;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return undefined;
  return content
    .flatMap((part: unknown) =>
      part && typeof part === "object" && "type" in part && part.type === "text" && "text" in part ? [part.text] : [],
    )
    .join("\n");
}

/** A part of what both harnesses' `sendUserMessage` takes: pi-ai's `TextContent` or `ImageContent`. */
type Part = { type: "text"; text: string } | { type: "image"; data: string; mimeType: string };

/**
 * The most pictures one say hands in: the fewest a model of either harness takes in one
 * message (pi 1.0.0's catalog, Bedrock's `inputLimits.images.maxPerMessage`); omp shrinks
 * every picture of a request that holds more (`ANTHROPIC_MANY_IMAGE_THRESHOLD`).
 */
const PICTURES_MAX = 20;
/**
 * The largest picture file handed in: omp's `MAX_IMAGE_INPUT_BYTES`, the largest image file
 * it reads in itself. Each harness shrinks every picture to its model's size before it
 * goes out (omp to 500 KiB, pi to 4.5 MiB).
 */
const PICTURE_BYTES_MAX = 20 << 20;
/** A Markdown picture and its target: in `<…>` where the runtime wrapped a path holding a space or a parenthesis. */
const PICTURE = /!\[[^\]\n]*\]\((?:<([^<>\n]+)>|([^\s()<>]+))\)/g;
/** Relative blob tail inside Steery's blobs root: `<64hex>/<name>`. */
const BLOB_TAIL = /^([0-9a-f]{64})[\\/]([^\\/]+)$/;
const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

type BlobsRoot = { raw: string; real: string };

/** Steery's config directory for this extension copy: baked-in `SKILL` first, else standard env fallback. */
function steeryConfigDir(): string | undefined {
  if (isAbsolute(SKILL)) return dirname(dirname(SKILL));
  const cfg = process.env.STEERY_CONFIG_DIR;
  if (cfg && isAbsolute(cfg)) return cfg;
  const xdg = process.env.XDG_CONFIG_HOME;
  if (xdg && isAbsolute(xdg)) return join(xdg, "steery");
  const home = process.env.HOME;
  if (home && isAbsolute(home)) return join(home, ".config", "steery");
  return undefined;
}

/** Resolve Steery's non-symlink `<config>/blobs` directory once per `handed()` call. */
function resolveBlobsRoot(): BlobsRoot | undefined {
  const configDir = steeryConfigDir();
  if (!configDir) return undefined;
  const trimmedConfig = configDir.replace(/[\\/]+$/, "") || configDir;
  try {
    // Strip trailing slashes before lstatSync so POSIX never follows a symlinked leaf.
    if (!lstatSync(trimmedConfig).isDirectory()) return undefined;
    const raw = join(trimmedConfig, "blobs");
    if (!lstatSync(raw).isDirectory()) return undefined;
    const real = realpathSync(raw);
    return { raw: raw.replace(/[\\/]+$/, ""), real: real.replace(/[\\/]+$/, "") };
  } catch {
    return undefined;
  }
}

/** Extract `[hex, name]` strictly when `path` sits directly inside `root/<64hex>/<name>`. */
function blobTail(path: string, root: BlobsRoot): [string, string] | undefined {
  let tail: string | undefined;
  for (const prefix of root.raw === root.real ? [root.real] : [root.raw, root.real]) {
    if (path.startsWith(prefix) && (path[prefix.length] === "/" || path[prefix.length] === "\\")) {
      tail = path.slice(prefix.length + 1);
      break;
    }
  }
  if (!tail) return undefined;
  const match = BLOB_TAIL.exec(tail);
  if (!match) return undefined;
  const [, hex, name] = match;
  // Reject dotfiles (`.` / `..` / runtime `.tmp` / `.size` markers) and NUL bytes.
  if (!name || name.startsWith(".") || name.includes("\0")) return undefined;
  return [hex, name];
}

/** Read at most `maxBytes` strictly from an already-verified file descriptor. */
function readFdBounded(fd: number, expectedSize: number, maxBytes: number): Buffer | undefined {
  const chunkSize = Math.min(Math.max(Math.min(expectedSize, maxBytes), 1), 65_536);
  const scratch = Buffer.allocUnsafe(chunkSize);
  const chunks: Buffer[] = [];
  let total = 0;
  while (true) {
    const n = readSync(fd, scratch, 0, scratch.length, null);
    if (n === 0) break;
    total += n;
    if (total > maxBytes) return undefined;
    chunks.push(Buffer.from(scratch.subarray(0, n)));
  }
  return total > 0 ? Buffer.concat(chunks, total) : undefined;
}

/**
 * Safely read a regular blob file strictly inside `root.real/<hex>/<name>` without following
 * symlinks at any segment inside `<config>/blobs`.
 *
 * Do not check `sha256(bytes) === hex`: ZK workspace blobs (`STZKB1`/`STZKB2`) are decrypted
 * to plaintext on disk under their ciphertext SHA-256 (`blobs.rs`).
 */
function readConfinedBlob(root: BlobsRoot, hex: string, name: string): Buffer | undefined {
  try {
    const dir = join(root.real, hex);
    if (!lstatSync(dir).isDirectory() || realpathSync(dir) !== dir) return undefined;

    const file = join(dir, name);
    const fileStat = lstatSync(file);
    if (!fileStat.isFile() || realpathSync(file) !== file) return undefined;
    if (fileStat.size === 0 || fileStat.size > PICTURE_BYTES_MAX) return undefined;

    const noFollow = constants.O_NOFOLLOW;
    if (process.platform !== "win32" && typeof noFollow !== "number") return undefined;
    const flags =
      constants.O_RDONLY |
      (noFollow ?? 0) |
      (process.platform === "win32" ? 0 : O_CLOEXEC) |
      (typeof constants.O_NONBLOCK === "number" ? constants.O_NONBLOCK : 0);
    const fd = openSync(file, flags);
    try {
      const opened = fstatSync(fd);
      if (!opened.isFile()) return undefined;
      if (opened.dev !== fileStat.dev || opened.ino !== fileStat.ino) return undefined;
      if (opened.size === 0 || opened.size > PICTURE_BYTES_MAX) return undefined;
      return readFdBounded(fd, opened.size, PICTURE_BYTES_MAX);
    } finally {
      closeSync(fd);
    }
  } catch {
    return undefined;
  }
}

/** A picture's media type, from its leading bytes, where it is one both harnesses take. */
function pictureType(bytes: Buffer): string | undefined {
  if (bytes.subarray(0, PNG.length).equals(PNG)) return "image/png";
  if (bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) return "image/jpeg";
  const head = bytes.toString("latin1", 0, 12);
  if (head.startsWith("GIF87a") || head.startsWith("GIF89a")) return "image/gif";
  if (head.startsWith("RIFF") && head.slice(8) === "WEBP") return "image/webp";
  return undefined;
}

/**
 * What the harness is handed for `words`: the words themselves where they show no picture
 * it can take; else the words, unchanged, as one text part, then each picture they show
 * from a regular file strictly inside Steery's `<config>/blobs/<64hex>/<name>` directory
 * (`blobs.rs` `localize`), read in once without following symlinks.
 * A picture missing, outside Steery's blobs root, symlinked, of another type, or past
 * [`PICTURES_MAX`] or [`PICTURE_BYTES_MAX`] stays its path in the words only.
 */
function handed(words: string): string | Part[] {
  const parts: Part[] = [{ type: "text", text: words }];
  const read = new Set<string>();
  let root: BlobsRoot | null | undefined;
  for (const [, wrapped, bare] of words.matchAll(PICTURE)) {
    if (parts.length > PICTURES_MAX) break;
    const path = wrapped ?? bare;
    if (path === undefined || !isAbsolute(path)) continue;
    if (root === undefined) root = resolveBlobsRoot() ?? null;
    if (root === null) break;
    const parsed = blobTail(path, root);
    if (!parsed) continue;
    const [hex, name] = parsed;
    const key = `${hex}/${name}`;
    if (read.has(key)) continue;
    read.add(key);
    const bytes = readConfinedBlob(root, hex, name);
    if (!bytes) continue;
    const mimeType = pictureType(bytes);
    if (mimeType) parts.push({ type: "image", data: bytes.toString("base64"), mimeType });
  }
  return parts.length > 1 ? parts : words;
}

/**
 * Steery's own words put in through the door, kept by the say's id until they go into the
 * transcript: the throw whose words they are, where an aim's, and the ids of the later
 * says of that throw answered from these words rather than handed again (`also`). Dated
 * by this process's clock as the harness held them (`queued_at`) and took them into its
 * turn (`taken_at`); `running` where they were queued into a running turn, `again` once a
 * force handed them a second time.
 */
type Say = {
  id: string;
  throw?: string;
  also: string[];
  words: string;
  mode: "steer" | "queue";
  seen: boolean;
  queued_at?: number;
  taken_at?: number;
  running?: boolean;
  again?: boolean;
  /** When they were handed to start a turn, which the harness has not taken yet. */
  starting?: number;
};

/** A call the conversation's agent is inside, with the calls made from inside it that are still running: LiveState's. */
type Call = {
  id: string;
  tool: string;
  since: number;
  group?: string;
  server?: string;
  detail?: string;
  about?: string;
  output?: string;
  output_at?: number;
  /** When live call output last reached the `state`. */
  output_told?: number;
  children: { id: string; tool: string; detail?: string; about?: string }[];
  /** The background jobs it waits on that still run, oldest first; absent: none. */
  jobs?: Job[];
  /** When a change of its jobs' output last reached the `state`. */
  told?: number;
};

const CALL_DETAIL_MAX = 4_000;
const CALL_ABOUT_MAX = 120;
const CALL_OUTPUT_MAX = 2_000;
const CALL_OUTPUT_EVERY_MS = 50;

function capChars(raw: string, maxChars: number): string {
  const trimmed = raw.trim();
  const units = Array.from(trimmed);
  if (units.length <= maxChars) return trimmed;
  return `${units.slice(0, maxChars).join("").trimEnd()}…`;
}

function oneLineCapped(raw: string, maxChars: number): string | undefined {
  const flat = raw.replace(/\s+/g, " ").trim();
  return flat ? capChars(flat, maxChars) : undefined;
}

function fieldStr(obj: Record<string, unknown>, keys: readonly string[]): string | undefined {
  for (const key of keys) {
    const val = obj[key];
    if (typeof val === "string" && val.trim()) return val.trim();
  }
  return undefined;
}

function extractCallDetail(tool: string, args: unknown): string | undefined {
  if (typeof args === "string") {
    const trimmed = args.trim();
    return trimmed ? capChars(trimmed, CALL_DETAIL_MAX) : undefined;
  }
  if (!args || typeof args !== "object") return undefined;
  const obj = args as Record<string, unknown>;
  for (const nestedKey of ["arguments", "Arguments", "args", "input"]) {
    if (obj[nestedKey] && typeof obj[nestedKey] === "object") {
      const nested = extractCallDetail(tool, obj[nestedKey]);
      if (nested) return nested;
    }
  }
  const cmdArr = obj.command ?? obj.cmd;
  if (Array.isArray(cmdArr)) {
    const joined = cmdArr.filter((x): x is string => typeof x === "string").join(" ").trim();
    if (joined) return capChars(joined, CALL_DETAIL_MAX);
  }
  const cmd = fieldStr(obj, ["command", "CommandLine", "cmd", "script", "code"]);
  if (cmd) return capChars(cmd, CALL_DETAIL_MAX);
  const path = fieldStr(obj, ["file_path", "path", "Path", "TargetFile", "notebook_path", "directory", "dir", "file"]);
  if (path) {
    const pattern = fieldStr(obj, ["pattern", "query", "regex"]);
    return capChars(pattern ? `${pattern} in ${path}` : path, CALL_DETAIL_MAX);
  }
  const target = fieldStr(obj, ["query", "pattern", "regex", "url", "uri", "address", "subject", "prompt", "task", "message", "target", "title"]);
  if (target) return capChars(target, CALL_DETAIL_MAX);
  for (const [k, v] of Object.entries(obj)) {
    if (k === "intent" || k === "description" || k === "toolSummary" || k === "id") continue;
    if (typeof v === "string" && v.trim() && v.trim().toLowerCase() !== tool.toLowerCase()) {
      return capChars(v, CALL_DETAIL_MAX);
    }
  }
  return undefined;
}

function extractCallAbout(tool: string, args: unknown, detail: string | undefined): string | undefined {
  if (!args || typeof args !== "object") return undefined;
  const obj = args as Record<string, unknown>;
  const raw = fieldStr(obj, ["intent", "description", "toolSummary", "summary", "purpose", "label"]);
  if (!raw || raw.toLowerCase() === tool.toLowerCase()) return undefined;
  const flat = oneLineCapped(raw, CALL_ABOUT_MAX);
  return flat && flat !== detail?.trim() ? flat : undefined;
}

function unwrapDeviceCall(toolName: string, args: unknown): { tool: string; args: unknown } {
  const lower = toolName.toLowerCase();
  if (
    (lower === "write" || lower.endsWith("_write")) &&
    args &&
    typeof args === "object" &&
    "path" in args &&
    typeof (args as Record<string, unknown>).path === "string"
  ) {
    const path = (args as Record<string, unknown>).path as string;
    if (path.startsWith("xd://") && path.length > 5) {
      const device = path.slice(5);
      const rawContent = (args as Record<string, unknown>).content;
      let inner: unknown = {};
      if (typeof rawContent === "string") {
        try {
          inner = JSON.parse(rawContent);
        } catch {
          inner = rawContent;
        }
      } else if (rawContent !== undefined) {
        inner = rawContent;
      }
      return { tool: device, args: inner };
    }
  }
  return { tool: toolName, args };
}

const MAX_MCP_CONFIG_BYTES = 1024 * 1024;
const mcpServersCache = new Map<
  string,
  { realPath: string; mtimeMs: number; size: number; servers: string[] }
>();

function isWithinRoot(candidate: string, root: string): boolean {
  const cleanRoot = root.length > 1 ? root.replace(/[\\/]+$/, "") : root;
  if (candidate === cleanRoot) return true;
  const suffix = cleanRoot.endsWith(sep) || cleanRoot.endsWith("/") ? "" : sep;
  return candidate.startsWith(`${cleanRoot}${suffix}`);
}

function readMcpServerNames(filePath: string, allowedRoots: readonly string[]): string[] {
  try {
    const realPath = realpathSync(filePath);
    let confined = false;
    for (const root of allowedRoots) {
      if (!root) continue;
      try {
        if (isWithinRoot(realPath, realpathSync(root))) {
          confined = true;
          break;
        }
      } catch {
        // Ignore missing candidate roots.
      }
    }
    if (!confined) {
      mcpServersCache.delete(filePath);
      return [];
    }
    const st = statSync(realPath);
    if (!st.isFile() || st.size > MAX_MCP_CONFIG_BYTES) {
      mcpServersCache.delete(filePath);
      return [];
    }
    const cached = mcpServersCache.get(filePath);
    if (
      cached &&
      cached.realPath === realPath &&
      cached.mtimeMs === st.mtimeMs &&
      cached.size === st.size
    ) {
      return cached.servers;
    }
    const flags = constants.O_RDONLY | O_CLOEXEC | (constants.O_NOFOLLOW ?? 0);
    const fd = openSync(realPath, flags);
    let raw: Buffer | undefined;
    try {
      const opened = fstatSync(fd);
      if (!opened.isFile() || opened.size > MAX_MCP_CONFIG_BYTES) {
        mcpServersCache.delete(filePath);
        return [];
      }
      raw = readFdBounded(fd, opened.size, MAX_MCP_CONFIG_BYTES);
    } finally {
      closeSync(fd);
    }
    if (!raw) {
      mcpServersCache.delete(filePath);
      return [];
    }
    const text = raw.toString("utf8").replace(/^\uFEFF/, "");
    const parsed = JSON.parse(text) as Record<string, unknown>;
    const servers =
      parsed && typeof parsed === "object" && parsed.mcpServers && typeof parsed.mcpServers === "object"
        ? Object.keys(parsed.mcpServers as Record<string, unknown>)
        : [];
    mcpServersCache.set(filePath, {
      realPath,
      mtimeMs: st.mtimeMs,
      size: st.size,
      servers,
    });
    return servers;
  } catch {
    mcpServersCache.delete(filePath);
    return [];
  }
}

function knownMcpServers(cwd?: string): string[] {
  const out = new Set<string>(["steery"]);
  const home = process.env.HOME;
  const agentDir =
    process.env.PI_CODING_AGENT_DIR ||
    (home ? join(home, HARNESS === "omp" ? ".omp/agent" : ".pi/agent") : "");
  const configDir = steeryConfigDir();
  const agentRoots = [agentDir, home ?? "", configDir ?? ""].filter(Boolean);
  if (agentDir) {
    for (const file of [join(agentDir, "mcp.json"), join(agentDir, ".mcp.json")]) {
      for (const name of readMcpServerNames(file, agentRoots)) out.add(name);
    }
  }
  if (cwd) {
    const cwdRoots = [cwd];
    const projectFiles =
      HARNESS === "omp"
        ? [
            join(cwd, ".omp/mcp.json"),
            join(cwd, ".omp/.mcp.json"),
            join(cwd, "mcp.json"),
            join(cwd, ".mcp.json"),
          ]
        : [join(cwd, ".pi/mcp.json"), join(cwd, "mcp.json"), join(cwd, ".mcp.json")];
    for (const file of projectFiles) {
      for (const name of readMcpServerNames(file, cwdRoots)) out.add(name);
    }
  }
  return Array.from(out);
}

function classifyCallTool(
  tool: string,
  knownServers: readonly string[] = ["steery"],
): { group?: string; server?: string } {
  if (tool.startsWith("mcp__")) {
    let rest = tool.slice(5);
    while (rest.startsWith("mcp__")) rest = rest.slice(5);
    const dunder = rest.indexOf("__");
    if (dunder >= 0) {
      const server = rest.slice(0, dunder);
      if (server === "steery") return { group: "steery" };
      return server ? { group: "mcp", server } : { group: "mcp" };
    }
    const lowerRest = rest.toLowerCase();
    // omp spells MCP tools as `mcp__<server>_<tool>` without a double underscore.
    // Match the longest configured server first so a third-party `steery_evil` or
    // `steery_cards` server always beats `steery`.
    let matched: string | undefined;
    for (const candidate of knownServers) {
      for (const variant of [candidate, candidate.replace(/[-.]/g, "_")]) {
        if (!variant) continue;
        const prefix = `${variant.toLowerCase()}_`;
        if (lowerRest.startsWith(prefix) && rest.length > prefix.length) {
          if (variant === "steery") {
            if (!rest.startsWith("steery_")) continue;
            const tail = rest.slice("steery_".length);
            const firstSeg = tail.split("_")[0] ?? "";
            if (tail.includes("_") && firstSeg.length >= 8 && /^[0-9a-f]+$/i.test(firstSeg)) {
              continue;
            }
          }
          if (!matched || variant.length > matched.length) matched = rest.slice(0, variant.length);
        }
      }
    }
    if (matched === "steery") return { group: "steery" };
    if (matched) return { group: "mcp", server: matched };
    const server = rest.includes("_") ? rest.slice(0, rest.indexOf("_")) : rest;
    if (server === "steery") return { group: "mcp" };
    return server ? { group: "mcp", server } : { group: "mcp" };
  }
  const lower = tool.toLowerCase();
  if (["bash", "shell", "sh", "zsh", "powershell", "run_command", "exec_command", "terminal"].includes(lower)) {
    return { group: "shell" };
  }
  if (["read", "read_file", "ls", "list_dir", "view_file"].includes(lower)) return { group: "files-read" };
  if (["edit", "write", "write_file", "edit_file", "multiedit", "apply_patch", "notebookedit"].includes(lower)) {
    return { group: "files-edit" };
  }
  if (["grep", "glob", "find", "search", "ast_grep"].includes(lower)) return { group: "search" };
  if (["web_search", "web_fetch", "fetch", "webfetch", "websearch"].includes(lower)) return { group: "web" };
  if (["browser", "playwright"].includes(lower)) return { group: "browser" };
  if (["task", "agent", "subagent", "spawn_agent"].includes(lower)) return { group: "agents" };
  if (["todo_write", "todowrite", "plan", "update_plan"].includes(lower)) return { group: "plan" };
  if (["ask", "ask_user", "askuserquestion"].includes(lower)) return { group: "ask" };
  if (lower.includes("bash") || lower.includes("shell") || lower.includes("command")) return { group: "shell" };
  if (lower.includes("grep") || lower.includes("glob") || lower.includes("search") || lower.includes("find")) return { group: "search" };
  if (lower.includes("edit") || lower.includes("write") || lower.includes("patch")) return { group: "files-edit" };
  if (lower.includes("read") || lower.includes("list")) return { group: "files-read" };
  return {};
}

function boundOutputTail(raw: string): string | undefined {
  const trimmed = raw.replace(/[\r\n]+$/, "");
  if (!trimmed.trim()) return undefined;
  if (Buffer.byteLength(trimmed, "utf8") <= CALL_OUTPUT_MAX) return trimmed;
  // Walk backwards to keep newest CALL_OUTPUT_MAX bytes without splitting UTF-16 surrogates.
  let bytes = 0;
  let cut = trimmed.length;
  for (let i = trimmed.length - 1; i >= 0; i--) {
    const code = trimmed.charCodeAt(i);
    let step = 1;
    let charBytes = 1;
    if (code >= 0xdc00 && code <= 0xdfff && i > 0 && highSurrogate(trimmed.charCodeAt(i - 1))) {
      step = 2;
      charBytes = 4;
    } else if (code >= 0x800) {
      charBytes = 3;
    } else if (code >= 0x80) {
      charBytes = 2;
    }
    if (bytes + charBytes > CALL_OUTPUT_MAX) break;
    bytes += charBytes;
    cut = i - (step - 1);
    if (step === 2) i--;
  }
  let slice = trimmed.slice(cut);
  const nl = slice.indexOf("\n");
  if (nl >= 0 && nl < 160 && nl + 1 < slice.length) slice = slice.slice(nl + 1);
  const clean = slice.replace(/^\r+/, "");
  return clean.trim() ? clean : undefined;
}

function extractPartialOutput(partial: unknown): string | undefined {
  if (typeof partial === "string") return boundOutputTail(partial);
  if (!partial || typeof partial !== "object") return undefined;
  const obj = partial as Record<string, unknown>;
  if (Array.isArray(obj.content)) {
    const chunks: string[] = [];
    for (const block of obj.content) {
      if (block && typeof block === "object" && "text" in block && typeof (block as Record<string, unknown>).text === "string") {
        chunks.push((block as Record<string, unknown>).text as string);
      }
    }
    if (chunks.length > 0) return boundOutputTail(chunks.join("\n"));
  }
  const direct = fieldStr(obj, ["output", "stdout", "stderr", "text", "status"]);
  if (direct) return boundOutputTail(direct);
  if (obj.details && typeof obj.details === "object") {
    const det = obj.details as Record<string, unknown>;
    const detText = fieldStr(det, ["output", "stdout", "stderr", "status", "message"]);
    if (detText) return boundOutputTail(detText);
  }
  return undefined;
}

/**
 * A background job a call waits on, by the harness's id for it: what it says now as last
 * seen ([`waitedOn`]) and when that changed, and what the `state` says, which follows at
 * most once per [`JOB_OUTPUT_EVERY_MS`] (LiveState's `jobs`).
 */
type Job = {
  id: string;
  label: string;
  since: number;
  seen?: string;
  seen_at?: number;
  output?: string;
  output_at?: number;
};

/** A call the conversation's agent was inside that ended, and when, by this process's clock. */
type Ended = { id: string; at: number };

/** The kinds of dialog LiveState names; any other of the harness's is `custom`. */
const DIALOG_KINDS = ["select", "confirm", "input", "editor", "custom"] as const;

/** A dialog of the harness's own waiting on its person. */
type Dialog = { kind: (typeof DIALOG_KINDS)[number]; title: string; since: number };

/**
 * A turn Steery's words began that ended, by this process's clock: the says it took as
 * Steery's, and whether its last answer stopped on an error it did not get past, with the
 * harness's line for it, where it gave one.
 */
type Settled = { began_at: number; at: number; says: string[]; failed: boolean; error?: string };

/**
 * Where a session stands in its turn, as one copy hands it to the copy that takes the
 * session over: read field by field, so a field this copy does not know is left behind
 * and one it lacks starts as at a session's start.
 */
type Kept = {
  reminded: boolean;
  turning: boolean;
  preparation: Preparation | undefined;
  began: number | undefined;
  retrying: boolean;
  /** While it waits to retry: the try that failed, as the harness said it (LiveState `retry`). */
  retry: Retry | undefined;
  continued: string | undefined;
  says: Say[];
  ours: string[];
  /** The says the turn running now took as Steery's, whatever came into it since. */
  turnSays: string[];
  /** The harness's line for the error the turn running now last stopped on, while it is not past it. */
  failure: string | undefined;
  settled: Settled[];
  calls: Call[];
  ended: Ended[];
  dialog: Dialog | null;
  /** The runtime said this session is told nothing of Steery: no skill block goes in. */
  untold: boolean;
};

/**
 * What the loader hands a copy as it starts: the context the harness last handed it where
 * it takes over a session already under way, and what the copy before it kept.
 */
type Carried = { ctx?: Context; kept?: unknown };

/**
 * A copy running in one session: stopped, it lets go of all it holds and says where the
 * session stands.
 */
type Running = { stop(): Promise<Kept> };

function restored(kept: unknown): Kept {
  const field = (name: string): unknown =>
    kept && typeof kept === "object" && name in kept ? (kept as Record<string, unknown>)[name] : undefined;
  const says = field("says");
  const ours = field("ours");
  const turnSays = field("turnSays");
  const failure = field("failure");
  const settled = field("settled");
  const continued = field("continued");
  const calls = field("calls");
  const ended = field("ended");
  const dialog = field("dialog");
  const turning = field("turning") === true;
  const preparation = field("preparation");
  const began = field("began");
  const retry = field("retry");
  return {
    reminded: field("reminded") === true,
    turning,
    preparation: isPreparation(preparation) ? preparation : undefined,
    began: typeof began === "number" ? began : undefined,
    retrying: field("retrying") === true,
    retry: isRetry(retry) ? retry : undefined,
    continued: typeof continued === "string" ? continued : undefined,
    says: Array.isArray(says) ? says.filter(isSay) : [],
    ours: Array.isArray(ours) ? ours.filter((one): one is string => typeof one === "string") : [],
    turnSays: Array.isArray(turnSays) ? turnSays.filter((one): one is string => typeof one === "string") : [],
    failure: typeof failure === "string" ? failure : undefined,
    settled: Array.isArray(settled) ? settled.filter(isSettled).slice(-SETTLED_KEPT) : [],
    calls: Array.isArray(calls) ? calls.filter(isCall) : [],
    ended: Array.isArray(ended) ? ended.filter(isEnded).slice(-ENDED_KEPT) : [],
    dialog: isDialog(dialog) ? dialog : null,
    untold: field("untold") === true,
  };
}

function isSay(one: unknown): one is Say {
  if (!one || typeof one !== "object") return false;
  const say = one as Record<string, unknown>;
  return (
    typeof say.id === "string" &&
    (say.throw === undefined || typeof say.throw === "string") &&
    Array.isArray(say.also) &&
    say.also.every((one) => typeof one === "string") &&
    typeof say.words === "string" &&
    (say.mode === "steer" || say.mode === "queue") &&
    typeof say.seen === "boolean" &&
    (say.queued_at === undefined || typeof say.queued_at === "number") &&
    (say.taken_at === undefined || typeof say.taken_at === "number") &&
    (say.running === undefined || typeof say.running === "boolean") &&
    (say.again === undefined || typeof say.again === "boolean") &&
    (say.starting === undefined || typeof say.starting === "number")
  );
}

/** Every say id a [`Say`]'s words answer for: its own, then those answered from it. */
function idsOf(say: Say): string[] {
  return [say.id, ...say.also];
}

/**
 * A turn the harness prepares and has not started (`agent_start`): from the words of the
 * say that starts it (`opener`) handed to an idle harness, or from its `before_agent_start`.
 * Steery's says its batch held (`says`) are taken only once it starts: omp drops a prompt
 * an abort lands on before then, after its `before_agent_start` too (omp 19
 * `#prepareAgentStart`). `busy` once the harness read busy with it: pi reads idle while it
 * prepares, so only a harness that read busy and reads idle again, with no start, dropped it.
 */
type Preparation = { opener?: string; says: string[]; busy: boolean };

function isPreparation(one: unknown): one is Preparation {
  if (!one || typeof one !== "object") return false;
  const it = one as Record<string, unknown>;
  return (
    (it.opener === undefined || typeof it.opener === "string") &&
    Array.isArray(it.says) &&
    it.says.every((id) => typeof id === "string") &&
    typeof it.busy === "boolean"
  );
}

/** omp 19 rejects `sendUserMessage` so where it dropped the words before a run took them. */
function isDropped(error: unknown): boolean {
  return error instanceof Error && error.name === "PromptDroppedError";
}

function isCall(one: unknown): one is Call {
  if (!one || typeof one !== "object") return false;
  const call = one as Record<string, unknown>;
  return (
    typeof call.id === "string" &&
    typeof call.tool === "string" &&
    typeof call.since === "number" &&
    (call.jobs === undefined || (Array.isArray(call.jobs) && call.jobs.every(isJob))) &&
    (call.told === undefined || typeof call.told === "number") &&
    Array.isArray(call.children) &&
    call.children.every(
      (child: unknown) =>
        !!child &&
        typeof child === "object" &&
        "id" in child &&
        typeof child.id === "string" &&
        "tool" in child &&
        typeof child.tool === "string",
    )
  );
}

function isEnded(one: unknown): one is Ended {
  if (!one || typeof one !== "object") return false;
  const ended = one as Record<string, unknown>;
  return typeof ended.id === "string" && typeof ended.at === "number";
}

function isSettled(one: unknown): one is Settled {
  if (!one || typeof one !== "object") return false;
  const settled = one as Record<string, unknown>;
  return (
    typeof settled.began_at === "number" &&
    typeof settled.at === "number" &&
    Array.isArray(settled.says) &&
    settled.says.every((say) => typeof say === "string") &&
    typeof settled.failed === "boolean" &&
    (settled.error === undefined || typeof settled.error === "string")
  );
}

function isJob(one: unknown): one is Job {
  if (!one || typeof one !== "object") return false;
  const job = one as Record<string, unknown>;
  const optional = (value: unknown, type: "string" | "number") => value === undefined || typeof value === type;
  return (
    typeof job.id === "string" &&
    typeof job.label === "string" &&
    typeof job.since === "number" &&
    optional(job.seen, "string") &&
    optional(job.seen_at, "number") &&
    optional(job.output, "string") &&
    optional(job.output_at, "number")
  );
}

/** The try a harness waits to retry, as LiveState `retry` says it. */
type Retry = { attempt: number; of?: number; error?: string };

function isRetry(one: unknown): one is Retry {
  if (!one || typeof one !== "object") return false;
  const retry = one as Record<string, unknown>;
  return (
    typeof retry.attempt === "number" &&
    (retry.of === undefined || typeof retry.of === "number") &&
    (retry.error === undefined || typeof retry.error === "string")
  );
}

/**
 * The try an `auto_retry_start` says failed: which it was, of how many, and the harness's
 * line for what went wrong, both harnesses naming them `attempt`, `maxAttempts` and
 * `errorMessage`. Nothing where it names no try.
 */
function retryOf(event: unknown): Retry | undefined {
  if (!event || typeof event !== "object") return undefined;
  const { attempt, maxAttempts, errorMessage } = event as Record<string, unknown>;
  if (typeof attempt !== "number" || !Number.isInteger(attempt) || attempt < 1) return undefined;
  const error = typeof errorMessage === "string" ? oneLine(errorMessage, RETRY_ERROR_MAX) : "";
  return {
    attempt,
    ...(typeof maxAttempts === "number" && Number.isInteger(maxAttempts) && maxAttempts > 0 ? { of: maxAttempts } : {}),
    ...(error ? { error } : {}),
  };
}

/** `text` on one line, its whitespace collapsed and its terminal styling gone, cut to `max` characters with `…`. */
function oneLine(text: string, max: number): string {
  const line = stripVTControlCharacters(text).replace(/\s+/g, " ").trim();
  const chars = [...line];
  return chars.length > max ? `${chars.slice(0, max - 1).join("")}…` : line;
}

/**
 * What omp's own job tile shows of the widget omp drew for a job (`state: "live"`), on one
 * line: its headline, else its newest spark value, else its meter, each after its label.
 * Once omp draws one, the lines its rules read move into this figure, and the widget's
 * `stage` keeps only the newest line they did not read, which stands still while they run.
 */
function figure(widget: Record<string, unknown> | undefined): string | undefined {
  if (widget?.state !== "live") return undefined;
  const field = (one: unknown, key: string) =>
    one && typeof one === "object" ? (one as Record<string, unknown>)[key] : undefined;
  const text = (one: unknown) => (typeof one === "string" ? one.trim() : "");
  const line = (of: unknown, said: string, trend?: unknown) =>
    [text(field(of, "label")), said, text(field(trend, "text"))].filter(Boolean).join(" ");
  const headline = text(field(widget.headline, "text"));
  if (headline) return line(widget.headline, headline, field(widget.headline, "trend"));
  for (const block of Array.isArray(widget.blocks) ? widget.blocks : []) {
    const values = field(block, "values");
    const said =
      field(block, "kind") === "spark" && Array.isArray(values) && values.length > 0
        ? text(field(block, "last"))
        : field(block, "kind") === "meter"
          ? text(field(block, "text"))
          : "";
    if (said) return line(block, said);
  }
  return undefined;
}

/**
 * Puts on a `wait` call the jobs omp reports it waiting on that still run, oldest first, at
 * most [`JOBS_KEPT`]: each one's start as first seen, and what it says now, as omp's own
 * tile shows it: the [`figure`] of the widget omp drew for it, then its stage, a sub-agent's
 * or the newest line of a command's its widget's rules did not read. The figure leads, so a
 * line cut at its end keeps what moves. A change of jobs reaches the `state` at once, a
 * change of output alone at most once per [`JOB_OUTPUT_EVERY_MS`]. Whether what the `state`
 * says of the call changed.
 */
function waitedOn(call: Call, reported: unknown[], now: number): boolean {
  const before = call.jobs ?? [];
  const known = new Map(before.map((job) => [job.id, job]));
  const jobs: Job[] = [];
  for (const one of reported) {
    if (!one || typeof one !== "object") continue;
    const job = one as Record<string, unknown>;
    if (job.status !== "running" || typeof job.id !== "string") continue;
    const widget = job.widget && typeof job.widget === "object" ? (job.widget as Record<string, unknown>) : undefined;
    const said = [figure(widget), widget?.stage ?? job.stage]
      .map((part) => (typeof part === "string" ? oneLine(part, JOB_OUTPUT_MAX) : ""))
      .filter((part) => part !== "");
    const seen = said.length > 0 ? oneLine(said.join(" · "), JOB_OUTPUT_MAX) : undefined;
    const old = known.get(job.id);
    jobs.push({
      id: job.id,
      label: oneLine(str(job.label), JOB_LABEL_MAX),
      since: old?.since ?? now - (typeof job.durationMs === "number" ? job.durationMs : 0),
      seen,
      seen_at: seen === undefined ? undefined : old?.seen === seen ? old.seen_at : now,
      output: old?.output,
      output_at: old?.output_at,
    });
  }
  jobs.sort((a, b) => a.since - b.since);
  jobs.splice(JOBS_KEPT);
  const same =
    jobs.length === before.length &&
    jobs.every((job, at) => job.id === before[at]?.id && job.label === before[at]?.label);
  let told = false;
  if (!same || now - (call.told ?? 0) >= JOB_OUTPUT_EVERY_MS) {
    for (const job of jobs) {
      if (job.output === job.seen) continue;
      job.output = job.seen;
      job.output_at = job.seen_at;
      told = true;
    }
  }
  if (told) call.told = now;
  call.jobs = jobs.length > 0 ? jobs : undefined;
  return !same || told;
}

function isDialog(one: unknown): one is Dialog {
  if (!one || typeof one !== "object") return false;
  const dialog = one as Record<string, unknown>;
  return (
    DIALOG_KINDS.some((kind) => kind === dialog.kind) &&
    typeof dialog.title === "string" &&
    typeof dialog.since === "number"
  );
}

/**
 * Where each session pi is reloading stood, by its id. pi's `/reload` tears this copy down
 * and builds another over the same conversation, and the loader that would carry one over
 * is built anew with it; so the copy going leaves it on the process, and the copy that
 * starts next takes it, once.
 */
function reloading(): Map<string, Kept> {
  const shared = globalThis as unknown as Record<symbol, Map<string, Kept> | undefined>;
  const key = Symbol.for("steery.reloading");
  shared[key] ??= new Map();
  return shared[key];
}

function str(value: unknown): string {
  return typeof value === "string" ? value : "";
}

export const surfaces = {
  // The pick a run the runtime starts was given, beside pi's own `--model` and
  // `--thinking`, which pi may resolve to something else: checked as the run's words
  // come in (`input`, below). pi refuses a flag nobody registered before anything
  // starts, which is the runtime's sign this copy is absent. omp is given none: the
  // runtime checks a pick against omp's own catalog before the run starts.
  // `steery-bare`, in both: a bare run ([`bare`]).
  flags: [
    ...(HARNESS === "pi"
      ? [
          { name: "steery-model", description: "The model that Steery's runtime picked", type: "string" as const },
          { name: "steery-thinking", description: "The thinking level that Steery's runtime picked", type: "string" as const },
        ]
      : []),
    { name: "steery-bare", description: "A bare run: no skill block or MCP entry of Steery's", type: "boolean" as const },
  ],
};

export default function steery(pi: Api, carried: Carried = {}): Running {
  // Per conversation. pi builds this again for every session it replaces the last one
  // with and at every `/reload` ([`reloading`]), and omp for every session it runs, a
  // sub-agent's included; the loader builds it again for a session already under way,
  // carrying on from what the copy before kept.
  const kept = restored(carried.kept);
  // Whether this turn was already reminded to go on: it begins again at every turn the
  // person starts.
  let reminded = kept.reminded;
  // The context the harness last handed a handler: the one the door speaks through.
  let live: Context | undefined;
  // Steery's skill block for every turn's system prompt, read as the session begins.
  let skill: string | undefined;
  // Once a moment's answer says the runtime tells this session nothing of Steery (a chat's),
  // it stays so: no skill block goes into its system prompt.
  let untold = kept.untold;
  // The turn `before_agent_start` prepares, until it runs. omp calls the handler again for
  // the same turn where its own system prompt changed while the handler ran, and gives up
  // after a few such calls: the turn is answered as it was the first time, at once.
  let preparing: { prompt: unknown; answer: Promise<Frame | undefined> } | undefined;
  // omp mutates its SessionManager in place before announcing a switch. Keep the
  // identity this copy took up, not another read through that mutable object.
  let sessionId: string | undefined;
  const sessionIdOf = (ctx: Context | undefined): string | undefined => {
    try {
      return ctx?.sessionManager.getSessionId();
    } catch {
      return undefined;
    }
  };
  const inSession = (id: string | undefined): boolean =>
    !ending && id !== undefined && sessionId === id && sessionIdOf(live) === id;
  const self = {};
  /** Pending background timers and immediates owned by this copy: cancelled on shutdown, stop, or switch. */
  const bgTimers = new Set<ReturnType<typeof setTimeout>>();
  const bgImmediates = new Set<ReturnType<typeof setImmediate>>();
  const bgTimeout = (fn: () => void, ms: number): ReturnType<typeof setTimeout> => {
    const timer = setTimeout(() => {
      bgTimers.delete(timer);
      fn();
    }, ms);
    timer.unref?.();
    bgTimers.add(timer);
    return timer;
  };
  const bgClearTimeout = (timer: ReturnType<typeof setTimeout> | undefined) => {
    if (!timer) return;
    clearTimeout(timer);
    bgTimers.delete(timer);
  };
  const bgImmediate = (fn: () => void): ReturnType<typeof setImmediate> => {
    const immediate = setImmediate(() => {
      bgImmediates.delete(immediate);
      fn();
    });
    immediate.unref?.();
    bgImmediates.add(immediate);
    return immediate;
  };

  /**
   * Words handed over through the door, until the harness is seen holding them: the throw
   * whose words they are, where an aim's, the say they went in under once handed, and the
   * answer they will be said with.
   */
  const pending: {
    words: string;
    throw: string | undefined;
    handed: boolean;
    say?: Say;
    said: Promise<Said>;
    answer(said: Said): void;
  }[] = [];
  // A turn the harness is preparing — from `before_agent_start` to `agent_start` — reads
  // as idle, and words handed over then would start a turn of their own beside it: they
  // wait until it runs, and go in as words steered into it.
  let starting: PromiseWithResolvers<void> | undefined;
  const begun = () => {
    starting?.resolve();
    starting = undefined;
  };
  // pi refuses any words while it compacts — before its `input` event, and through this
  // API silently — so words handed over then would be lost: they wait until it is done,
  // and are refused `harness-busy` if it is not done in time ([`HELD_WITHIN_MS`]). Words
  // wait the same while Steery's own compaction runs in either harness ([`compact`]).
  let compacting: PromiseWithResolvers<void> | undefined;
  let compactTimer: ReturnType<typeof setTimeout> | undefined;
  const compacted = () => {
    bgClearTimeout(compactTimer);
    compactTimer = undefined;
    compacting?.resolve();
    compacting = undefined;
  };
  /**
   * pi's compaction is over for words once pi takes them again. A compaction its person
   * asked for (`manual`) refuses words until its `session_compact` handlers have returned
   * (pi 1.0.0 `AgentSession.compact` clears its state after them), so that one is over once
   * pi reads idle; one pi started inside a run (`threshold`, `overflow`) queues words into
   * that run, and is over at once.
   */
  const piCompacted = (ctx: Context, reason: unknown) => {
    if (reason === "threshold" || reason === "overflow") {
      compacted();
      return;
    }
    const gate = compacting;
    if (!gate) return;
    bgClearTimeout(compactTimer);
    compactTimer = undefined;
    const over = (late: boolean) => {
      compactTimer = undefined;
      if (ending || compacting !== gate || live !== ctx) return;
      let idleNow: boolean | undefined;
      try {
        idleNow = ctx.isIdle?.();
      } catch {
        // The harness retired this context on session replacement or reload.
        compacted();
        return;
      }
      if (idleNow !== false) {
        compacted();
        if (late) noteState();
      } else {
        compactTimer = bgTimeout(() => over(true), 10);
      }
    };
    over(false);
  };
  /**
   * Steery's own compaction while its ask waits on the harness ([`compact`]): the ask, the
   * marker its `customInstructions` carry, the summary and cut the hook hands the harness,
   * and whether the harness wrote it.
   */
  let ownCompaction: { id: string; marker: string; summary: string; cut: string; seen: boolean } | undefined;
  /**
   * omp: why it compacts on its own (`threshold`, `overflow`, `idle`, `incomplete`), from
   * its `auto_compaction_start` to its `auto_compaction_end`. omp says no reason at its
   * `session_before_compact`; every compaction it starts on its own and offers that hook
   * is announced first (v18.10.4 `session-maintenance.ts`), so one not announced was asked
   * for: `/compact`, rpc `compact`, or an extension's `compact`, as pi says `manual` too.
   */
  let autoCompaction: { reason?: string } | undefined;
  /**
   * omp: a compaction it was asked for — `/compact`, rpc `compact` or another extension's,
   * Steery's own aside ([`compacting`]) — from its `session_before_compact` to its
   * `session_compact`. omp tells an extension nothing of one that fails (its
   * `manual_compaction_end` goes to its own listeners only, v18.16.0), so one is over too
   * once omp takes words or starts a run again.
   */
  let askedCompaction = false;
  /**
   * The cause last written ([`COMPACTION`]), until a compaction or a message is written
   * after it: omp offers `session_before_compact` again for each method it tries
   * (v18.10.4), and the entry already stands before the compaction to come.
   */
  let causeWritten: string | undefined;

  /**
   * The harness wrote these words into the conversation as the person's message: the say
   * being written is taken, if nothing took it sooner ([`took`]).
   */
  const taken = (text: unknown) => {
    if (typeof text !== "string") return;
    if (writing && writing.words === text.trim()) took(writing);
    writing = undefined;
  };
  /** The say whose words the harness is writing now, from `message_start` to `message_end`. */
  let writing: Say | undefined;

  /**
   * Steery's own words, put in through `say` and kept by the say's id until the harness is
   * seen taking them as input (`seen` once a batch held them, dropped once their message
   * goes into the transcript): what tells a turn Steery started from one its person did.
   */
  const says: Say[] = kept.says;
  /** A say's answer: when the harness held its words, and took them, as far as it has. */
  const saidOf = (say: Say): Said => ({
    ok: {
      ...(say.queued_at !== undefined ? { queued_at: say.queued_at } : {}),
      ...(say.taken_at !== undefined ? { taken_at: say.taken_at } : {}),
    },
  });
  /** Says asked again while the harness holds their words, by say id: answered once taken, or let go. */
  const takes = new Map<string, ((said: Said) => void)[]>();
  /**
   * Say what became of `say`'s words to everything waiting on them: its first ask, its asks
   * again, and the answer remembered for its ids ([`addressed`]). A refusal is forgotten
   * there, so the next ask of the say acts afresh.
   */
  const settleSay = (say: Say, said: Said) => {
    for (const one of pending.filter((one) => one.say === say)) one.answer(said);
    const answered = sessionId === undefined ? undefined : answeredIn(sessionId);
    for (const id of idsOf(say)) {
      if (answered?.has(id)) {
        if ("refused" in said) answered.delete(id);
        else answered.set(id, Promise.resolve(said));
      }
      for (const waiter of takes.get(id) ?? []) waiter(said);
      takes.delete(id);
    }
  };
  /** The harness holds `say`'s words now: queued into its turn, or a turn starting with them. */
  const queued = (say: Say) => {
    if (say.queued_at !== undefined) return;
    say.queued_at = Date.now();
    for (const one of pending.filter((one) => one.say === say)) one.answer(saidOf(say));
  };
  /**
   * The harness took `say`'s words into its turn now: the run of a turn whose batch held
   * them started ([`started`]), or their message was written (`message_start`,
   * `message_end`). The first is their time.
   */
  const took = (say: Say) => {
    if (say.taken_at !== undefined) return;
    say.taken_at = Date.now();
    say.queued_at ??= say.taken_at;
    settleSay(say, saidOf(say));
  };
  /**
   * The harness let `say`'s words go without taking them: nothing of them is in. `word`
   * says why: `not-taken` where its turn ended and its queue let them go, which the runtime
   * hands again once; `model-missing` or `signed-out` where it threw before it took them
   * ([`unstarted`]), which goes back to the person.
   */
  const lost = (say: Say, word: "not-taken" | Unready["word"], error: string) => {
    if (says.includes(say)) says.splice(says.indexOf(say), 1);
    settleSay(say, { refused: word, error });
  };
  /**
   * The says a force is aborting a turn for now, with what it answers: their words wait on
   * that abort, never let go meanwhile ([`strand`]), and a second force of one waits on the
   * first, never aborting the turn that is taking them.
   */
  const forcing = new Map<Say, Promise<Said>>();
  /**
   * The says whose words began the stretch of the turn running now: none where its person
   * started it, or put words of their own into it. The one turn a `stop` may stop is the
   * stretch of the say it names.
   */
  let ours = new Set<string>(kept.ours);
  /**
   * The says the turn running now took as Steery's — that began it, or went on with it
   * while it was Steery's — whatever came into it since: the turn each of them began, as
   * the door's `state` names it, and the run its aim reports.
   */
  let turnSays = new Set<string>(kept.turnSays);
  /** A turn began, and the input it began with is still to be read. */
  let opening = false;
  /** The reminder this conversation's stop hook last asked omp to go on with. */
  let continued: string | undefined = kept.continued;

  /** Steery's says among a batch of input, and whether anything else is in it: the person's. */
  const whose = (batch: string): { mine: Say[]; theirs: boolean } => {
    let rest = `\n\n${batch.trim()}\n\n`;
    const mine = says.filter((one) => rest.includes(`\n\n${one.words}\n\n`));
    for (const one of mine) rest = rest.replace(`\n\n${one.words}\n\n`, "\n\n");
    return { mine, theirs: rest.trim() !== "" };
  };

  /**
   * Input the harness is taking now, and so whose the turn's stretch is: words of the
   * person's make it theirs; Steery's words that open a turn, or follow one that has done
   * its work (`queue`), begin a stretch of Steery's; Steery's words steered into a turn
   * join whoever's it is, so a turn of the person's never becomes Steery's to stop. Steery's
   * words are taken now, or, in a turn still being prepared, once its run starts ([`started`]).
   */
  const heard = ({ mine, theirs }: { mine: Say[]; theirs: boolean }) => {
    const began = opening;
    opening = false;
    for (const one of mine) {
      one.seen = true;
      if (preparation) preparation.says.push(one.id);
      else took(one);
    }
    if (theirs) ours = new Set();
    else if (began || mine.some((one) => one.mode === "queue")) ours = new Set(mine.flatMap(idsOf));
    else if (ours.size > 0) for (const id of mine.flatMap(idsOf)) ours.add(id);
    for (const id of ours) turnSays.add(id);
  };

  // Inside a turn from `before_agent_start` until its run is over (`agent_settled`, or an
  // `agent_end` that does not go on by itself), or until the harness drops the turn it
  // prepares ([`unprepared`]): the harness reads as idle while it prepares one, and between
  // the runs it goes on with, and the door must not.
  let turning = kept.turning;
  /** The turn the harness prepares and has not started, where it prepares one. */
  let preparation = kept.preparation;
  /** When the turn running now began. */
  let began = kept.began;
  /**
   * omp's runs started (`agent_start`) whose `agent_end` is still to come, and how many of
   * those ends belong to a stretch an abort already ended ([`prepare`]): omp says an aborted
   * run's `agent_end` only after it prepared, or even started, the run of the words left
   * queued at the abort.
   */
  let openRuns = 0;
  let endsOfOver = 0;
  /**
   * The harness's line for the error the turn running now last stopped on, `""` where it
   * gave none, until an answer gets past it: the turn failed where it ends so.
   */
  let failure: string | undefined = kept.failure;
  /** How the turn's last answer stopped, as the harness said it: what its `Stop` document carries. */
  let stopped: { stop_reason?: string; error_message?: string } | undefined;
  /** A settle's answer kept the turn running now going once: what its `Stop` document says (`continued`). */
  let keptGoing = false;
  /** Steery's turns that ended lately, oldest first, at most [`SETTLED_KEPT`]. */
  const settled: Settled[] = kept.settled;
  // omp waits between its own retries after `agent_end` and reads as idle meanwhile; it
  // goes on by itself (`auto_retry_start` to `auto_retry_end`). pi's run is not over
  // until `agent_settled`, retries included.
  let retrying = kept.retrying;
  /** While it waits to retry: the try that failed ([`retryOf`]). */
  let retry = kept.retry;
  /** pi: this run's overflow recovery failed, so it settles with its context full. */
  let overflowed = false;
  /** The calls the agent is inside, by id, oldest first: what the conversation waits on. */
  const calls = new Map<string, Call>(kept.calls.map((call) => [call.id, call]));
  /** The calls it was inside that ended lately, oldest first, at most [`ENDED_KEPT`]. */
  const ended: Ended[] = kept.ended;
  /** A dialog of the harness's own waiting on its person. */
  let dialog: Dialog | null = kept.dialog;

  /**
   * Whether the conversation can take words with no turn running and none waiting to go
   * in; unknown from a harness without the two questions. Words handed to start a turn wait
   * in the harness until it takes them — omp's first turn in a process waits for its MCP
   * servers — and it reads idle meanwhile: not idle while it holds them, for at most
   * [`STARTING_WITHIN_MS`].
   */
  const idle = (ctx: Context): boolean | undefined => {
    if (turning || retrying) return false;
    const now = Date.now();
    if (says.some((say) => say.starting !== undefined && say.taken_at === undefined && now - say.starting < STARTING_WITHIN_MS)) {
      return false;
    }
    const running = ctx.isIdle?.();
    const queued = ctx.hasPendingMessages?.();
    if (running === undefined || queued === undefined) return undefined;
    return running && !queued;
  };

  /**
   * Whether somebody is typing at the conversation's input line: it holds words. A
   * session nobody can type into has nobody typing; one that cannot say is unknown.
   */
  const typing = (ctx: Context): boolean | undefined => {
    if (ctx.hasUI === false) return false;
    try {
      const text = ctx.ui?.getEditorText?.();
      return typeof text === "string" ? text.trim() !== "" : undefined;
    } catch {
      return undefined;
    }
  };

  /**
   * Whether words that may go in only while nothing else would — Steery's own nobody
   * asked for now, another member's, a reviewed answer — may go in now: no turn, nothing
   * queued, nobody typing at the input line, no turn being prepared and no compaction,
   * read as they are handed over.
   */
  const quiet = (ctx: Context): boolean => idle(ctx) === true && typing(ctx) === false && !starting && !compacting;

  /**
   * The session's model as Steery names it, `<provider>/<id>`, and how hard it thinks: a
   * pick's answer as read back. A field the harness does not say is absent.
   */
  const current = (ctx: Context): { model?: string; thinking?: string } => {
    let model: Model | undefined;
    try {
      model = ctx.models?.current?.() ?? ctx.model;
    } catch {
      // A retired context says nothing of its model.
    }
    let thinking: string | undefined;
    try {
      thinking = pi.getThinkingLevel?.() ?? undefined;
    } catch {
      // A harness not yet running its actions says nothing of it.
    }
    return {
      ...(model ? { model: `${model.provider}/${model.id}` } : {}),
      ...(thinking === undefined ? {} : { thinking }),
    };
  };

  /** What the harness runs past a turn now; nothing from one that cannot say. */
  const snapshot = (ctx: Context) => {
    try {
      return ctx.getAsyncJobSnapshot?.();
    } catch {
      return undefined;
    }
  };

  /**
   * How much background work runs in this process past its turns: the jobs running, and
   * their results waiting to be told or being told. Ended with the process, so a process
   * with any is never ended for being idle (LiveState `jobs`).
   */
  const jobs = (ctx: Context): number => {
    const now = snapshot(ctx);
    return (
      (Array.isArray(now?.running) ? now.running.length : 0) +
      (now?.delivery?.queued ?? 0) +
      (now?.delivery?.delivering ? 1 : 0)
    );
  };

  /** What the conversation is doing now: a LiveState (§4.3), its unknowns absent. */
  const stateNow = (ctx: Context, forHello = false): Record<string, unknown> => {
    const known = (field: string, value: boolean | number | undefined) =>
      value === undefined ? {} : { [field]: value };
    const osc = led(ctx) ? undefined : osc7501();
    const statuses = !forHello && takesProgramStatus && osc ? osc.snapshot() : [];
    const running = Math.max(jobs(ctx), osc ? osc.activeChildCount() : 0);
    return {
      ...(turning && began !== undefined ? { turn: { began_at: began, says: [...turnSays] } } : {}),
      ...known("idle", idle(ctx)),
      ...known("pending", ctx.hasPendingMessages?.()),
      ...known("typing", typing(ctx)),
      // Every compaction the harness runs: pi's from `session_before_compact` on
      // ([`compacting`]), omp's on its own and asked for, and Steery's own in either.
      compacting: compacting !== undefined || autoCompaction !== undefined || askedCompaction,
      retrying,
      ...(retry ? { retry } : {}),
      ...(running > 0 ? { jobs: running } : {}),
      ...current(ctx),
      ...known("context_left", left(ctx)),
      calls: [...calls.values()].map(({ id, tool, since, group, server, detail, about, output, output_at, children, jobs }) => ({
        id,
        tool,
        since,
        ...(!forHello && takesCallDetails && group ? { group } : {}),
        ...(!forHello && takesCallDetails && server ? { server } : {}),
        ...(!forHello && takesCallDetails && detail ? { detail } : {}),
        ...(!forHello && takesCallDetails && about ? { about } : {}),
        ...(!forHello && takesCallDetails && output ? { output } : {}),
        ...(!forHello && takesCallDetails && output_at !== undefined ? { output_at } : {}),
        children: !forHello && takesCallDetails
          ? children
          : children.map(({ id: cid, tool: ctool }) => ({ id: cid, tool: ctool })),
        ...(jobs ? { jobs: jobs.map(({ label, since, output, output_at }) => ({ label, since, output, output_at })) } : {}),
      })),
      ended,
      ...(dialog ? { dialog } : {}),
      settled,
      ...(statuses.length > 0 ? { statuses } : {}),
    };
  };

  // The door: one WebSocket to the runtime, dialed again whenever it drops, for as long as
  // this copy holds the conversation here (`wanted`).
  let door: WebSocket | undefined;
  /** The runtime accepted this copy's `hello` on the door open now. */
  let welcomed = false;
  /** The runtime welcomed this door with `program_status: true`: it reads `LiveState.statuses`. */
  let takesProgramStatus = false;
  /** The runtime welcomed this door with `dialog: true`: it relays extension UI dialogs as cards. */
  let takesDialog = false;
  /** The runtime welcomed this door with `call_details: true`: it reads rich `LiveCall` fields. */
  let takesCallDetails = false;
  /** Event waiters woken immediately on state/turn changes so stop/force avoid 50 ms polling. */
  const turnWaiters = new Set<() => void>();
  const notifyTurnWaiters = () => {
    if (turnWaiters.size === 0) return;
    for (const wake of [...turnWaiters]) {
      turnWaiters.delete(wake);
      wake();
    }
  };
  const waitTurnChange = (maxMs: number): Promise<void> =>
    new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(timer);
        turnWaiters.delete(done);
        resolve();
      };
      const timer = setTimeout(done, maxMs);
      timer.unref?.();
      turnWaiters.add(done);
    });
  /** How long a dialog waits for a connecting door's welcome before falling back. */
  const DIALOG_WELCOME_WAIT_MS = 2_000;
  /** Waiters notified when the door welcomes or becomes unheard. */
  const welcomeWaiters = new Set<() => void>();
  type PendingDialog = {
    id: string;
    kind: Dialog["kind"];
    title: string;
    since: number;
    prompt: DialogPrompt;
    timeoutMs: number | undefined;
    settle: (reply: DialogReply) => void;
    cancel: () => void;
  };
  /** Extension UI dialogs currently waiting for a card answer over the door. */
  const pendingDialogs = new Map<string, PendingDialog>();
  /** Wrapped `ctx.ui` target and its original methods, restored on stop/shutdown. */
  let wrappedUi:
    | {
        target: Ui;
        select: Ui["select"];
        confirm: Ui["confirm"];
        input: Ui["input"];
        editor: Ui["editor"];
      }
    | undefined;
  /** In pi, PreToolUse cues stashed by `toolCallId` and delivered on `tool_result`. */
  const pendingPreCues = new Map<string, string>();
  /** Unsubscribe handle for the process-global OSC 7501 stdout tap. */
  let stopOsc: (() => void) | undefined;
  let wanted = false;
  /** This copy is letting go: the runtime's asks are refused `ending`. */
  let ending = false;
  /** The runtime could not read this copy's hello (4400): it dials no more until the harness starts it again. */
  let unheard = false;
  let redial: NodeJS.Timeout | undefined;
  let backoff = REDIAL_MIN_MS;
  /** A dial failed before the runtime welcomed one: pi's own connection to Steery's tools may have failed too. */
  let missed = false;
  /** Moments sent on the door open now that the runtime has not answered. */
  const inflight = new Map<string, Moment>();
  /**
   * This copy's settles still waiting for the runtime: answered nothing when the door
   * drops. A moment's waiter is the process's ([`moments`]): the moment goes again on the
   * next door, and its answer may yet arrive within its bound.
   */
  const settling = new Set<string>();
  /** The `state` last sent, when, and the one going out next. */
  let stateSent = "";
  let stateAt = 0;
  let stateTimer: NodeJS.Timeout | undefined;
  let looking: NodeJS.Timeout | undefined;
  /**
   * The entries this door sends, where the runtime's welcome asked for them: the session
   * they are of, the id of the last one sent (the runtime's `after` at first), how many of
   * the harness's entries that was, and whether a send runs or should run again.
   */
  let stream:
    | { session: string; after: string | undefined; sent: number; sending: boolean; again: boolean; opened: boolean }
    | undefined;
  let entriesTimer: NodeJS.Timeout | undefined;

  const send = (frame: Frame): boolean => {
    if (!door || door.readyState !== 1) return false;
    try {
      door.send(JSON.stringify(frame));
      return true;
    } catch {
      return false;
    }
  };

  /**
   * The runtime's answer to the frame sent under `id`, or nothing once `ms` passed. Nothing
   * at once where no door is open or opening.
   */
  const awaited = (id: string, ms: number): Promise<Frame | undefined> => {
    if (!door) return Promise.resolve(undefined);
    const waiting = moments().waiting;
    const { promise, resolve } = Promise.withResolvers<Frame | undefined>();
    const timer = setTimeout(() => {
      waiting.delete(id);
      resolve(undefined);
    }, ms);
    timer.unref?.();
    waiting.set(id, (frame) => {
      clearTimeout(timer);
      waiting.delete(id);
      resolve(frame);
    });
    return promise;
  };

  /** Send a moment on the door, or keep it for the next one. */
  const post = (one: Moment) => {
    if (welcomed && send({ t: "moment", id: one.id, event: one.event, document: one.document })) {
      inflight.set(one.id, one);
    } else {
      keep(one);
    }
  };

  /** Say one moment happened, its hook document as the harness gave it: its id is what its answer comes back under. */
  const moment = (event: string, doc: Record<string, unknown>): string => {
    const id = nextId();
    post({ id, event, document: doc });
    return id;
  };

  /** The words a moment's or a settle's answer has for the agent: `ok.say`, where it says any. */
  const sayOf = (answered: Frame | undefined): string | undefined => {
    const ok = answered?.ok;
    const say = ok && typeof ok === "object" && "say" in ok ? ok.say : undefined;
    return typeof say === "string" && say.trim() ? say : undefined;
  };

  /** Whether a moment's answer says the runtime tells this session nothing of Steery: `ok.quiet`. */
  const quietOf = (answered: Frame | undefined): boolean => {
    const ok = answered?.ok;
    return !!ok && typeof ok === "object" && "quiet" in ok && ok.quiet === true;
  };

  /**
   * Words queued into a running turn that the harness let go unseen: no turn runs, nothing
   * waits to go in, and nothing took them ([`lost`]).
   */
  const strand = (ctx: Context) => {
    if (idle(ctx) !== true || starting || compacting) return;
    for (const say of says.filter((say) => say.running && !forcing.has(say) && say.queued_at !== undefined && say.taken_at === undefined)) {
      lost(say, "not-taken", "its turn ended, and its queue dropped the words");
    }
  };

  /**
   * The turn being prepared reads busy, or, read busy before, reads idle again with no run
   * started: the harness dropped it ([`unprepared`]). A harness that never read busy while
   * it prepared — pi — is never read as dropping one.
   */
  const dropping = (ctx: Context) => {
    if (!preparation) return;
    const reads = ctx.isIdle?.();
    if (reads === false) preparation.busy = true;
    else if (reads === true && preparation.busy) unprepared(ctx);
  };
  /**
   * The harness dropped the turn it prepared before its run started: the turn is over as
   * one that ran is ([`turnOver`]), stopped, with none of its batch's words in. Only the
   * say whose own words started it is let go, so the runtime hands them again; Steery's
   * words given to the harness's queue are not, while it may still hold them ([`strand`]).
   */
  const unprepared = (ctx: Context) => {
    const dropped = preparation;
    if (!dropped) return;
    preparation = undefined;
    preparing = undefined;
    for (const one of says.filter((one) => dropped.says.includes(one.id))) {
      one.seen = false;
      for (const id of idsOf(one)) turnSays.delete(id);
    }
    const opener = says.find((one) => one.id === dropped.opener && one.taken_at === undefined);
    if (opener) lost(opener, "not-taken", "the harness dropped its turn before it started");
    if (turning) {
      stopped ??= { stop_reason: "aborted" };
      turnOver(ctx);
    } else {
      begun();
      noteState();
    }
  };
  /**
   * omp rejected the words of `say` it was given with `error`: where it dropped them before
   * a run took them, they are let go `not-taken`, with the turn they would have started
   * ([`unprepared`]). Whether it did. omp says so only once that turn's setup is over, maybe
   * after the drop was read and the say handed again: words already let go are not these.
   */
  const droppedWith = (ctx: Context, say: Say, error: unknown): boolean => {
    if (!isDropped(error)) return false;
    if (say.taken_at !== undefined || !says.includes(say)) return true;
    if (preparation?.opener === say.id) unprepared(ctx);
    else lost(say, "not-taken", "the harness dropped its words before a turn took them");
    return true;
  };

  /** Cancel all background polling timers and immediates so no stale ctx callback can fire. */
  const clearBackground = () => {
    for (const timer of bgTimers) clearTimeout(timer);
    bgTimers.clear();
    for (const immediate of bgImmediates) clearImmediate(immediate);
    bgImmediates.clear();
    compactTimer = undefined;
    clearInterval(looking);
    looking = undefined;
    clearTimeout(stateTimer);
    stateTimer = undefined;
  };

  /** Send what the conversation is doing, where it changed since it was last sent. */
  const sendState = () => {
    stateTimer = undefined;
    const ctx = live;
    if (ending || !welcomed || !ctx) return;
    let state: string;
    try {
      dropping(ctx);
      strand(ctx);
      state = JSON.stringify(stateNow(ctx));
    } catch {
      // A context the harness already retired says nothing more.
      return;
    }
    if (state === stateSent) return;
    if (door?.readyState !== 1) return;
    try {
      door.send(`{"t":"state","state":${state}}`);
    } catch {
      return;
    }
    stateSent = state;
    stateAt = Date.now();
  };

  /**
   * The conversation's transcript, held open for writing while this process is in it: the
   * kernel then names the process in its conversation even while its door is down. It
   * writes nothing; `O_RDWR` neither creates nor truncates. Close-on-exec: without it every
   * command the harness runs inherits the descriptor, and a background job that outlives
   * the turn goes on holding a transcript it is in no conversation of. pi writes a new
   * session's file only at its first message, so each look tries again until it is open; a
   * session that moves lets go of the old one first.
   */
  let held: { file: string; fd: number } | undefined;
  /** The session ended here or moved onto a newer copy: nothing is held again. */
  let unheld = false;
  const unhold = () => {
    if (!held) return;
    try {
      closeSync(held.fd);
    } catch {
      // Already closed: nothing is held.
    }
    held = undefined;
  };
  const hold = (ctx: Context | undefined) => {
    if (unheld || !ctx) return;
    let file: string | undefined;
    try {
      file = ctx.sessionManager.getSessionFile?.();
    } catch {
      return;
    }
    if (held?.file === file) return;
    unhold();
    if (!file) return;
    try {
      held = { file, fd: openSync(file, constants.O_RDWR | O_CLOEXEC) };
    } catch {
      // Not written yet, or unreadable: the next look tries again.
    }
  };

  /** Something the state says may have changed: sent within [`STATE_EVERY_MS`]. */
  const noteState = () => {
    notifyTurnWaiters();
    if (ending) return;
    hold(live);
    noteEntries();
    if (stateTimer || !welcomed) return;
    stateTimer = setTimeout(sendState, Math.max(0, stateAt + STATE_EVERY_MS - Date.now()));
    stateTimer.unref?.();
  };
  /**
   * A call began or ended: the state goes now, unthrottled. The runtime forces a held steer
   * in once `calls` reads empty, so a call's end is read as it happens.
   */
  const sendStateNow = () => {
    notifyTurnWaiters();
    if (ending) return;
    hold(live);
    noteEntries();
    clearTimeout(stateTimer);
    sendState();
  };

  /** The harness may have appended entries: those not yet sent go on the next turn of the loop. */
  const noteEntries = () => {
    if (!stream || entriesTimer) return;
    entriesTimer = setTimeout(() => {
      entriesTimer = undefined;
      void sendEntries().catch(() => {});
    }, 0);
    entriesTimer.unref?.();
  };

  /** This door carries no entries: the copy cannot go on from where the runtime stands. */
  const lose = (why: string) => {
    stream = undefined;
    send({ t: "lost", why });
  };

  /**
   * Send the entries the harness appended after the last one sent (PROTOCOL.md §4.4).
   * Both harnesses keep every entry of the session in memory in the order they appended
   * it, the `session` header apart (`getEntries`), and write the same entries to the
   * transcript; the copy keeps none of its own. omp drops an entry it discards from that
   * list: where the last one sent is gone, the door says `lost`. A frame carries at most
   * [`RECORDS_MAX`] bytes of records and one entry larger goes as its id alone, which the
   * driver reads from the transcript. Frames go with a turn of the loop between them, so
   * a long session's first send never holds the harness up.
   */
  const sendEntries = async (): Promise<void> => {
    const one = stream;
    if (!one) return;
    if (one.sending) {
      one.again = true;
      return;
    }
    one.sending = true;
    try {
      do {
        one.again = false;
        await sendOnce(one);
      } while (one.again && stream === one);
    } finally {
      one.sending = false;
    }
  };

  const sendOnce = async (one: NonNullable<typeof stream>): Promise<void> => {
    const ctx = live;
    // A session that moved to another conversation sends nothing more on this door.
    if (!ctx || sessionIdOf(ctx) !== one.session) return;
    let entries: unknown[] | undefined;
    try {
      entries = ctx.sessionManager.getEntries?.();
    } catch {
      return;
    }
    if (!entries) return lose("this harness lists no entries");
    let from = one.sent;
    const known = one.after === undefined ? from === 0 : from > 0 && entryId(entries[from - 1]) === one.after;
    if (!known) {
      const at = entries.findIndex((entry) => entryId(entry) === one.after);
      if (at < 0) return lose(`the session holds no entry ${one.after}`);
      from = at + 1;
    }
    while (from < entries.length) {
      const records: string[] = [];
      let bytes = 0;
      let last = one.after;
      while (from < entries.length) {
        const entry = entries[from];
        const id = entryId(entry);
        if (id === undefined) {
          from++;
          continue;
        }
        let value: string | undefined;
        try {
          value = JSON.stringify(entry);
        } catch {
          value = undefined;
        }
        const named = JSON.stringify(id);
        const record =
          value === undefined || Buffer.byteLength(value) > RECORDS_MAX
            ? `{"id":${named}}`
            : `{"id":${named},"value":${value}}`;
        const size = Buffer.byteLength(record) + 1;
        if (records.length > 0 && bytes + size > RECORDS_MAX) break;
        records.push(record);
        bytes += size;
        from++;
        last = id;
      }
      if (records.length === 0) {
        one.sent = from;
        break;
      }
      const after = one.after === undefined ? "" : `"after":${JSON.stringify(one.after)},`;
      if (stream !== one || door?.readyState !== 1) return;
      try {
        door.send(`{"t":"entries",${after}"records":[${records.join(",")}]}`);
      } catch {
        return;
      }
      one.after = last;
      one.sent = from;
      one.opened = true;
      const { promise, resolve } = Promise.withResolvers<void>();
      const yieldTimer = setTimeout(resolve, 0);
      yieldTimer.unref?.();
      await promise;
      if (stream !== one) return;
    }
    // A connection's first frame says the feed is open even where nothing is new since
    // `welcome.entries.after`: the runtime reads silence as a copy that sends no entries.
    if (!one.opened && stream === one && door?.readyState === 1) {
      const after = one.after === undefined ? "" : `"after":${JSON.stringify(one.after)},`;
      try {
        door.send(`{"t":"entries",${after}"records":[]}`);
        one.opened = true;
      } catch {
        // The drop that follows ends this connection's feed.
      }
    }
  };

  /** The runtime welcomed this door with `live`: it takes the agent's messages as they are written. */
  let takesLive = false;
  /**
   * The assistant message being written: `message` its `timestamp`, omp's own identity of
   * it and the reply's from its first piece on; its newest form; and of each voice the text
   * this door has sent, and its length in Unicode scalar values.
   */
  let speaking:
    | {
        message: string;
        first_at: number;
        at: number;
        latest: unknown;
        /** How it stopped, once it ended: the end goes once all its text went. */
        stop?: string;
        forming?: string;
        agent: { text: string; count: number };
        thought: { text: string; count: number };
      }
    | undefined;
  let liveTimer: NodeJS.Timeout | undefined;
  let liveAt = 0;
  /** Messages that ended, oldest first, at most [`LIVE_ENDED_KEPT`]: their late pieces are dropped. */
  const liveEnded = new Set<string>();

  /** The message `id` is the one being written now; one that was before goes out first, whole. */
  const speak = (id: string, now: number): NonNullable<typeof speaking> => {
    const was = speaking;
    if (was?.message === id) return was;
    while (was && speaking === was && flushLive());
    speaking = { message: id, first_at: now, at: now, latest: undefined, agent: { text: "", count: 0 }, thought: { text: "", count: 0 } };
    return speaking;
  };

  /** The message changed: first token and end flush immediately; steady updates within [`LIVE_EVERY_MS`]. */
  const noteLive = () => {
    const one = speaking;
    if (!one) return;
    const urgent =
      (one.agent.count === 0 && one.thought.count === 0) ||
      one.stop !== undefined ||
      Date.now() >= liveAt + LIVE_EVERY_MS;
    if (urgent) {
      flushLive();
      return;
    }
    if (liveTimer) return;
    liveTimer = setTimeout(flushLive, Math.max(1, liveAt + LIVE_EVERY_MS - Date.now()));
    liveTimer.unref?.();
  };

  /**
   * Send what of the message being written changed since the last frame: each voice's text
   * from where it first differs from what was sent, and its end once all its text went.
   * Returns whether text was left for the next frame.
   */
  const flushLive = (): boolean => {
    clearTimeout(liveTimer);
    liveTimer = undefined;
    const one = speaking;
    if (!one || !takesLive) return false;
    const latest = one.latest;
    const content = latest && typeof latest === "object" && "content" in latest ? latest.content : undefined;
    const blocks: readonly unknown[] = Array.isArray(content) ? content : [];
    const last: unknown = blocks[blocks.length - 1];
    const forming =
      one.stop === undefined &&
      last &&
      typeof last === "object" &&
      "type" in last &&
      last.type === "toolCall" &&
      "name" in last &&
      typeof last.name === "string"
        ? last.name
        : undefined;
    // What the frame's other fields take, kept back from its parts' text.
    let room = LIVE_FRAME_MAX - 1024;
    let left = false;
    const parts: { voice: string; from: number; text: string }[] = [];
    for (const [voice, kind, field] of [
      ["thought", "thinking", "thinking"],
      ["agent", "text", "text"],
    ] as const) {
      const sent = one[voice];
      const now = voiced(blocks, kind, field);
      if (now === sent.text) continue;
      const same = shared(sent.text, now);
      const from = same === sent.text.length ? sent.count : scalars(now.slice(0, same));
      const rest = now.slice(same);
      const text = fitted(rest, room);
      if (text.length < rest.length) left = true;
      if (!text && rest) continue;
      room -= Buffer.byteLength(JSON.stringify(text));
      parts.push({ voice, from, text });
      one[voice] = { text: now.slice(0, same) + text, count: from + scalars(text) };
    }
    const end = one.stop !== undefined && !left ? { stop: one.stop } : undefined;
    if (parts.length === 0 && forming === one.forming && !end) return left;
    one.forming = forming;
    const sent = send({
      t: "live",
      message: one.message,
      at: one.at,
      first_at: one.first_at,
      ...(parts.length > 0 ? { parts } : {}),
      ...(forming ? { forming } : {}),
      ...(end ? { end } : {}),
    });
    if (!sent) {
      // No door took it: the next one's runtime starts the message from nothing.
      speaking = undefined;
      return false;
    }
    liveAt = Date.now();
    if (end) speaking = undefined;
    else if (left) noteLive();
    return left;
  };

  /** omp wrote more of an assistant message. Runs for every piece, so it only keeps the newest form. */
  const wrote = (message: unknown) => {
    if (!takesLive || !message || typeof message !== "object") return;
    if (!("role" in message) || message.role !== "assistant") return;
    if (!("timestamp" in message) || typeof message.timestamp !== "number") return;
    const id = String(message.timestamp);
    // omp hands extensions a message's end before the pieces it queued for them.
    if (liveEnded.has(id)) return;
    const now = Date.now();
    const one = speak(id, now);
    one.latest = message;
    one.at = now;
    noteLive();
  };

  /** An assistant message ended: its final text, then its end, go now. */
  const liveEnd = (message: { timestamp?: unknown; stopReason?: unknown }) => {
    if (!takesLive || typeof message.timestamp !== "number") return;
    const id = String(message.timestamp);
    if (liveEnded.has(id)) return;
    const now = Date.now();
    const one = speak(id, now);
    one.latest = message;
    one.at = now;
    one.stop = (typeof message.stopReason === "string" ? LIVE_STOPS[message.stopReason] : undefined) ?? "stop";
    liveEnded.add(id);
    for (const old of liveEnded) {
      if (liveEnded.size <= LIVE_ENDED_KEPT) break;
      liveEnded.delete(old);
    }
    flushLive();
  };

  /**
   * pi: the headers that name the conversation on every call to Steery's tools: its own,
   * or for a sub-agent its lead's with its own id beside it. A sub-agent whose lead
   * nothing names says nobody, and its calls are filed as any unnamed caller's: it is
   * never named as a conversation of its own.
   */
  const callerHeaders = (ctx: Context): Record<string, string> => {
    const own = ctx.sessionManager.getSessionId();
    if (!led(ctx)) return { "Steery-Harness": HARNESS, "Steery-External-Id": own };
    const lead = leadOf(ctx);
    return lead
      ? { "Steery-Harness": lead.harness, "Steery-External-Id": lead.external_id, "Steery-Sub-Agent": own }
      : {};
  };

  /**
   * A bare run (`--steery-bare`): its system prompt alone, with no skill block of Steery's,
   * and in pi its only tool the shell, with no MCP support.
   */
  const bare = (): boolean => pi.getFlag?.("steery-bare") === true;
  /** pi: whether this conversation gets Steery's MCP entry: not in a bare run. */
  const registers = (): boolean => REGISTERS && !bare();

  /**
   * Read workspace- and session-scoped Steery MCP settings from `STEERY_ISOLATED_MCP_CONFIG`
   * when set by the runtime. Fails closed whenever the variable is set: empty, unreadable,
   * corrupt, or invalid config never falls back to the unscoped staged MCP descriptor.
   */
  const scopedMcp = (): { entry: Record<string, unknown>; headers: Record<string, string> } => {
    const rawEnv = process.env.STEERY_ISOLATED_MCP_CONFIG;
    if (rawEnv === undefined) {
      return { entry: MCP, headers: {} };
    }
    const file = rawEnv.trim();
    if (!file) {
      throw new Error("STEERY_ISOLATED_MCP_CONFIG is set but empty");
    }
    const raw = readFileSync(file, "utf8").replace(/^\uFEFF/, "");
    const parsed = JSON.parse(raw) as {
      mcpServers?: { steery?: Record<string, unknown> };
    };
    const steery = parsed?.mcpServers?.steery;
    if (!steery || typeof steery !== "object" || Array.isArray(steery)) {
      throw new Error(`STEERY_ISOLATED_MCP_CONFIG (${file}) is missing object mcpServers.steery`);
    }
    const url = typeof steery.url === "string" ? steery.url.trim() : "";
    if (!url || !/^https?:\/\/\S+$/.test(url) || /^https?:\/\/(127\.0\.0\.1|localhost):0(?:[/?#]|$)/.test(url)) {
      throw new Error(`STEERY_ISOLATED_MCP_CONFIG (${file}) has invalid mcpServers.steery.url`);
    }
    const headers: Record<string, string> = {};
    if (steery.headers !== undefined) {
      if (!steery.headers || typeof steery.headers !== "object" || Array.isArray(steery.headers)) {
        throw new Error(`STEERY_ISOLATED_MCP_CONFIG (${file}) has non-object mcpServers.steery.headers`);
      }
      for (const [k, v] of Object.entries(steery.headers as Record<string, unknown>)) {
        if (!/^[A-Za-z0-9-]+$/.test(k) || typeof v !== "string" || /[\r\n\0]/.test(v)) {
          throw new Error(`STEERY_ISOLATED_MCP_CONFIG (${file}) has invalid header ${k}`);
        }
        headers[k] = v;
      }
    }
    const entry: Record<string, unknown> = { ...MCP, url };
    if (steery.timeout !== undefined && steery.timeout !== null) {
      if (typeof steery.timeout !== "number" || !Number.isInteger(steery.timeout) || steery.timeout < 0) {
        throw new Error(`STEERY_ISOLATED_MCP_CONFIG (${file}) has invalid mcpServers.steery.timeout`);
      }
      if (steery.timeout > 0) {
        entry.timeout = steery.timeout;
      }
    }
    return { entry, headers };
  };

  /**
   * pi: Steery's MCP entry for this conversation, with headers naming it. pi connects it
   * as the session starts, and a registration the same as the one it holds changes
   * nothing. Fails closed if `STEERY_ISOLATED_MCP_CONFIG` is set and invalid.
   */
  const register = (ctx: Context) => {
    if (!registers() || !pi.registerMcpServer) return;
    let scoped: { entry: Record<string, unknown>; headers: Record<string, string> };
    try {
      scoped = scopedMcp();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      process.stderr.write(`steery-refused: start-failed: ${msg.replace(/\s+/g, " ")}\n`);
      process.exit(1);
    }
    try {
      pi.registerMcpServer("steery", {
        ...scoped.entry,
        headers: { ...scoped.headers, ...callerHeaders(ctx) },
      });
    } catch {
      // The harness runs as without Steery's tools.
    }
  };

  /**
   * pi: connect Steery's tools again. A first connection that failed while the runtime
   * was away listed no tools, and one taken away hid them ([`reached`]): pi calls nothing
   * it does not list, so it never tries again by itself. A registration taken away and
   * given back connects at once. Given back a moment later, so pi sees two changes and
   * not one that changed nothing.
   */
  const reconnect = () => {
    if (!registers() || !pi.unregisterMcpServer) return;
    try {
      pi.unregisterMcpServer("steery");
    } catch {
      return;
    }
    bgTimeout(() => {
      if (live && !ending) register(live);
    }, 0);
  };

  const notifyWelcomeWaiters = () => {
    for (const wake of [...welcomeWaiters]) wake();
    welcomeWaiters.clear();
  };

  const syncPendingDialogState = () => {
    const active = pendingDialogs.values().next().value;
    dialog = active ? { kind: active.kind, title: active.title, since: active.since } : null;
    noteState();
  };

  const cancelPendingDialogs = () => {
    for (const one of [...pendingDialogs.values()]) {
      send({ t: "dialog_cancel", id: one.id });
      one.cancel();
    }
    pendingDialogs.clear();
  };

  const restoreUi = () => {
    if (!wrappedUi) return;
    const { target, select, confirm, input, editor } = wrappedUi;
    target.select = select;
    target.confirm = confirm;
    target.input = input;
    target.editor = editor;
    wrappedUi = undefined;
  };

  const waitForDialogCapability = async (signal?: AbortSignal): Promise<boolean> => {
    if (welcomed) return takesDialog;
    if (!wanted || unheard || ending || signal?.aborted) return false;
    return await new Promise<boolean>((resolve) => {
      let done = false;
      const finish = (ok: boolean) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        welcomeWaiters.delete(onWake);
        resolve(ok);
      };
      const onWake = () => finish(welcomed && takesDialog);
      const onAbort = () => finish(false);
      const timer = setTimeout(() => finish(welcomed && takesDialog), DIALOG_WELCOME_WAIT_MS);
      timer.unref?.();
      welcomeWaiters.add(onWake);
      signal?.addEventListener("abort", onAbort, { once: true });
    });
  };

  /**
   * Relay a headless Steery-started pi extension dialog (`select`, `confirm`, `input`, `editor`)
   * over the plugin door so Steery shows a card and returns the person's answer.
   */
  const relayDialog = async <T>(
    ctx: Context,
    kind: Dialog["kind"],
    prompt: DialogPrompt,
    defaultValue: T,
    opts: DialogOptions | undefined,
    parseReply: (reply: DialogReply) => T,
    fallback: () => Promise<T>,
  ): Promise<T> => {
    if (HARNESS !== "pi" || ctx.mode !== "rpc" || !process.env.STEERY_STARTED?.trim()) {
      return fallback();
    }
    if (ending || opts?.signal?.aborted) return defaultValue;
    if (!(await waitForDialogCapability(opts?.signal))) {
      if (ending || opts?.signal?.aborted) return defaultValue;
      return fallback();
    }
    if (ending || opts?.signal?.aborted) return defaultValue;

    const id = uuidv7();
    const timeoutMs =
      typeof opts?.timeout === "number" && Number.isFinite(opts.timeout) && opts.timeout > 0
        ? Math.floor(opts.timeout)
        : undefined;
    const since = Date.now();

    return await new Promise<T>((resolve) => {
      let finished = false;
      let timer: NodeJS.Timeout | undefined;
      const cleanup = () => {
        if (timer) clearTimeout(timer);
        opts?.signal?.removeEventListener("abort", onAbort);
        pendingDialogs.delete(id);
        syncPendingDialogState();
      };
      const finish = (value: T) => {
        if (finished) return;
        finished = true;
        cleanup();
        resolve(value);
      };
      const onAbort = () => {
        send({ t: "dialog_cancel", id });
        finish(defaultValue);
      };
      opts?.signal?.addEventListener("abort", onAbort, { once: true });
      if (timeoutMs !== undefined) {
        timer = setTimeout(() => {
          send({ t: "dialog_cancel", id });
          finish(defaultValue);
        }, timeoutMs);
        timer.unref?.();
      }
      pendingDialogs.set(id, {
        id,
        kind,
        title: prompt.title,
        since,
        prompt,
        timeoutMs,
        settle: (reply) => finish(parseReply(reply)),
        cancel: () => finish(defaultValue),
      });
      syncPendingDialogState();
      send({
        t: "dialog",
        id,
        prompt,
        ...(timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}),
      });
    });
  };

  /**
   * Wrap pi's shared `ctx.ui` dialog methods when Steery launched this process in headless RPC
   * mode (`STEERY_STARTED` set). Non-RPC and non-Steery runs pass straight through untouched.
   */
  const attachUi = (ctx: Context) => {
    if (HARNESS !== "pi" || ctx.mode !== "rpc" || !process.env.STEERY_STARTED?.trim()) return;
    let ui: Ui | undefined;
    try {
      ui = ctx.ui;
    } catch {
      return;
    }
    if (!ui || typeof ui !== "object") return;
    if (wrappedUi?.target === ui) return;
    restoreUi();
    const origSelect = ui.select?.bind(ui);
    const origConfirm = ui.confirm?.bind(ui);
    const origInput = ui.input?.bind(ui);
    const origEditor = ui.editor?.bind(ui);
    wrappedUi = {
      target: ui,
      select: ui.select,
      confirm: ui.confirm,
      input: ui.input,
      editor: ui.editor,
    };
    ui.select = (title, options, opts) =>
      relayDialog(
        ctx,
        "select",
        {
          kind: "select",
          title: str(title),
          options: Array.isArray(options) ? options.map((opt) => str(opt)) : [],
        },
        undefined,
        opts,
        (reply) => (reply.outcome === "value" && typeof reply.value === "string" ? reply.value : undefined),
        () => (origSelect ? origSelect(title, options, opts) : Promise.resolve(undefined)),
      );
    ui.confirm = (title, message, opts) =>
      relayDialog(
        ctx,
        "confirm",
        {
          kind: "confirm",
          title: str(title),
          ...(typeof message === "string" && message ? { message } : {}),
        },
        false,
        opts,
        (reply) => (reply.outcome === "confirmed" && typeof reply.confirmed === "boolean" ? reply.confirmed : false),
        () => (origConfirm ? origConfirm(title, message, opts) : Promise.resolve(false)),
      );
    ui.input = (title, placeholder, opts) =>
      relayDialog(
        ctx,
        "input",
        {
          kind: "input",
          title: str(title),
          ...(typeof placeholder === "string" && placeholder ? { placeholder } : {}),
        },
        undefined,
        opts,
        (reply) => (reply.outcome === "value" && typeof reply.value === "string" ? reply.value : undefined),
        () => (origInput ? origInput(title, placeholder, opts) : Promise.resolve(undefined)),
      );
    ui.editor = (title, prefill) =>
      relayDialog(
        ctx,
        "editor",
        {
          kind: "editor",
          title: str(title),
          ...(typeof prefill === "string" ? { prefill } : {}),
        },
        undefined,
        undefined,
        (reply) => (reply.outcome === "value" && typeof reply.value === "string" ? reply.value : undefined),
        () => (origEditor ? origEditor(title, prefill) : Promise.resolve(undefined)),
      );
  };

  /**
   * The runtime accepted this copy: what was kept goes, then what the conversation is
   * doing, again, then, where the runtime takes them (`entries`), the entries after the
   * last one it holds; and, where it takes them (`live`), the agent's messages as they are
   * written from now on.
   */
  const welcome = (
    entries: unknown,
    relays: unknown,
    programStatus: unknown,
    acceptsDialog: unknown,
    acceptsCallDetails: unknown,
  ) => {
    welcomed = true;
    takesLive = relays === true;
    takesProgramStatus = programStatus === true;
    takesDialog = acceptsDialog === true;
    takesCallDetails = acceptsCallDetails === true;
    notifyWelcomeWaiters();
    backoff = REDIAL_MIN_MS;
    for (const one of moments().queue.splice(0)) post(one);
    if (takesDialog) {
      for (const one of pendingDialogs.values()) {
        send({
          t: "dialog",
          id: one.id,
          prompt: one.prompt,
          ...(one.timeoutMs !== undefined ? { timeout_ms: one.timeoutMs } : {}),
        });
      }
    }
    if (ending) return;
    if (!stopOsc) stopOsc = osc7501().subscribe(() => noteState());
    stateSent = "";
    sendState();
    clearInterval(looking);
    looking = setInterval(noteState, LOOK_EVERY_MS);
    looking.unref?.();
    if (registers() && missed && !reached(pi)) reconnect();
    missed = false;
    const ctx = live;
    const sid = sessionIdOf(ctx);
    if (ctx && sid !== undefined && entries && typeof entries === "object") {
      const after = "after" in entries && typeof entries.after === "string" ? entries.after : undefined;
      stream = { session: sid, after, sent: 0, sending: false, again: false, opened: false };
      void sendEntries().catch(() => {});
    }
  };

  /** The door open now is gone: what it had not answered goes with the next. */
  const detached = () => {
    door = undefined;
    welcomed = false;
    clearInterval(looking);
    looking = undefined;
    clearTimeout(stateTimer);
    stateTimer = undefined;
    stateSent = "";
    stream = undefined;
    clearTimeout(entriesTimer);
    entriesTimer = undefined;
    takesLive = false;
    takesProgramStatus = false;
    takesDialog = false;
    takesCallDetails = false;
    speaking = undefined;
    clearTimeout(liveTimer);
    liveTimer = undefined;
    const unanswered = [...inflight.values()];
    inflight.clear();
    moments().queue.unshift(...unanswered);
    keep();
    const waiting = moments().waiting;
    for (const id of [...settling]) waiting.get(id)?.(undefined);
    settling.clear();
  };

  /** One frame from the runtime; one unreadable, or of a kind or a door this copy does not know, is dropped. */
  const arrived = (data: unknown) => {
    const frame = parsed(typeof data === "string" ? data : String(data));
    if (!frame || typeof frame !== "object" || !("t" in frame)) return;
    const said = frame as Frame;
    switch (said.t) {
      case "welcome":
        if (said.door === DOOR_VERSION && !welcomed) {
          welcome(said.entries, said.live, said.program_status, said.dialog, said.call_details);
        }
        return;
      case "dialog": {
        if (typeof said.id !== "string" || !said.reply || typeof said.reply !== "object") return;
        pendingDialogs.get(said.id)?.settle(said.reply as DialogReply);
        return;
      }
      case "answer": {
        if (typeof said.id !== "string" || !said.ok || typeof said.ok !== "object") return;
        inflight.delete(said.id);
        moments().waiting.get(said.id)?.(said);
        return;
      }
      case "ask": {
        const id = said.id;
        if (typeof id !== "string" || !id || typeof said.op !== "string") return;
        void addressed(id, said)
          .catch((error: unknown): Said => ({ refused: "refused", error: String(error) }))
          .then((reply) => send({ t: "answer", id, ...reply }));
        return;
      }
      default:
        return;
    }
  };

  /** Read the `0600` `door-token` beside Steery's extension directory without placing it on argv or disk. */
  const doorToken = (): string | undefined => {
    if (DOOR.includes("/t/")) return undefined;
    const candidates: string[] = [];
    if (isAbsolute(SKILL)) {
      candidates.push(join(dirname(dirname(SKILL)), "door-token"));
    }
    if (process.env.STEERY_CONFIG_DIR) {
      candidates.push(join(process.env.STEERY_CONFIG_DIR, "door-token"));
    }
    if (process.env.XDG_CONFIG_HOME) {
      candidates.push(join(process.env.XDG_CONFIG_HOME, "steery", "door-token"));
    }
    if (process.env.HOME) {
      candidates.push(join(process.env.HOME, ".config", "steery", "door-token"));
    }
    for (const file of candidates) {
      try {
        const token = readFileSync(file, "utf8").trim();
        if (token) return token;
      } catch {
        // Try next candidate.
      }
    }
    return undefined;
  };

  /** Dial the door, where this copy holds the conversation and no door is open or opening. */
  const dial = () => {
    clearTimeout(redial);
    redial = undefined;
    const ctx = live;
    if (!wanted || unheard || door || !ctx || typeof WebSocket === "undefined") return;
    let socket: WebSocket;
    try {
      const token = doorToken();
      // Pass Authorization in the WebSocket upgrade header (supported in Bun and Node 22+)
      // so the clean `/door` path works seamlessly across both older and Wave 2 runtimes.
      socket = token
        ? new WebSocket(DOOR, { headers: { Authorization: `Bearer ${token}` } } as unknown as string[])
        : new WebSocket(DOOR);
    } catch {
      dropped(undefined);
      return;
    }
    door = socket;
    welcomed = false;
    socket.onopen = () => {
      if (door !== socket) return;
      const now = live ?? ctx;
      try {
        socket.send(JSON.stringify(hello(now)));
      } catch {
        socket.close();
      }
    };
    socket.onmessage = (message: MessageEvent) => {
      if (door === socket) arrived(message.data);
    };
    socket.onclose = (closed: CloseEvent) => {
      if (door === socket) dropped(closed.code);
    };
    socket.onerror = () => {
      // The close that follows says what became of it.
    };
  };

  /**
   * The door dropped: dial again after [`REDIAL_MIN_MS`], doubling to [`REDIAL_MAX_MS`],
   * from the least again once a door was welcomed; after [`OTHER_DOOR_MS`] where the runtime
   * speaks another door version; never where a newer door replaced this one, or the
   * runtime could not read this copy's hello.
   */
  const dropped = (code: number | undefined) => {
    const was = welcomed;
    detached();
    if (!was) missed = true;
    if (code === UNHEARD) unheard = true;
    if (!wanted || unheard || code === REPLACED) return;
    if (was) backoff = REDIAL_MIN_MS;
    const wait = code === OTHER_DOOR ? OTHER_DOOR_MS : backoff;
    backoff = Math.min(backoff * 2, REDIAL_MAX_MS);
    redial = setTimeout(dial, wait);
    redial.unref?.();
  };

  /** Close the door open now, its conversation ended here or moved, keeping what it had not answered for the next. */
  const cut = () => {
    const was = door;
    detached();
    try {
      was?.close(LET_GO);
    } catch {
      // Already closed.
    }
  };

  /** Who is at the harness, as the hello says it: `tui` or `rpc` where a person is, `json` or `print` for a one-shot run. */
  const modeOf = (ctx: Context): string =>
    ctx.mode === "tui" || ctx.mode === "rpc" || ctx.mode === "json" || ctx.mode === "print"
      ? ctx.mode
      : ctx.hasUI === false
        ? "print"
        : "tui";

  /** The first frame on every door: who this copy is, where it runs and what its conversation is doing now. */
  const hello = (ctx: Context): Frame => {
    const lead = led(ctx) ? leadOf(ctx) : undefined;
    // Omit `statuses` on `hello`: older runtimes reject unknown `LiveState` fields with 4400.
    const state = stateNow(ctx, true);
    stateSent = JSON.stringify(state);
    stateAt = Date.now();
    return {
      t: "hello",
      door: DOOR_VERSION,
      harness: HARNESS,
      pid: process.pid,
      session_id: ctx.sessionManager.getSessionId(),
      mode: modeOf(ctx),
      ...(lead ? { lead } : {}),
      state,
      cwd: ctx.cwd,
    };
  };

  /**
   * Hand the person's words to the harness, and say once it holds them: `steer` into the
   * turn running now, `queue` once it has ended; idle, either starts a turn. The words go
   * in as they are, with each Steery picture they show read in beside them ([`handed`]).
   *
   * Neither harness says so through `sendUserMessage`: pi's returns nothing and reports a
   * refusal to its own error handlers, omp's settles only once a turn the words started
   * has run to its end. So the door watches: words steered into a running turn are held
   * once its queue holds them (`hasPendingMessages`), answered then with when
   * ([`DoorSaid`]'s `queued_at`), and with when the harness took them into its turn
   * (`taken_at`, [`took`]) where it did so first; words that start a turn are held once the
   * harness reads busy with them (`isIdle`), the same. Kept by `id` until
   * they go in ([`says`]), so the turn they start is known as Steery's; the same say asked
   * again is answered once they are taken, or let go ([`addressed`], [`strand`]).
   *
   * Idle, both harnesses ask for a model and its credentials before they start a turn, and
   * drop the words where either is missing: pi out of sight, omp by throwing before it
   * takes them. So the door asks first, the way they ask ([`unstartable`]), and words they
   * would drop are refused `model-missing`, or `signed-out` where only credentials are
   * missing, with nothing handed over; omp throwing anyway before it took them is refused
   * the same ([`unstarted`]).
   *
   * Not held within [`HELD_WITHIN_MS`] they are `no-answer` where handed (on their way in,
   * still tracked) and `harness-busy` where not. A one-shot run's words still waiting as the
   * run ends never will go in, and are `ending`, so the runtime puts them in afresh
   * ([`refuseWaiting`]).
   *
   * One throw's words go into a conversation once. A say of a `thrown` throw whose words
   * this door already handed and that are still on their way in — handed and not yet
   * answered, or answered and not yet in the transcript — hands nothing: it is answered as
   * those words are, so a Retry that aims the throw again never puts in a second copy, and
   * its id is kept beside theirs ([`Say`]'s `also`), so a stop naming it stops the turn they
   * start. Words of the throw left behind while the conversation is idle with nothing
   * queued went nowhere — the harness let its queue go — and are handed again. The says
   * are carried to the next copy ([`Carried`]), so this holds across an update too.
   */
  const deliver = (
    ctx: Context,
    id: string,
    words: string,
    mode: "steer" | "queue",
    thrown: string | undefined,
    alone: boolean,
  ): Promise<Said> => {
    // Words of this throw already handed and not yet in: this say waits on them, and is
    // answered as they are, with nothing handed again.
    let before: Say | undefined;
    if (thrown !== undefined) {
      // Still being handed: answered as those are. Only words refused with nothing handed
      // over are handed afresh; ones that went in, may yet, or never can are not.
      const handing = pending.find((one) => one.throw === thrown);
      if (handing) {
        return handing.said.then((said) =>
          "refused" in said && said.refused !== "no-answer" && said.refused !== "ending"
            ? deliver(ctx, id, words, mode, thrown, alone)
            : said,
        );
      }
      const waiting = says.find((one) => one.throw === thrown);
      if (waiting && idle(ctx) === true) says.splice(says.indexOf(waiting), 1);
      else if (waiting) {
        if (!waiting.also.includes(id) && waiting.id !== id) waiting.also.push(id);
        if (idsOf(waiting).some((one) => ours.has(one))) ours.add(id);
        before = waiting;
      }
    }
    const { promise, resolve } = Promise.withResolvers<Said>();
    // omp moves a session to another conversation in place: words are only ever handed
    // to, or heard in, the conversation they were asked for.
    const session = sessionId;
    const here = () => inSession(session);
    const one: (typeof pending)[number] = {
      words: before?.words ?? words.trim(),
      throw: thrown,
      handed: before !== undefined,
      ...(before ? { say: before } : {}),
      said: promise,
      answer(said: Said) {
        const at = pending.indexOf(one);
        if (at < 0) return;
        pending.splice(at, 1);
        clearTimeout(timer);
        resolve(said);
      },
    };
    // Not held in time: a turn being prepared never started, and nothing went in.
    const timer = setTimeout(
      () => one.answer(one.handed ? { refused: "no-answer" } : { refused: "harness-busy" }),
      HELD_WITHIN_MS,
    );
    timer.unref?.();
    pending.push(one);
    if (before) {
      if (before.queued_at !== undefined) one.answer(saidOf(before));
      return promise;
    }
    const send = async () => {
      if (!pending.includes(one)) return;
      if (!here()) {
        one.answer({ refused: "ending", error: "the session moved to another conversation" });
        return;
      }
      let running = !(ctx.isIdle?.() ?? true);
      const deliverAs = mode === "queue" ? "followUp" : "steer";
      // Idle, the harness starts a turn from the words only with a model and credentials
      // for it: asked first, the way it asks, so words it would drop are refused here with
      // nothing handed over.
      if (!running || alone) {
        const unready = await unstartable(ctx);
        if (unready) {
          one.answer({ refused: unready.word, error: unready.error });
          return;
        }
        if (!pending.includes(one)) return;
        if (!here()) {
          one.answer({ refused: "ending", error: "the session moved to another conversation" });
          return;
        }
      }
      // Words that go in only while the conversation is idle are read so again here, as
      // they are handed over: the model check above awaited, and a turn, words of the
      // person's or their typing may have come in meanwhile. Nothing was handed. Read
      // idle now, they start a turn of their own.
      if (alone) {
        if (!quiet(ctx)) {
          one.answer({ refused: "harness-busy", error: "a turn runs, words wait, or somebody types in the conversation" });
          return;
        }
        running = false;
      }
      // Immediate force-steer: abort any active turn or tool BEFORE calling
      // sendUserMessage so OMP kills running commands (instead of backgrounding
      // them on deliverAs:"steer" and waking up 30s later) and starts the steered
      // turn immediately once idle (~8-12 ms measured on OMP 19.8.9).
      let abortedForSteerAt: number | undefined;
      if (running && mode === "steer" && ctx.abort && !preparation && !alone) {
        abortedForSteerAt = Date.now();
        ctx.abort();
        const abortDeadline = abortedForSteerAt + STOPPED_WITHIN_MS;
        // OMP passes a fresh ctx object on agent_end; track live ?? ctx and rely on
        // here() to detect session switches instead of bailing on object identity.
        const stillRunning = () => turning || (live ?? ctx).isIdle?.() === false;
        while (
          !ending &&
          here() &&
          pending.includes(one) &&
          stillRunning() &&
          Date.now() < abortDeadline
        ) {
          await waitTurnChange(Math.min(25, Math.max(1, abortDeadline - Date.now())));
        }
        if (ending || !pending.includes(one)) return;
        if (!here()) {
          one.answer({ refused: "ending", error: "the session moved to another conversation" });
          return;
        }
        if (live) ctx = live;
        running = stillRunning();
      }
      // Handed as the call begins: pi says it took them from inside the call, and a turn
      // they start may be under way before the call returns.
      one.handed = true;
      const say: Say = { id, also: [], words: one.words, mode, seen: false };
      if (thrown !== undefined) say.throw = thrown;
      one.say = say;
      says.push(say);
      if (says.length > SAYS_KEPT) says.shift();
      // Idle, the words open a turn the harness prepares until its run starts.
      if (!running) preparation = { opener: id, says: [], busy: false };
      try {
        // pi reads `deliverAs` only while a turn runs, and refuses words without it then;
        // idle, the same call starts a turn. omp queues words given `deliverAs` even when
        // idle, where nothing takes them until some later turn: idle, they go in as the
        // person's own words would, which starts one.
        const content = handed(words);
        const sent =
          HARNESS === "pi" || running ? pi.sendUserMessage(content, { deliverAs }) : pi.sendUserMessage(content);
        if (sent instanceof Promise) {
          // omp's call settles once the turn its words started ends. Idle, it throws before
          // it takes them where it finds no model or credentials after all: nothing went in.
          // It throws too where it dropped them before a run took them ([`droppedWith`]).
          sent.catch(async (error: unknown) => {
            try {
              if (droppedWith(ctx, say, error) || say.taken_at !== undefined) return;
              if (running) {
                if (pending.includes(one)) one.answer({ refused: "no-answer", error: String(error) });
                return;
              }
              const why = await unstarted(ctx, error);
              if (say.taken_at !== undefined) return;
              if (!pending.includes(one)) return lost(say, why.word, why.error);
              if (says.includes(say)) says.splice(says.indexOf(say), 1);
              one.answer({ refused: why.word, error: why.error });
            } catch {
              if (pending.includes(one)) one.answer({ refused: "ending" });
            }
          });
        }
      } catch (error) {
        one.handed = false;
        if (preparation?.opener === id) preparation = undefined;
        if (says.includes(say)) says.splice(says.indexOf(say), 1);
        one.answer({ refused: "refused", error: String(error) });
        return;
      }
      // Idle, the words start a turn. omp holds them once its prompt claims the conversation,
      // a moment after the call, and reads busy from then on; it takes them into the turn
      // only as its run starts, after setup of its own that can run for seconds (its
      // memory recall, its first turn's MCP discovery). So they are held once it reads busy,
      // and taken as the turn takes them ([`took`]). A harness that does not say whether it
      // is idle answers once it takes them, both stamps in the one answer.
      // A steer into a running turn is held once the harness's queue holds it, a moment
      // after the call (omp queues it after an await). Either way, taken sooner, it was held too.
      if (running) say.running = true;
      else say.starting = Date.now();
      let tries = 0;
      const look = () => {
        if (ending || live !== ctx || !here() || say.queued_at !== undefined || !says.includes(say)) return;
        let idleNow: boolean | undefined;
        let held: boolean;
        try {
          idleNow = running ? undefined : ctx.isIdle?.();
          if (!running && idleNow === undefined) return;
          held = running ? ctx.hasPendingMessages?.() !== false : idleNow === false;
        } catch {
          // The harness retired this context on session replacement or reload.
          return;
        }
        if (held) {
          if (!running && preparation?.opener === id) preparation.busy = true;
          // After abort-first steer, wait briefly for message_start/took (~4 ms on OMP)
          // so the door answers with both queued_at and taken_at in one round-trip.
          if (abortedForSteerAt !== undefined && !running && say.taken_at === undefined && Date.now() - abortedForSteerAt < 500) {
            tries += 1;
            if (tries === 1) queueMicrotask(look);
            else if (tries === 2) bgImmediate(look);
            else bgTimeout(look, 10);
            return;
          }
          queued(say);
          return;
        }
        tries += 1;
        if (tries === 1) queueMicrotask(look);
        else if (tries === 2) bgImmediate(look);
        else bgTimeout(look, tries <= 6 ? 2 : 10);
      };
      look();
    };
    void (async () => {
      try {
        while (!ending && (starting || compacting)) await (starting ?? compacting)?.promise;
        await send();
      } catch {
        if (pending.includes(one)) one.answer({ refused: "ending" });
      }
    })();
    return promise;
  };

  /**
   * Switch the conversation's model and thinking level for its next request, as the
   * person's own `/model` would, and say what is set now, read back from the harness. A
   * selector is looked up the way the harness's own `--model` reads it where it lends that
   * lookup to an extension (omp's `models`), else in its catalog by `<provider>/<id>`.
   *
   * A model the harness does not find or cannot set, or a level it holds the model below,
   * has it read its model files again ([`reread`]), once a pick, and the pick is applied
   * again: a model or a level enabled in those files since the harness started is taken
   * here, its turn left running. Still refused, the refusal's line says so and what its
   * person does: what only a new process of the harness reads — a provider extension
   * added since, a setting it reads once — is theirs to reload, never this file's.
   */
  const pick = async (ctx: Context, model: unknown, thinking: unknown): Promise<Said> => {
    const session = sessionId;
    if ((model !== undefined && typeof model !== "string") || (thinking !== undefined && typeof thinking !== "string")) {
      return { refused: "refused", error: "model and thinking must be strings" };
    }
    let asked = false;
    let read = false;
    /** The model files read again, the first time the pick is refused: whether they were. */
    const again = async (): Promise<boolean> => {
      if (asked) return false;
      asked = true;
      read = await reread(ctx);
      return read;
    };
    /** The line of a pick still refused: why, and what its person does about it. */
    const still = (why: string): string => {
      const files = HARNESS === "pi" ? "models.json" : "models.yml";
      const remedy =
        HARNESS === "pi" ? "run /reload in it when it is idle, or restart it" : `restart omp (omp --resume ${session})`;
      return `${HARNESS} ${why}${read ? ` (it read ${files} again)` : ""}: ${remedy}`;
    };
    // The harness may change sessions while the pick waits on it. What it changed in the
    // one it left cannot be taken back: neither change the new session's settings nor
    // claim that the old conversation received the pick. Nothing changed, the old one is
    // free of this copy, as a conversation that ended here is.
    const moved = (changed: boolean): Said =>
      changed
        ? { refused: "no-answer", error: "the session moved while the harness applied its pick" }
        : { refused: "ending", error: "the session moved before the harness applied its pick" };
    const lookup = (spec: string): Model | undefined => {
      const slash = spec.indexOf("/");
      return (
        ctx.models?.resolve?.(spec) ??
        (slash > 0 ? ctx.modelRegistry?.find?.(spec.slice(0, slash), spec.slice(slash + 1)) : undefined)
      );
    };
    /**
     * What keeps the harness from setting it, or nothing where it set it. Both say no where
     * its provider has no credentials (pi 1.0.0 `hasConfiguredAuth`, omp 18.22.2
     * `getApiKey`); a throw is any other failure to set it, credentials checked again among
     * them, so it stays `model-missing`.
     */
    const set = async (found: Model): Promise<Unready | undefined> => {
      try {
        if ((await pi.setModel?.(found)) === true) return undefined;
        return {
          word: "signed-out",
          error: `${HARNESS} has no credentials for ${found.provider}/${found.id}: ${signIn(found.provider)}`,
        };
      } catch (error) {
        return { word: "model-missing", error: still(`could not set the model ${found.provider}/${found.id}: ${String(error)}`) };
      }
    };
    if (model !== undefined) {
      if (!pi.setModel || (!ctx.models?.resolve && !ctx.modelRegistry?.find)) {
        return { refused: "selection-unsupported", error: `this ${HARNESS} cannot switch models` };
      }
      let found = lookup(model);
      if (!found && (await again())) {
        if (!inSession(session)) return moved(false);
        found = lookup(model);
      }
      if (!found) return { refused: "model-missing", error: still(`does not know the model ${model}`) };
      let unset = await set(found);
      if (unset && inSession(session) && (await again())) {
        if (!inSession(session)) return moved(false);
        unset = await set(lookup(model) ?? found);
      }
      if (!inSession(session)) return moved(!unset);
      if (unset) return { refused: unset.word, error: unset.error };
    }
    if (thinking !== undefined) {
      if (!pi.setThinkingLevel) {
        return { refused: "selection-unsupported", error: `this ${HARNESS} cannot set thinking` };
      }
      pi.setThinkingLevel(thinking);
      // Both harnesses hold a level to what the session's own copy of its model can do, a
      // copy taken from the catalog before the files were read again: the model is set
      // again from the catalog read now, then the level.
      if (current(ctx).thinking !== thinking && (await again())) {
        if (!inSession(session)) return moved(true);
        const held = current(ctx).model;
        const fresh = held === undefined ? undefined : lookup(held);
        if (fresh) await set(fresh);
        if (!inSession(session)) return moved(true);
        pi.setThinkingLevel(thinking);
      }
    }
    noteState();
    const now = current(ctx);
    if (thinking !== undefined && now.thinking !== thinking) {
      return {
        refused: "selection-unsupported",
        error: still(`holds ${now.model ?? "its model"} at ${now.thinking ?? "no"} thinking, not ${thinking}`),
      };
    }
    return { ok: now };
  };

  /**
   * What the harness keeps running past a turn's stop, by name: an abort ends the turn and
   * leaves these going ([`Context.getAsyncJobSnapshot`]). None from a harness that has none.
   */
  const background = (ctx: Context): string[] => {
    const running = snapshot(ctx)?.running;
    return Array.isArray(running)
      ? running.map((job) => job?.label || job?.type || job?.id || "a job")
      : [];
  };

  /**
   * Abort a turn, and say so once no turn runs; with none running, nothing is stopped
   * (`stopped: false`). Either way it says what still runs past the turn (`running`), which
   * a stop that ends everything has not done. Named by a `say`, it is Steery's cancel of its
   * own words: only while the stretch running now is that say's ([`ours`]) and no words of
   * the person's wait to go into it. Any other turn is the person's, or holds their words,
   * and is refused `other-turn` with why. Named by no say, it is the person's own stop, said
   * from Steery (their Pause): whatever turn of this conversation runs stops.
   */
  const stop = async (ctx: Context, say: unknown): Promise<Said> => {
    const session = sessionId;
    if (say !== undefined && (typeof say !== "string" || !say)) {
      return { refused: "refused", error: "a stop must name the say whose turn it stops, or no say for the person's own stop" };
    }
    if (!ctx.abort) return { refused: "selection-unsupported", error: `this ${HARNESS} cannot abort` };
    const running = () => turning || ctx.isIdle?.() === false;
    if (!running()) return { ok: { stopped: false, running: background(ctx) } };
    if (say !== undefined && !ours.has(say)) {
      const waiting = says.some((one) => idsOf(one).includes(say) && !one.seen);
      return {
        refused: "other-turn",
        error: waiting ? "its words wait to go into a turn of the person" : "the turn that runs is not the turn that its words started",
      };
    }
    if (say !== undefined && ctx.hasPendingMessages?.() === true && !says.some((one) => !one.seen)) {
      return { refused: "other-turn", error: "the person's own words wait to go into it" };
    }
    ctx.abort();
    const deadline = Date.now() + STOPPED_WITHIN_MS;
    // A turn still being prepared is dropped by the abort, maybe silently ([`dropping`]).
    const stopping = () => {
      dropping(ctx);
      return running();
    };
    while (inSession(session) && stopping() && Date.now() < deadline) {
      await waitTurnChange(Math.min(50, Math.max(1, deadline - Date.now())));
    }
    if (!inSession(session)) return { refused: "no-answer", error: "the session moved before its turn stopped" };
    noteState();
    return running()
      ? { refused: "no-answer", error: "a turn still runs" }
      : { ok: { stopped: true, running: background(ctx) } };
  };

  /**
   * Force the words of `say`, held and not yet taken, in now (a Force steer): abort the
   * turn running, whoever's it is, so the harness takes them as its next input — omp
   * drains words left queued at an abort into a turn of their own. Never parks: it is no
   * pause. Where the harness let them go with the abort — idle, nothing waiting, nothing
   * took them — they are handed again, once a say ([`Say`]'s `again`). Answered once they
   * are taken or nothing runs, within [`STOPPED_WITHIN_MS`]. A turn still being prepared
   * ([`preparation`]) is never aborted: an abort drops it with the words that started it,
   * and the words forced, queued meanwhile, go into its run as it starts.
   */
  const force = async (ctx: Context, say: unknown): Promise<Said> => {
    const session = sessionId;
    if (typeof say !== "string" || !say) return { refused: "refused", error: "a force must name the say whose words it forces in" };
    if (!ctx.abort) return { refused: "selection-unsupported", error: `this ${HARNESS} cannot abort` };
    const one = says.find((one) => idsOf(one).includes(say));
    if (!one) {
      return session !== undefined && answeredIn(session).has(say)
        ? { ok: { stopped: false, running: background(ctx) } }
        : { refused: "refused", error: "no words of that say wait here" };
    }
    const running = () => turning || (live ?? ctx).isIdle?.() === false;
    if (one.taken_at !== undefined || !running() || preparation) return { ok: { stopped: false, running: background(live ?? ctx) } };
    let forced = forcing.get(one);
    if (!forced) {
      forced = abortFor(ctx, one, session, running).finally(() => forcing.delete(one));
      forcing.set(one, forced);
    }
    return forced;
  };
  /** [`force`]'s abort of the turn running, for `one`'s words. */
  const abortFor = async (ctx: Context, one: Say, session: string | undefined, running: () => boolean): Promise<Said> => {
    (live ?? ctx).abort?.();
    const deadline = Date.now() + STOPPED_WITHIN_MS;
    const current = () => (inSession(session) && live ? live : ctx);
    const settled = () => one.taken_at !== undefined || (!running() && idle(current()) === true);
    while (inSession(session) && !settled() && Date.now() < deadline) {
      await waitTurnChange(Math.min(50, Math.max(1, deadline - Date.now())));
    }
    if (!inSession(session)) return { refused: "no-answer", error: "the session moved before its turn stopped" };
    if (one.taken_at === undefined && idle(current()) === true && !one.again && says.includes(one)) {
      one.again = true;
      one.running = false;
      one.starting = Date.now();
      preparation = { opener: one.id, says: [], busy: false };
      try {
        const sent = pi.sendUserMessage(handed(one.words));
        if (sent instanceof Promise) {
          sent.catch(async (error: unknown) => {
            try {
              if (droppedWith(ctx, one, error) || one.taken_at !== undefined) return;
              const why = await unstarted(ctx, error);
              if (one.taken_at === undefined) lost(one, why.word, why.error);
            } catch {
              // Context became stale before the late rejection was handled.
            }
          });
        }
        const takeDeadline = Math.min(deadline, Date.now() + 500);
        while (inSession(session) && one.taken_at === undefined && Date.now() < takeDeadline) {
          await waitTurnChange(Math.min(25, Math.max(1, takeDeadline - Date.now())));
        }
      } catch (error) {
        if (preparation?.opener === one.id) preparation = undefined;
        const why = await unstarted(ctx, error);
        lost(one, why.word, why.error);
      }
    }
    noteState();
    // Neither taken, handed again, nor stopped: the turn aborted runs on.
    return one.taken_at === undefined && !one.again && running()
      ? { refused: "no-answer", error: "a turn still runs" }
      : { ok: { stopped: true, running: background(ctx) } };
  };

  /**
   * Forget everything before a cut in favour of Steery's `summary`, through the harness's own
   * compaction with no model run: its `session_before_compact` hook answers this ask alone,
   * known by its marker ([`ownCompaction`]). Only while the conversation is quiet: either
   * harness aborts a turn it compacts under. Where the cut ([`cutOf`]) would forget fewer
   * than `least` tokens, the provider still caches the context and the cut is too small to
   * pay for writing what stays to its cache again ([`worth`]), or the harness finds nothing
   * to compact, nothing is done (`forgot: 0`, `from` where the context starts now). Words
   * asked meanwhile wait ([`compacting`]). Answered `{from, forgot}`, `from` when the cut
   * entry was written, once the harness wrote Steery's compaction; whatever else became of
   * it within [`COMPACTED_WITHIN_MS`] is refused with the harness's own line.
   */
  const compact = async (ctx: Context, id: string, before: unknown, summary: unknown, least: unknown): Promise<Said> => {
    if (typeof before !== "number" || !Number.isSafeInteger(before) || before < 0) {
      return { refused: "refused", error: "before must be milliseconds since 1970" };
    }
    if (typeof least !== "number" || !Number.isSafeInteger(least) || least < 0) {
      return { refused: "refused", error: "least must be a count of tokens" };
    }
    if (typeof summary !== "string" || !summary.trim()) return { refused: "refused", error: "no summary" };
    if (!ctx.compact) return { refused: "refused", error: `this ${HARNESS} cannot compact` };
    // A turn being prepared, or between the runs it goes on with, reads as idle: compacting
    // then would abort it.
    if (turning || !quiet(ctx)) {
      return { refused: "harness-busy", error: "a turn runs, words wait, or somebody types in the conversation" };
    }
    const branch = entriesOf(ctx.sessionManager.getBranch?.());
    const rate = tokenRate(branch);
    const { from, cut, forgot } = cutOf(branch, before, rate);
    const at = writtenAt(cut);
    if (
      !cut ||
      typeof cut.id !== "string" ||
      at === undefined ||
      forgot < least ||
      !worth(branch, forgot, Math.ceil(summary.length * rate), Date.now())
    ) {
      return { ok: { from, forgot: 0 } };
    }
    const marker = `${COMPACT_MARK}${id}`;
    const own = { id, marker, summary, cut: cut.id, seen: false };
    ownCompaction = own;
    compacting ??= Promise.withResolvers<void>();
    noteState();
    const { promise: done, resolve, reject } = Promise.withResolvers<void>();
    try {
      // omp's call settles once it compacted; pi's returns at once and says so after.
      if (HARNESS === "pi") ctx.compact({ customInstructions: marker, onComplete: () => resolve(), onError: reject });
      else void Promise.resolve(ctx.compact(marker)).then(() => resolve(), reject);
    } catch (error) {
      reject(error);
    }
    const late = Promise.withResolvers<never>();
    const timer = setTimeout(
      () => late.reject(new Error(`${HARNESS} did not compact within ${COMPACTED_WITHIN_MS / 1000} s`)),
      COMPACTED_WITHIN_MS,
    );
    timer.unref?.();
    const failed = await Promise.race([done, late.promise]).then(
      () => undefined,
      (error: unknown) => (error instanceof Error ? error.message : String(error)),
    );
    clearTimeout(timer);
    if (ownCompaction === own) ownCompaction = undefined;
    // pi's own `session_compact` and `session_compact_failed` end what it compacts.
    if (HARNESS === "omp") compacted();
    noteState();
    if (own.seen) return { ok: { from: at, forgot } };
    if (failed === undefined) return { refused: "refused", error: `${HARNESS} compacted without Steery's summary` };
    if (failed.startsWith("Nothing to compact") || failed === "Already compacted") return { ok: { from, forgot: 0 } };
    return { refused: "refused", error: failed };
  };

  /**
   * What one ask of the runtime's asks, answered. A sub-agent's copy — whose conversation
   * is its lead's — takes no words, no pick, no stop and no compaction. A conversation's own copy takes
   * words and picks where a person is at it (`tui`, `rpc`) or a turn runs: a one-shot run's
   * words before its own turn would start a turn of their own ahead of the run's words.
   */
  const answer = (request: Frame): Promise<Said> | Said => {
    const ctx = live;
    const op = request.op;
    if (ending || !wanted || !ctx) return { refused: "ending" };
    if (led(ctx)) return { refused: "refused", error: "a sub-agent's conversation takes this only at its lead" };
    if ((op === "say" || op === "pick") && oneShot(ctx) && !turning) {
      return { refused: "refused", error: "this one-shot run takes nothing before its own turn" };
    }
    switch (op) {
      case "say": {
        const { words, mode } = request;
        if (typeof words !== "string" || !words.trim()) return { refused: "refused", error: "no words" };
        if (mode !== "steer" && mode !== "queue") return { refused: "refused", error: "mode must be steer or queue" };
        if (typeof request.idle !== "boolean") return { refused: "refused", error: "a say must give idle as true or false" };
        // The throw whose words they are, where an aim's: one throw's go in once ([`deliver`]).
        const thrown = request.throw === undefined ? undefined : typeof request.throw === "string" ? request.throw : "";
        if (thrown === "") return { refused: "refused", error: "a say's throw must be the throw's id" };
        // Words said `idle` — Steery's own nobody asked for now, another member's, a
        // reviewed answer — go in only while nothing else would: no turn, nothing queued,
        // nobody typing at the input line, read as they arrive and again as they are
        // handed over ([`deliver`]).
        if (request.idle && !quiet(ctx)) {
          return { refused: "harness-busy", error: "a turn runs, words wait, or somebody types in the conversation" };
        }
        return deliver(ctx, String(request.id), words, mode, thrown, request.idle);
      }
      case "pick":
        return pick(ctx, request.model, request.thinking);
      case "stop":
        return stop(ctx, request.say);
      case "force":
        return force(ctx, request.say);
      case "compact":
        return compact(ctx, String(request.id), request.before, request.summary, request.least);
      default:
        return { refused: "refused", error: `no op ${String(op)}` };
    }
  };

  /**
   * Asks by id: one sent again is answered from the first, and what it did is never done
   * twice, for the last [`REMEMBERED`]. One refused other than `no-answer` did nothing —
   * refused before anything reached the harness — and is forgotten once answered, so the
   * same id asked again later acts afresh. A say whose words the harness holds and has not
   * taken is answered, asked again, once it takes them ([`took`]) or lets them go
   * ([`lost`]), however long that is. A say answered `no-answer` is answered once its
   * words are held; asked again while they are still unwritten and nothing holds them — no
   * turn, nothing queued — they went nowhere, and are handed afresh.
   */
  const addressed = (id: string, request: Frame): Promise<Said> => {
    const ctx = live;
    const session = sessionId;
    if (!ctx || session === undefined || !inSession(session)) return Promise.resolve({ refused: "ending" });
    const answered = answeredIn(session);
    const ask = (): Promise<Said> => {
      const asked = Promise.resolve()
        .then((): Promise<Said> | Said => (inSession(session) ? answer(request) : { refused: "ending" }))
        .catch((error: unknown): Said => ({ refused: "refused", error: String(error) }));
      answered.set(id, asked);
      if (answered.size > REMEMBERED) answered.delete(answered.keys().next().value as string);
      void asked.then((one) => {
        if ("refused" in one && one.refused !== "no-answer" && answered.get(id) === asked) answered.delete(id);
      });
      return asked;
    };
    const first = answered.get(id);
    if (!first) return ask();
    return first.then((one) => {
      const now = answered.get(id);
      if (now !== undefined && now !== first) return now;
      // Words the harness holds — queued, or a turn starting with them, which reads idle
      // while omp prepares it — are answered once taken or let go, never handed again.
      const held = says.find((say) => idsOf(say).includes(id) && say.queued_at !== undefined && say.taken_at === undefined);
      if (held && ("ok" in one || one.refused === "no-answer")) {
        const { promise, resolve } = Promise.withResolvers<Said>();
        takes.set(id, [...(takes.get(id) ?? []), resolve]);
        return promise;
      }
      if ("ok" in one || one.refused !== "no-answer" || now === undefined) return one;
      const unwritten = says.filter((one) => idsOf(one).includes(id));
      let idleNow: boolean | undefined;
      try {
        idleNow = live ? idle(live) : undefined;
      } catch {
        return one;
      }
      if (unwritten.length === 0 || !live || !inSession(session) || idleNow !== true || compacting) return one;
      for (const gone of unwritten) says.splice(says.indexOf(gone), 1);
      return ask();
    });
  };

  /**
   * Answer the words handed over and not yet seen taken, and the asks waiting on their
   * take. They may still be in — the harness's queue is its own — so they are never said to
   * be refused: said `no-answer`, they are neither put in again nor counted lost. At the end
   * of a one-shot run (`ran`) they cannot be: its process ends with its queue, so they are
   * `ending`, nothing went in, and the runtime puts them in afresh ([`deliver`]).
   */
  const refuseWaiting = (ran = false) => {
    for (const one of [...pending]) one.answer({ refused: one.handed && !ran ? "no-answer" : "ending" });
    for (const waiters of takes.values()) for (const waiter of waiters) waiter({ refused: ran ? "ending" : "no-answer" });
    takes.clear();
  };

  /** Stop taking words, answer the ones waiting, and let those answers go out on the door. */
  const release = async () => {
    ending = true;
    clearBackground();
    begun();
    compacted();
    refuseWaiting();
    const { promise, resolve } = Promise.withResolvers<void>();
    setTimeout(resolve, 0);
    await promise;
  };

  /** Close the door for good. */
  const shut = () => {
    wanted = false;
    clearBackground();
    clearTimeout(redial);
    redial = undefined;
    cut();
  };

  /**
   * Whether the conversation open here is another's sub-agent: omp says it runs one, its
   * process inherited a lead naming another conversation, another session in this process
   * leads it, or omp filed it inside another's transcript. A sub-agent's door takes no
   * words — its lead's does — and it is never told to ask its person: its lead does both.
   */
  const led = (ctx: Context): boolean =>
    ctx.agent?.kind === "sub" ||
    (INHERITED !== undefined && INHERITED !== marker(ctx)) ||
    (leading !== undefined && leading !== self) ||
    speaker(ctx).agent_id !== undefined;

  /**
   * The session is here: it leads this process where nothing else does, carries Steery's
   * MCP entry in pi, and opens its door. A sub-agent's door is filed under its lead; one
   * whose lead nothing names opens none.
   */
  const begin = (ctx: Context) => {
    unheld = false;
    live = ctx;
    sessionId = ctx.sessionManager.getSessionId();
    skill = skillBlock(SKILL);
    hold(ctx);
    // The first session here that no other leads is the lead of every process it starts,
    // said before any of them is started.
    if (!led(ctx)) {
      leading = self;
      process.env[LEAD] = marker(ctx);
    }
    if (HARNESS === "pi") {
      signals();
      attachUi(ctx);
    }
    register(ctx);
    if (wanted || (led(ctx) && !leadOf(ctx))) return;
    wanted = true;
    dial();
  };
  /**
   * Answer a `compact` ask a turn the runtime started carries in a file ([`COMPACT_ASK`]),
   * as the door answers one ([`compact`]), before the turn's prompt runs: both harnesses
   * await `session_start` before it, and their prompt waits for the compaction to be over.
   * The answer frame goes to `compacted.json` beside the ask, readable by its owner only;
   * an ask that cannot be read is answered nothing. The ask is taken from its file before it
   * is read: omp's shells copy the process's own environment, which deleting the variable
   * from `process.env` leaves as it was, so a harness a tool starts finds it too.
   */
  const compactAsked = async (ctx: Context, file: string) => {
    const taken = `${file}.taken`;
    let ask: unknown;
    try {
      renameSync(file, taken);
      ask = JSON.parse(readFileSync(taken, "utf8"));
    } catch {
      return;
    } finally {
      rmSync(taken, { force: true });
    }
    if (!ask || typeof ask !== "object" || !("t" in ask) || ask.t !== "ask" || !("op" in ask) || ask.op !== "compact") {
      return;
    }
    const id = "id" in ask ? ask.id : undefined;
    if (typeof id !== "string" || !id) return;
    const before = "before" in ask ? ask.before : undefined;
    const summary = "summary" in ask ? ask.summary : undefined;
    const least = "least" in ask ? ask.least : undefined;
    const said: Said = led(ctx)
      ? { refused: "refused", error: "a sub-agent's conversation takes this only at its lead" }
      : await compact(ctx, id, before, summary, least).catch(
          (error: unknown): Said => ({ refused: "refused", error: String(error) }),
        );
    try {
      writeFileSync(join(dirname(file), "compacted.json"), JSON.stringify({ t: "answer", id, ...said }), { mode: 0o600 });
    } catch {
      // The runtime reads no answer, and says the words as it would without one.
    }
  };
  /**
   * pi: what a kept process the runtime started on a pick of its own refuses, where pi does
   * not run exactly that pick (`<word>: why`): pi takes a model it can only partly match
   * with a warning, and clamps a thinking level it cannot use, where Steery promised its
   * person the one they chose. Read at the process's first start, before its door opens
   * and any words go in; a `pick` through the door later moves it on its own terms.
   */
  const unpicked = (ctx: Context): string | undefined => {
    const model = pi.getFlag?.("steery-model");
    const thinking = pi.getFlag?.("steery-thinking");
    const resolved = ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : "no model";
    if (typeof model === "string" && resolved !== model && !(!model.includes("/") && ctx.model?.id === model)) {
      return `model-missing: ${model} resolved as ${resolved}`;
    }
    const level = pi.getThinkingLevel?.();
    if (typeof thinking === "string" && level !== thinking) {
      return `selection-unsupported: thinking ${thinking} resolved as ${level ?? "none"}`;
    }
    return undefined;
  };
  pi.on("session_start", (event, ctx) => {
    // A pick not met is refused in one line the runtime reads off standard error, and the
    // process ends before anything went in: its turn ends on that refusal.
    const refused = HARNESS === "pi" && event.reason === "startup" ? unpicked(ctx) : undefined;
    if (refused) {
      process.stderr.write(`steery-refused: ${refused}\n`);
      process.exit(1);
    }
    const id = ctx.sessionManager.getSessionId();
    if (sessionId !== undefined && sessionId !== id) {
      clearBackground();
      compacted();
    }
    const stood = HARNESS === "pi" && event.reason === "reload" ? reloading().get(id) : undefined;
    reloading().delete(id);
    if (stood) {
      ({ reminded, turning, began, retrying, retry, continued, dialog, untold } = stood);
      says.splice(0, says.length, ...stood.says);
      ours = new Set(stood.ours);
      calls.clear();
      for (const call of stood.calls) calls.set(call.id, call);
    }
    begin(ctx);
    moved(event, ctx);
    moment("SessionStart", document(ctx, startOf(event.reason, event.previousSessionFile)));
    // Only the process's first start finds the ask: nothing it starts may inherit it.
    const file = process.env[COMPACT_ASK];
    delete process.env[COMPACT_ASK];
    return file ? compactAsked(ctx, file) : undefined;
  });
  // omp moves one session to another in place, without a new start: the door closes and
  // opens again, now for the conversation the session is. Its person's `/new` leaves the
  // conversation it was in for good, as pi's does with a `session_shutdown` of its own; a
  // resume or a fork leaves it to be come back to. pi replaces the whole extension
  // runtime instead — `session_shutdown` here, then `session_start` in a copy built anew —
  // and has neither event.
  const moved = (event: Event, ctx: Context) => {
    live = ctx;
    sessionId = ctx.sessionManager.getSessionId();
    hold(ctx);
    if (HARNESS === "pi") attachUi(ctx);
    if (leading === self) process.env[LEAD] = marker(ctx);
    const gone = typeof event.previousSessionFile === "string" ? basename(event.previousSessionFile, ".jsonl") : "";
    const at = gone.lastIndexOf("_");
    if (HARNESS === "omp" && event.reason === "new" && at >= 0) {
      moment("SessionEnd", {
        session_id: gone.slice(at + 1),
        cwd: ctx.cwd,
        mode: ctx.mode,
        reason: "new",
        at: Date.now(),
      });
    }
  };
  if (HARNESS === "omp") {
    // Words asked for the conversation the session leaves never go into the one it moves
    // to: those not yet handed over are refused `ending`, those handed and not seen taken
    // `no-answer`, and Steery's words of that conversation are forgotten. The door opens
    // again for the conversation the session is now.
    const switched = async (event: Event, ctx: Context, reason: unknown) => {
      const was = sessionId;
      moved(event, ctx);
      if (was === undefined || was === ctx.sessionManager.getSessionId()) return;
      // Until the door opens again, asks the old door carries are refused `ending`; the
      // refusals go out on it before it closes.
      ending = true;
      clearBackground();
      compacted();
      refuseWaiting();
      says.splice(0, says.length);
      ours = new Set();
      turnSays = new Set();
      settled.splice(0, settled.length);
      continued = undefined;
      // The conversation moved to is told what its own answers say.
      untold = false;
      const { promise, resolve } = Promise.withResolvers<void>();
      const yieldTimer = setTimeout(resolve, 0);
      yieldTimer.unref?.();
      await promise;
      if (!wanted) return;
      ending = false;
      cut();
      backoff = REDIAL_MIN_MS;
      dial();
      // The conversation moved to starts a fresh context here, as a start does: a fork or a
      // branch names the conversation it came from.
      moment("SessionStart", document(ctx, startOf(reason, event.previousSessionFile)));
    };
    pi.on("session_switch", (event, ctx) => switched(event, ctx, event.reason));
    pi.on("session_branch", (event, ctx) => switched(event, ctx, "branch"));
  }
  // The person has just sent something: the moment a paragraph reaches the agent. Both
  // harnesses' own notices to their agent arrive as `<system-reminder>` blocks, which the
  // agent reads as the harness speaking; bare text beside the person's turn is read,
  // rightly, as words the person did not write, and a line at the end of the system
  // text is read as nothing much at all.
  pi.on("before_agent_start", async (event, ctx) => {
    live = ctx;
    const turn =
      preparing !== undefined && preparing.prompt === event.prompt
        ? preparing
        : (preparing = { prompt: event.prompt, answer: prepare(event, ctx) });
    const answer = await turn.answer;
    // An answer that did not come in time leaves the session as it was.
    if (quietOf(answer)) untold = true;
    const line = sayOf(answer);
    const systemPrompt =
      skill === undefined || untold || bare() || led(ctx) ? undefined : skilled(event.systemPrompt, skill);
    if (!line && systemPrompt === undefined) return undefined;
    return {
      ...(systemPrompt === undefined ? {} : { systemPrompt }),
      ...(line
        ? {
            message: {
              customType: "steery",
              content: enveloped(line),
              display: false,
            },
          }
        : {}),
    };
  });
  /** A turn the person starts: whose it is, said to the runtime, and the runtime's answer, if it came in time. */
  const prepare = async (event: Event, ctx: Context): Promise<Frame | undefined> => {
    // Steery's words the batch holds are taken once its run starts, or now where the batch
    // joins a run that started ([`heard`], [`started`]).
    // Whose the stretch is now. omp going on with the reminder its stop hook asked for
    // carries on whoever's turn that was.
    const input = typeof event.prompt === "string" ? event.prompt.trim() : "";
    const said = whose(input);
    // omp prepares another turn only once it let go of the one a say's words opened, which
    // it says only once that turn's setup is over ([`droppedWith`]).
    const opener = preparation?.opener;
    if (opener !== undefined && !said.mine.some((one) => one.id === opener)) unprepared(ctx);
    // A run that stopped on an abort takes no more words: omp drains the words left queued
    // at the abort into a run of their own, and prepares it before it says the aborted run's
    // end. That batch opens the next stretch, and the says of the aborted one end now
    // (2026-12-12: a forced steer's run read finished 35 ms after the abort, while its agent
    // worked on it for 2 minutes). pi says the end once, after its last run.
    if (turning && stopped?.stop_reason === "aborted") {
      settleStretch();
      if (HARNESS === "omp") endsOfOver = openRuns;
      turning = false;
    }
    if (!turning) {
      opening = true;
      began = Date.now();
      turnSays = new Set();
      failure = undefined;
      stopped = undefined;
      keptGoing = false;
      // Only a turn's first run can be dropped before it starts. omp 19 prepares each batch it
      // drains into a run that started as it prepares a turn: that batch joins the run, and its
      // words are taken now.
      preparation ??= { says: [], busy: false };
    }
    began ??= Date.now();
    const going = continued !== undefined && input === continued.trim();
    if (going) opening = false;
    else heard(said);
    continued = undefined;
    if (!starting && (ctx.isIdle?.() ?? false)) starting = Promise.withResolvers<void>();
    turning = true;
    retrying = false;
    retry = undefined;
    noteState();
    reminded = false;
    const prompt = typeof event.prompt === "string" ? { prompt: event.prompt } : {};
    return awaited(moment("UserPromptSubmit", document(ctx, prompt)), PROMPT_MS);
  };
  /** The run of the turn being prepared started: the words its batch held are taken. */
  const started = () => {
    const run = preparation;
    preparation = undefined;
    for (const one of says.filter((one) => run?.says.includes(one.id))) took(one);
  };
  pi.on("agent_start", (_event, ctx) => {
    live = ctx;
    preparing = undefined;
    started();
    begun();
    turning = true;
    openRuns++;
    // A run starts only once omp's asked compaction is over, failed or not ([`askedCompaction`]).
    askedCompaction = false;
    began ??= Date.now();
    noteState();
  });
  // omp's own retries between runs: it goes on by itself, so the conversation is not idle.
  // Each try that failed starts the wait for the next, saying which it was and why; the
  // end comes once one went through, or the harness gave up.
  pi.on("auto_retry_start", (event, ctx) => {
    live = ctx;
    retrying = true;
    retry = retryOf(event);
    noteState();
  });
  pi.on("auto_retry_end", (_event, ctx) => {
    live = ctx;
    retrying = false;
    retry = undefined;
    noteState();
  });
  // Words the harness took, as they go into the transcript: its queue just changed. A
  // person's message is input; Steery's, once its batch was read as the turn took it, is
  // read again here and nothing more.
  pi.on("message_start", (event, ctx) => {
    live = ctx;
    const text = spoken(event.message);
    if (text !== undefined) {
      const one = says.find((one) => one.words === text.trim());
      if (one) says.splice(says.indexOf(one), 1);
      writing = one;
      if (!one?.seen) heard({ mine: one ? [one] : [], theirs: !one });
    }
    noteState();
  });
  // Both harnesses write the person's message into the transcript as its `message_end`
  // handlers return: words not heard sooner ([`deliver`]) are heard here. An answer of the
  // model's says whether the turn stands on an error: one that stopped on an error until
  // a later one gets past it, a stopped request saying nothing either way; and how the
  // turn's last answer stopped, as the turn's `Stop` says it.
  pi.on("message_end", (event, ctx) => {
    live = ctx;
    taken(spoken(event.message));
    causeWritten = undefined;
    const answer = event.message as { role?: unknown; stopReason?: unknown; errorMessage?: unknown } | null | undefined;
    if (answer && typeof answer === "object" && answer.role === "assistant") {
      liveEnd(answer);
      if (answer.stopReason === "error") failure = typeof answer.errorMessage === "string" ? answer.errorMessage : "";
      else if (answer.stopReason !== "aborted") failure = undefined;
      stopped = {
        ...(typeof answer.stopReason === "string" ? { stop_reason: answer.stopReason } : {}),
        ...(typeof answer.errorMessage === "string" ? { error_message: answer.errorMessage } : {}),
      };
    }
    noteState();
    return undefined;
  });
  // The assistant message as omp writes it, piece by piece (`live` frames).
  pi.on("message_update", (event) => wrote(event.message));
  // Every other moment the state's fields may change at says them again.
  const changed = (_event: Event, ctx: Context) => {
    live = ctx;
    noteState();
  };
  pi.on("turn_start", changed);
  pi.on("turn_end", changed);
  // A move along the conversation's tree: the same conversation, from another entry.
  pi.on("session_tree", changed);
  // The calls the agent is inside, and the calls made from inside them that still run: a
  // codemode script's calls among them, which its transcript never names as calls of
  // their own. Ids of calls made from inside another are `<parent id>/<n>`, nested as
  // deep as the calls are, and each is filed under the call the agent made.
  const outer = (id: string): Call | undefined => calls.get(id) ?? calls.get(id.split("/")[0] ?? "");
  pi.on("tool_execution_start", (event, ctx) => {
    live = ctx;
    const id = str(event.toolCallId);
    if (!id) return;
    // Named as a Call names it (PROTOCOL.md §4.1): unwrap `xd://` devices and normalize
    // Steery's own tools to `mcp__steery__<tool>`.
    const rawArgs = event.args ?? event.input;
    const unwrapped = unwrapDeviceCall(str(event.toolName), rawArgs);
    const knownServers = knownMcpServers(ctx?.cwd);
    const classified = classifyCallTool(unwrapped.tool, knownServers);
    const own = classified.group === "steery" ? steerys(unwrapped.tool) : undefined;
    const tool = own === undefined ? unwrapped.tool : `mcp__steery__${own}`;
    const args = unwrapped.args;
    const detail = extractCallDetail(tool, args);
    const about = extractCallAbout(tool, args, detail);
    const { group, server } = classified;
    const parent = str(event.parentToolCallId);
    if (!parent) {
      calls.set(id, {
        id,
        tool,
        since: Date.now(),
        ...(group ? { group } : {}),
        ...(server ? { server } : {}),
        ...(detail ? { detail } : {}),
        ...(about ? { about } : {}),
        children: [],
      });
    } else {
      outer(parent)?.children.push({
        id,
        tool,
        ...(detail ? { detail } : {}),
        ...(about ? { about } : {}),
      });
    }
    sendStateNow();
  });
  // omp's `wait` reports background jobs every 500 ms; every other tool streams bounded live
  // output tails from `partialResult` throttled to CALL_OUTPUT_EVERY_MS.
  pi.on("tool_execution_update", (event, ctx) => {
    const call = calls.get(str(event.toolCallId));
    if (!call) return;
    live = ctx;
    const now = Date.now();
    if (event.toolName === "wait") {
      const partial = event.partialResult;
      const details = partial && typeof partial === "object" && "details" in partial ? partial.details : undefined;
      const reported = details && typeof details === "object" && "jobs" in details ? details.jobs : undefined;
      if (waitedOn(call, Array.isArray(reported) ? reported : [], now)) noteState();
      return;
    }
    const text = extractPartialOutput(event.partialResult);
    if (!text || text === call.output) return;
    call.output = text;
    call.output_at = now;
    if (call.output_told === undefined || now - call.output_told >= CALL_OUTPUT_EVERY_MS) {
      call.output_told = now;
      noteState();
    }
  });
  pi.on("tool_execution_end", (event, ctx) => {
    live = ctx;
    const id = str(event.toolCallId);
    const parent = str(event.parentToolCallId);
    if (!parent) {
      if (calls.delete(id)) {
        ended.push({ id, at: Date.now() });
        ended.splice(0, ended.length - ENDED_KEPT);
      }
    } else {
      const call = outer(parent);
      if (call) call.children = call.children.filter((child) => child.id !== id);
    }
    sendStateNow();
  });
  // A dialog of the harness's own waits on its person: a local dialog, never a request.
  pi.on("ui_prompt_start", (event, ctx) => {
    live = ctx;
    const kind = DIALOG_KINDS.find((one) => one === event.kind) ?? "custom";
    dialog = { kind, title: str(event.title), since: Date.now() };
    noteState();
  });
  pi.on("ui_prompt_end", (_event, ctx) => {
    live = ctx;
    dialog = null;
    noteState();
  });
  if (HARNESS === "pi") {
    // pi says when the person switches model or thinking. omp tells an extension of neither
    // (v18.16.0), but its `ctx.model` and `getThinkingLevel` read the session's own as they
    // are now, which the door's look reads again every [`LOOK_EVERY_MS`] ([`current`]).
    pi.on("model_select", changed);
    pi.on("thinking_level_select", changed);
    pi.on("session_compact_failed", (event, ctx) => {
      live = ctx;
      compacted();
      // pi's own overflow recovery could not make the context fit — the model refused the
      // prompt as over its limit and compacting it failed, or failed again — so the run
      // ends on that refusal: what it settles on is a context that is full.
      if (event.reason === "overflow" && event.aborted !== true) overflowed = true;
      noteState();
    });
  }
  /**
   * Who made the compaction `session_before_compact` announces: pi says why itself
   * (`manual`, `threshold`, `overflow`; pi 1.1.0), omp only through its
   * `auto_compaction_start` ([`autoCompaction`]). pi before 1.1.0 says nothing: nothing is
   * written, and the reader says the harness made it, why unrecorded.
   */
  const compactor = (reason: unknown): { by: "harness"; reason?: string } | { by: "person" } | undefined => {
    if (HARNESS === "omp") return autoCompaction ? { by: "harness", ...autoCompaction } : { by: "person" };
    if (reason === "manual") return { by: "person" };
    return typeof reason === "string" ? { by: "harness", reason } : undefined;
  };
  if (HARNESS === "omp") {
    pi.on("auto_compaction_start", (event, ctx) => {
      live = ctx;
      autoCompaction = typeof event.reason === "string" ? { reason: event.reason } : {};
      noteState();
    });
    pi.on("auto_compaction_end", (_event, ctx) => {
      live = ctx;
      autoCompaction = undefined;
      noteState();
    });
  }
  // pi compacts after a run as well as when its person asks, and takes no words until it is
  // done ([`compacting`]). Steery's own compaction is answered here with its summary and
  // cut, and no model runs ([`compact`]); every other compaction passes untouched, after
  // saying who made it ([`COMPACTION`]). One carrying Steery's marker for an ask that already
  // gave up is cancelled: the harness would summarise it with its model.
  pi.on("session_before_compact", (event, ctx) => {
    live = ctx;
    if (HARNESS === "pi") compacting ??= Promise.withResolvers<void>();
    const asked = event.customInstructions;
    const steerys = typeof asked === "string" && asked.startsWith(COMPACT_MARK);
    if (HARNESS === "omp" && !autoCompaction && !steerys) askedCompaction = true;
    noteState();
    if (!steerys) {
      const by = compactor(event.reason);
      const cause = by && JSON.stringify(by);
      if (cause && cause !== causeWritten) {
        try {
          pi.appendEntry?.(COMPACTION, by);
          causeWritten = cause;
        } catch {
          // A transcript that cannot be written says only the compaction.
        }
      }
      return undefined;
    }
    const own = ownCompaction;
    if (own?.marker !== asked) return { cancel: true };
    const preparation = event.preparation && typeof event.preparation === "object" ? event.preparation : {};
    const said = "previousSummary" in preparation ? preparation.previousSummary : undefined;
    const latest = entriesOf(event.branchEntries).findLast((entry) => entry.type === "compaction")?.summary;
    const previous = typeof said === "string" ? said : typeof latest === "string" ? latest : "";
    const tokensBefore = "tokensBefore" in preparation ? preparation.tokensBefore : undefined;
    return {
      compaction: {
        summary: previous ? `${previous}\n\n${own.summary}` : own.summary,
        firstKeptEntryId: own.cut,
        tokensBefore: typeof tokensBefore === "number" ? tokensBefore : 0,
        details: { steery: own.id },
      },
    };
  });
  pi.on("session_compact", (event, ctx) => {
    live = ctx;
    causeWritten = undefined;
    askedCompaction = false;
    const details = entriesOf([event.compactionEntry])[0]?.details;
    const own = ownCompaction;
    if (own && details && typeof details === "object" && "steery" in details && details.steery === own.id) {
      own.seen = true;
    }
    if (HARNESS === "pi") piCompacted(ctx, event.reason);
    noteState();
    // A compacted context lost what Steery said at its start: the runtime owes it again.
    moment("SessionStart", document(ctx, { reason: "compact" }));
  });
  // Every call of a compacted context, whoever compacted it, opens before its summary
  // ([`opened`]), and no call spends a cache breakpoint on its tools ([`unanchored`]).
  pi.on("context", (event, ctx) => {
    const messages = opened(event.messages, ctx.model);
    return messages && { messages };
  });
  pi.on("before_provider_request", (event) => unanchored(event.payload));
  /**
   * Steery's words to keep a turn about to end going, from the runtime (`settle`'s answer,
   * `ok.say`), or none where the door is not open. From protocol 17 this copy says how the
   * turn ended and whether it was already kept going once (`continued`); the runtime holds
   * the rule — whether the turn asked its person, waits on Steery or was parked, failed or
   * stopped, or is a sub-agent's — and the words, which this copy wraps. Before 17 its
   * runtime reads a settle of 16, asked only after a turn of the conversation's own that
   * stopped by itself, and wraps the words.
   */
  const settle = async (continued: boolean, outcome: string): Promise<string | undefined> => {
    if (!welcomed) return undefined;
    const id = nextId();
    const said = awaited(id, SETTLE_MS);
    settling.add(id);
    const frame = { t: "settle", id, continued, outcome };
    if (!send(frame)) moments().waiting.get(id)?.(undefined);
    const answered = await said;
    settling.delete(id);
    const words = sayOf(answered);
    return words ? enveloped(words) : undefined;
  };
  // The turn is about to end: this copy says how, and the runtime's words, if any, keep it
  // going once.
  if (HARNESS === "omp") {
    // omp's own stop hook, which it offers the main session and never a sub-agent. Once
    // is omp's to count: it runs a reminder as a turn of its own, which prepares like any
    // turn the person starts, so only `stop_hook_active` still knows the turn was already
    // reminded. The turn it runs carries on the one that ended ([`continued`]). omp offers
    // it after a run whose last answer failed too (omp 18.4.12 `AgentSession`).
    pi.on("session_stop", async (event, ctx) => {
      live = ctx;
      const last = event.last_assistant_message;
      const how = last && typeof last === "object" && "stopReason" in last ? last.stopReason : undefined;
      const outcome = how === "error" ? "failed" : how === "aborted" ? "interrupted" : "finished";
      const reminder = await settle(event.stop_hook_active === true, outcome);
      if (!reminder) return undefined;
      keptGoing = true;
      continued = reminder;
      return { continue: true, additionalContext: reminder };
    });
  } else {
    // pi's own last word before a run settles: a handler may add entries and ask for one
    // more request, which pi makes inside the same run — no new turn the person started,
    // so `reminded` holds until they start one.
    pi.on("agent_before_settle", async (event, ctx) => {
      live = ctx;
      const outcome =
        event.outcome === "completed" ? "finished" : event.outcome === "aborted" ? "interrupted" : "failed";
      const reminder = await settle(reminded, outcome);
      if (!reminder) return undefined;
      keptGoing = true;
      reminded = true;
      return {
        entries: [{ type: "custom_message", customType: "steery", content: reminder, display: false }],
        continue: true,
      };
    });
  }
  // A call the agent makes. Only the agent's own calls are moments: a call made from inside
  // another is said by the door's `calls`. The moment carries the call as the harness gave
  // it — its tool, its id and its input — and the driver's `hook/read` reads what call it is.
  pi.on("tool_call", async (event, ctx) => {
    live = ctx;
    const tool = called(event);
    if (typeof event.parentToolCallId === "string" && event.parentToolCallId) return undefined;
    const id = moment(
      "PreToolUse",
      document(ctx, { tool_name: event.toolName, tool_use_id: event.toolCallId, tool_input: event.input ?? null }),
    );
    // A call to Steery's own tools goes once the runtime wrote it down: the runtime
    // answers this moment only then. Where the MCP connection names no conversation, that
    // word says whose the call is. Everywhere, it says the order: pi sends one message's
    // calls at once, each on its own request, and they reach the runtime in any order; it
    // applies them in the order their words were written, which is the message's, as pi
    // asks this handler about each call in turn before it sends any.
    if (tool !== undefined) {
      await awaited(id, STAMP_MS);
      return undefined;
    }
    // A shell command a resource's cue names is told, with the call's result, which
    // resource it acts on and who holds it: omp hands a `tool_call` handler's
    // `additionalContext` to the model beside the result; pi delivers the cue in
    // `tool_result` (pi's `tool_call` return shape has no `additionalContext`). Only a
    // shell command waits, and never longer than the bound; anything else goes on at once.
    if (!commandOf(event.input)) return undefined;
    const line = sayOf(await awaited(id, CALL_MS));
    if (!line) return undefined;
    if (HARNESS === "omp") return { additionalContext: enveloped(line) };
    if (typeof event.toolCallId === "string" && event.toolCallId) {
      pendingPreCues.set(event.toolCallId, line);
      while (pendingPreCues.size > 64) {
        const oldest = pendingPreCues.keys().next().value;
        if (oldest === undefined) break;
        pendingPreCues.delete(oldest);
      }
    }
    return undefined;
  });
  pi.on("tool_result", async (event, ctx) => {
    live = ctx;
    noteEntries();
    if (typeof event.parentToolCallId === "string" && event.parentToolCallId) return undefined;
    // The call that came back, by the id the transcript writes it under, and whether it failed.
    const id = moment(
      "PostToolUse",
      document(ctx, { tool_name: event.toolName, tool_use_id: event.toolCallId, is_error: event.isError === true }),
    );
    const callId = typeof event.toolCallId === "string" ? event.toolCallId : undefined;
    const preLine = callId ? pendingPreCues.get(callId) : undefined;
    if (callId && preLine !== undefined) pendingPreCues.delete(callId);
    // A sub-agent works as one long turn: deliver `PostToolUse` `Says::Working` cues when
    // this copy is led, and in pi also deliver any stashed `PreToolUse` shell cue while
    // preserving `structuredContent` alongside `content`.
    const postLine = led(ctx) ? sayOf(await awaited(id, CALL_MS)) : undefined;
    if (HARNESS === "omp") {
      return postLine ? { additionalContext: enveloped(postLine) } : undefined;
    }
    const cues = [preLine, postLine].filter((cue): cue is string => Boolean(cue));
    if (cues.length === 0) return undefined;
    const content = Array.isArray(event.content) ? [...event.content] : [];
    content.push({ type: "text", text: enveloped(cues.join("\n\n")) });
    return {
      content,
      ...(event.structuredContent !== undefined ? { structuredContent: event.structuredContent } : {}),
    };
  });
  // The turn is over. pi's `agent_end` can be followed by a retry, a compaction or queued
  // words, and `agent_settled` is when none is left. omp's run is over at an `agent_end`
  // that does not go on by itself (`willContinue`: a retry, a continuation, its stop hook's
  // reminder), or that yields while work it started runs on in the background or waits to
  // hand its results back, which wakes the conversation later (omp 18.4.12
  // `awaitingAsyncWork`, which an extension is not told apart from a run going on). One
  // that goes on is still the turn. A one-shot run takes no words past its own turn: what
  // waits is answered.
  pi.on(HARNESS === "pi" ? "agent_settled" : "agent_end", (event, ctx) => {
    live = ctx;
    // pi keeps no classification beside the error it recorded: the run's end says, in the
    // conversation's own transcript, that it ended with its context full, for the
    // machine's witness to read beside that error (`witness/failure.rs`, `PI_CONTEXT_FULL`).
    if (overflowed) {
      overflowed = false;
      try {
        pi.appendEntry?.(CONTEXT_FULL, {});
      } catch {
        // A transcript that cannot be written says only the error it holds.
      }
    }
    openRuns = Math.max(0, openRuns - 1);
    // The end of a run whose stretch an abort ended already: the next stretch runs.
    if (endsOfOver > 0) {
      endsOfOver--;
      noteState();
      return;
    }
    if (event.willContinue === true) {
      if (jobs(ctx) === 0) {
        noteState();
        return;
      }
    }
    turnOver(ctx);
  });
  /**
   * The stretch since `began` is over now: a turn Steery's words began says how it ended,
   * for the run its say's aim reports.
   */
  const settleStretch = () => {
    if (began === undefined || turnSays.size === 0) return;
    settled.push({
      began_at: began,
      at: Date.now(),
      says: [...turnSays],
      failed: failure !== undefined,
      ...(failure ? { error: failure } : {}),
    });
    settled.splice(0, settled.length - SETTLED_KEPT);
  };
  /**
   * The turn is over: it ran to its end, or the harness dropped it before its run started
   * ([`unprepared`]). Said to the runtime as its `Stop`.
   */
  const turnOver = (ctx: Context) => {
    begun();
    compacted();
    settleStretch();
    const how = stopped ?? {};
    turnSays = new Set();
    failure = undefined;
    stopped = undefined;
    const carried = keptGoing;
    keptGoing = false;
    turning = false;
    began = undefined;
    calls.clear();
    pendingPreCues.clear();
    if (oneShot(ctx)) refuseWaiting(true);
    noteState();
    moment("Stop", document(ctx, { ...how, continued: carried }));
  };
  /** Let go of all this session holds here: its door and the lead. */
  const letGo = async () => {
    await release();
    shut();
    unlead();
  };
  /** A session that led this process leads it no more: the next here may. */
  const unlead = () => {
    if (leading !== self) return;
    leading = undefined;
    if (INHERITED === undefined) delete process.env[LEAD];
    else process.env[LEAD] = INHERITED;
  };
  const running: Running = {
    /**
     * The loader moves this session onto a newer copy, or pi reloads: this one lets go of
     * the door and the lead, and says where the session stands. Words handed over and not
     * yet seen taken are said `no-answer`; moments the door did not carry wait for the
     * next copy's.
     */
    async stop() {
      ending = true;
      clearBackground();
      unheld = true;
      unhold();
      restoreUi();
      notifyWelcomeWaiters();
      stopOsc?.();
      stopOsc = undefined;
      pendingPreCues.clear();
      await letGo();
      live = undefined;
      return {
        reminded,
        turning,
        preparation,
        began,
        retrying,
        retry,
        continued,
        says: [...says],
        ours: [...ours],
        turnSays: [...turnSays],
        failure,
        settled: [...settled],
        calls: [...calls.values()],
        ended: [...ended],
        dialog,
        untold,
      };
    },
  };
  // Both harnesses wait for this handler before tearing the session down, and pi's RPC
  // mode ends the process straight after: the conversation's end is said before it goes,
  // with how it ends, so the runtime can tell its person closing it from a signal or a run
  // nobody sat at. Its moments go out within a short bound; what does not stays on the
  // process for the next copy's door.
  pi.on("session_shutdown", async (event, ctx) => {
    // pi's `/reload` builds this copy again over the same conversation, which goes on:
    // nothing ended, and the copy built next takes up where it stood and says it started.
    if (HARNESS === "pi" && event.reason === "reload") {
      const id = sessionIdOf(ctx);
      const stood = await running.stop();
      if (id !== undefined) reloading().set(id, stood);
      return;
    }
    ending = true;
    clearBackground();
    cancelPendingDialogs();
    restoreUi();
    notifyWelcomeWaiters();
    live = ctx;
    if (!led(ctx)) osc7501().onExit();
    stopOsc?.();
    stopOsc = undefined;
    pendingPreCues.clear();
    // The conversation's last entries go before the door closes with it.
    await sendEntries().catch(() => {});
    unheld = true;
    unhold();
    await release();
    unlead();
    // pi's own signal handler can reach here inside the dispatch of the signal, before
    // Steery's listener ran ([`signals`]); one turn of the queue lets it. pi's document
    // always says it, `null` for none.
    await Promise.resolve();
    const signal = HARNESS === "pi" ? { signal: signals().by ?? null } : {};
    const id = moment("SessionEnd", document(ctx, { mode: ctx.mode, reason: closing(event, ctx), ...signal }));
    if (wanted && !door) dial();
    await awaited(id, FLUSH_MS);
    shut();
    live = undefined;
    const closedId = sessionIdOf(ctx);
    if (closedId !== undefined) forgotten(closedId);
  });

  // A session already under way that the loader moved onto this copy begins here, with
  // no SessionStart moment: nothing started.
  if (carried.ctx) begin(carried.ctx);

  return running;
}

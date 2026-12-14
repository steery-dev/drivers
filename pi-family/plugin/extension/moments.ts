// The hook documents the driver's `hook/read` reads, and the process-wide queue that keeps
// moments while no door is open.

import { steerys } from "./api.ts";
import type { Context, Event, Frame, Said } from "./api.ts";
import { HARNESS } from "./config.ts";
import { left } from "./context.ts";
import { speaker } from "./lead.ts";

/** How many answered asks the door remembers, so an ask sent again is answered once. */
export const REMEMBERED = 256;

/** How many moments the process keeps while no door is open, oldest dropped first. */
const MOMENTS_KEPT = 256;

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
export function document(ctx: Context, extra: Record<string, unknown> = {}): Record<string, unknown> {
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
export function startOf(reason: unknown, previous: unknown): Record<string, unknown> {
  return {
    ...(typeof reason === "string" && reason ? { reason } : {}),
    ...(typeof previous === "string" && previous ? { previous_session_file: previous } : {}),
  };
}

/** A document written as a call's arguments, or nothing where it is not one. */
export function parsed(text: unknown): unknown {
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
export function called(event: Event): string | undefined {
  const input = event.input && typeof event.input === "object" ? event.input : {};
  const path = "path" in input ? input.path : undefined;
  if (event.toolName === "write" && typeof path === "string" && path.startsWith("xd://")) {
    return steerys(path.slice("xd://".length));
  }
  return steerys(event.toolName);
}

/** The shell command a call runs, where it runs one: a `bash` tool's `command`, in both harnesses. */
export function commandOf(input: unknown): string | undefined {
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
export function signals(): { by?: string } {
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
export function closing(event: Event, ctx: Context): unknown {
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
export type Moment = { id: string; event: string; document: Record<string, unknown> };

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

export function moments(): Moments {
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
export function nextId(): string {
  const kept = moments();
  kept.next += 1;
  return `${process.pid}.${kept.nonce}.${kept.next}`;
}

/** Keep moments for the next door, oldest dropped first past the bound. */
export function keep(...said: Moment[]): void {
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
export function answeredIn(session: string): Map<string, Promise<Said>> {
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
export function forgotten(session: string): void {
  const shared = globalThis as unknown as Record<symbol, Map<string, Map<string, Promise<Said>>> | undefined>;
  shared[Symbol.for("steery.answered")]?.delete(session);
}


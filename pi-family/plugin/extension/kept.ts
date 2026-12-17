// What a copy keeps of a conversation and hands to the next copy ([`Kept`]): the says it
// put in, the calls and turns it saw end, and the guards that read them back.

import type { Context } from "./api.ts";
import { oneLine, str } from "./text.ts";

/**
 * How many ended calls the door's `state` names, newest kept: pi writes the results of a
 * batch of calls run side by side only once the whole batch is over, so the runtime reads
 * when each really ended here.
 */
export const ENDED_KEPT = 64;

/**
 * How many of Steery's turns that ended the door's `state` names, newest kept: how each
 * ended is the run its say's aim reports, and a runtime that was away reads it here.
 */
export const SETTLED_KEPT = 16;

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

/**
 * Steery's own words put in through the door, kept by the say's id until they go into the
 * transcript: the throw whose words they are, where an aim's, and the ids of the later
 * says of that throw answered from these words rather than handed again (`also`). Dated
 * by this process's clock as the harness held them (`queued_at`) and took them into its
 * turn (`taken_at`); `running` where they were queued into a running turn, `again` once a
 * force handed them a second time.
 */
export type Say = {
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
export type Call = {
  id: string;
  tool: string;
  since: number;
  children: { id: string; tool: string }[];
  /** The background jobs it waits on that still run, oldest first; absent: none. */
  jobs?: Job[];
  /** When a change of its jobs' output last reached the `state`. */
  told?: number;
};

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
export type Ended = { id: string; at: number };

/** The kinds of dialog LiveState names; any other of the harness's is `custom`. */
export const DIALOG_KINDS = ["select", "confirm", "input", "editor", "custom"] as const;

/** A dialog of the harness's own waiting on its person. */
export type Dialog = { kind: (typeof DIALOG_KINDS)[number]; title: string; since: number };

/**
 * A turn Steery's words began that ended, by this process's clock: the says it took as
 * Steery's, and whether its last answer stopped on an error it did not get past, with the
 * harness's line for it, where it gave one.
 */
export type Settled = { began_at: number; at: number; says: string[]; failed: boolean; error?: string };

/**
 * Where a session stands in its turn, as one copy hands it to the copy that takes the
 * session over: read field by field, so a field this copy does not know is left behind
 * and one it lacks starts as at a session's start.
 */
export type Kept = {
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
export type Carried = { ctx?: Context; kept?: unknown };

/**
 * A copy running in one session: stopped, it lets go of all it holds and says where the
 * session stands.
 */
export type Running = { stop(): Promise<Kept> };

export function restored(kept: unknown): Kept {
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
export function idsOf(say: Say): string[] {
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
export type Preparation = { opener?: string; says: string[]; busy: boolean };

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
export function isDropped(error: unknown): boolean {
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
export type Retry = { attempt: number; of?: number; error?: string };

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
export function retryOf(event: unknown): Retry | undefined {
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
export function waitedOn(call: Call, reported: unknown[], now: number): boolean {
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
export function reloading(): Map<string, Kept> {
  const shared = globalThis as unknown as Record<symbol, Map<string, Kept> | undefined>;
  const key = Symbol.for("steery.reloading");
  shared[key] ??= new Map();
  return shared[key];
}

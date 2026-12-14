// Steery's extension, written by the runtime once per version, and run by the loader
// `steery setup` writes into each harness's `extensions/` (`loader.ts`).
//
// One extension for pi and for omp, which is pi's fork and keeps its extension API: one copy
// per harness, naming the harness in `config.ts`, and the loader moves every session of a process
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
// APIs differ is a branch on `HARNESS` (`config.ts`), in this folder and nowhere else. Nothing here decides
// anything or stands in a call's way: every handler
// observes, the only waits are short and bounded — a moment's answer, a settle's, and a
// conversation's last moments as it closes — a failure is swallowed, and a Steery that
// is gone leaves the harness exactly as it would be without this file.


import { closeSync, constants, openSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { oneShot, reached, steerys } from "./api.ts";
import type { Api, Context, Event, Frame, Model, Said } from "./api.ts";
import { DOOR, HARNESS, MCP, REGISTERS, SKILL, WORDS } from "./config.ts";
import { cutOf, entriesOf, left, opened, tokenRate, unanchored, worth, writtenAt } from "./context.ts";
import { DIALOG_KINDS, ENDED_KEPT, SETTLED_KEPT, idsOf, isDropped, reloading, restored, retryOf, waitedOn } from "./kept.ts";
import type { Call, Carried, Dialog, Ended, Running, Say, Settled } from "./kept.ts";
import { INHERITED, lead, leadOf, leads, ledByOther, marker, speaker, unlead } from "./lead.ts";
import { reread, signIn, unstartable, unstarted } from "./models.ts";
import type { Unready } from "./models.ts";
import { REMEMBERED, answeredIn, called, closing, commandOf, document, forgotten, keep, moments, nextId, parsed, signals, startOf } from "./moments.ts";
import type { Moment } from "./moments.ts";
import { osc7501 } from "./osc7501.ts";
import { handed, spoken } from "./pictures.ts";
import { skillBlock, skilled } from "./skill.ts";
import { entryId, enveloped, fitted, scalars, shared, str, voiced } from "./text.ts";

/** `O_CLOEXEC` from `<fcntl.h>`, which `node:fs` does not export. */
const O_CLOEXEC = process.platform === "darwin" ? 0x1000000 : 0o2000000;

/** The plugin door version this copy speaks (PROTOCOL.md §4.4). */
const DOOR_VERSION = 1;

/** The most bytes of records one `entries` frame carries, and the largest entry sent whole (PROTOCOL.md §9). */
const RECORDS_MAX = 8 << 20;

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
 * How often what nothing announces — somebody typing, words queued, omp's model and
 * thinking switched — is looked at again while the door is open. Sent only when it changed.
 */
const LOOK_EVERY_MS = 1000;

/**
 * The variable naming a file that holds a `compact` ask, exactly as the door carries one,
 * for a turn the runtime starts: the door opens only as its prompt runs, and the ask must be
 * answered before. The answer goes to `compacted.json` beside it (PROTOCOL.md §4.4).
 */
const COMPACT_ASK = "STEERY_COMPACT";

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
      calls: [...calls.values()].map(({ id, tool, since, children, jobs }) => ({
        id,
        tool,
        since,
        children,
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
   * pi: Steery's MCP entry for this conversation, with headers naming it. pi connects it
   * as the session starts, and a registration the same as the one it holds changes
   * nothing. One pi refuses leaves the harness as it is without Steery.
   */
  const register = (ctx: Context) => {
    if (!registers() || !pi.registerMcpServer) return;
    try {
      pi.registerMcpServer("steery", { ...MCP, headers: callerHeaders(ctx) });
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

  /**
   * The runtime accepted this copy: what was kept goes, then what the conversation is
   * doing, again, then, where the runtime takes them (`entries`), the entries after the
   * last one it holds; and, where it takes them (`live`), the agent's messages as they are
   * written from now on.
   */
  const welcome = (entries: unknown, relays: unknown, programStatus: unknown) => {
    welcomed = true;
    takesLive = relays === true;
    takesProgramStatus = programStatus === true;
    backoff = REDIAL_MIN_MS;
    for (const one of moments().queue.splice(0)) post(one);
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
        if (said.door === DOOR_VERSION && !welcomed) welcome(said.entries, said.live, said.program_status);
        return;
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

  /** Dial the door, where this copy holds the conversation and no door is open or opening. */
  const dial = () => {
    clearTimeout(redial);
    redial = undefined;
    const ctx = live;
    if (!wanted || unheard || door || !ctx || typeof WebSocket === "undefined") return;
    let socket: WebSocket;
    try {
      socket = new WebSocket(DOOR);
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
      const { promise, resolve } = Promise.withResolvers<void>();
      const wait = setTimeout(resolve, 50);
      wait.unref?.();
      await promise;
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
    const running = () => turning || ctx.isIdle?.() === false;
    if (one.taken_at !== undefined || !running() || preparation) return { ok: { stopped: false, running: background(ctx) } };
    let forced = forcing.get(one);
    if (!forced) {
      forced = abortFor(ctx, one, session, running).finally(() => forcing.delete(one));
      forcing.set(one, forced);
    }
    return forced;
  };
  /** [`force`]'s abort of the turn running, for `one`'s words. */
  const abortFor = async (ctx: Context, one: Say, session: string | undefined, running: () => boolean): Promise<Said> => {
    ctx.abort?.();
    const deadline = Date.now() + STOPPED_WITHIN_MS;
    const settled = () => one.taken_at !== undefined || (!running() && idle(ctx) === true);
    while (inSession(session) && !settled() && Date.now() < deadline) {
      const { promise, resolve } = Promise.withResolvers<void>();
      const wait = setTimeout(resolve, 50);
      wait.unref?.();
      await promise;
    }
    if (!inSession(session)) return { refused: "no-answer", error: "the session moved before its turn stopped" };
    if (one.taken_at === undefined && idle(ctx) === true && !one.again && says.includes(one)) {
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
    ledByOther(self) ||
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
    if (!led(ctx)) lead(self, ctx);
    if (HARNESS === "pi") signals();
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
    if (leads(self)) lead(self, ctx);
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
    // Named as a Call names it (PROTOCOL.md §4.1): Steery's own as `mcp__steery__<tool>`.
    const own = steerys(event.toolName);
    const tool = own === undefined ? str(event.toolName) : `mcp__steery__${own}`;
    const parent = str(event.parentToolCallId);
    if (!parent) calls.set(id, { id, tool, since: Date.now(), children: [] });
    else outer(parent)?.children.push({ id, tool });
    sendStateNow();
  });
  // omp's `wait` reports the background jobs it waits on every 500 ms: those still running
  // stand on its call, and leave with it at its end. pi has no `wait`.
  pi.on("tool_execution_update", (event, ctx) => {
    if (event.toolName !== "wait") return;
    const call = calls.get(str(event.toolCallId));
    if (!call) return;
    live = ctx;
    const partial = event.partialResult;
    const details = partial && typeof partial === "object" && "details" in partial ? partial.details : undefined;
    const reported = details && typeof details === "object" && "jobs" in details ? details.jobs : undefined;
    if (waitedOn(call, Array.isArray(reported) ? reported : [], Date.now())) noteState();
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
    const frame = WORDS
      ? { t: "settle", id, continued, outcome }
      : { t: "settle", id, asked: false, parked: false, waiting: false, continued };
    if (!send(frame)) moments().waiting.get(id)?.(undefined);
    const answered = await said;
    settling.delete(id);
    const words = sayOf(answered);
    return words && WORDS ? enveloped(words) : words;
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
      if (!WORDS && (outcome !== "finished" || led(ctx))) return undefined;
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
      if (!WORDS && (outcome !== "finished" || reminded || led(ctx))) return undefined;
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
    unlead(self);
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
    unlead(self);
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

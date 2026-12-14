// The turns of the conversation: who started each, how it runs, and how it ends.

import { oneShot } from "./api.ts";
import { HARNESS, WORDS } from "./config.ts";
import { SETTLED_KEPT } from "./kept.ts";
import { document, moments, nextId } from "./moments.ts";
import { enveloped } from "./text.ts";
import type { Context, Event, Frame } from "./api.ts";
import type { Call, Dialog, Ended, Preparation, Retry, Say, Settled } from "./kept.ts";
import type { Session } from "./session.ts";

/** How long a turn the person starts waits for Steery's paragraph before going on without it. */
const PROMPT_MS = 1500;

/** How long a turn's end waits for Steery's words to keep it going before ending without them. */
const SETTLE_MS = 1000;

export type Turns = {
  reminded: boolean;
  skill: string | undefined;
  untold: boolean;
  preparing: { prompt: unknown; answer: Promise<Frame | undefined> } | undefined;
  starting: PromiseWithResolvers<void> | undefined;
  readonly begun: () => void;
  readonly taken: (text: unknown) => void;
  writing: Say | undefined;
  turnSays: Set<string>;
  continued: string | undefined;
  turning: boolean;
  preparation: Preparation | undefined;
  began: number | undefined;
  openRuns: number;
  endsOfOver: number;
  failure: string | undefined;
  stopped: { stop_reason?: string; error_message?: string } | undefined;
  keptGoing: boolean;
  readonly settled: Settled[];
  retrying: boolean;
  retry: Retry | undefined;
  overflowed: boolean;
  readonly calls: Map<string, Call>;
  readonly ended: Ended[];
  dialog: Dialog | null;
  readonly pendingPreCues: Map<string, string>;
  readonly sayOf: (answered: Frame | undefined) => string | undefined;
  readonly quietOf: (answered: Frame | undefined) => boolean;
  readonly prepare: (event: Event, ctx: Context) => Promise<Frame | undefined>;
  readonly started: () => void;
  readonly changed: (_event: Event, ctx: Context) => void;
  readonly outer: (id: string) => Call | undefined;
  readonly settle: (continued: boolean, outcome: string) => Promise<string | undefined>;
  readonly settleStretch: () => void;
  readonly turnOver: (ctx: Context) => void;
};

export function turns(s: Session): Turns {
  const turns: Turns = {
    // Whether this turn was already reminded to go on: it begins again at every turn the
    // person starts.
    reminded: s.kept.reminded,
    // Steery's skill block for every turn's system prompt, read as the session begins.
    skill: undefined,
    // Once a moment's answer says the runtime tells this session nothing of Steery (a chat's),
    // it stays so: no skill block goes into its system prompt.
    untold: s.kept.untold,
    // The turn `before_agent_start` prepares, until it runs. omp calls the handler again for
    // the same turn where its own system prompt changed while the handler ran, and gives up
    // after a few such calls: the turn is answered as it was the first time, at once.
    preparing: undefined,
    // A turn the harness is preparing — from `before_agent_start` to `agent_start` — reads
    // as idle, and words handed over then would start a turn of their own beside it: they
    // wait until it runs, and go in as words steered into it.
    starting: undefined,
    begun: () => {
      turns.starting?.resolve();
      turns.starting = undefined;
    },
    /**
     * The harness wrote these words into the conversation as the person's message: the say
     * being written is taken, if nothing took it sooner ([`took`]).
     */
    taken: (text: unknown) => {
      if (typeof text !== "string") return;
      if (turns.writing && turns.writing.words === text.trim()) s.saying.took(turns.writing);
      turns.writing = undefined;
    },
    /** The say whose words the harness is writing now, from `message_start` to `message_end`. */
    writing: undefined,
    /**
     * The says the turn running now took as Steery's — that began it, or went on with it
     * while it was Steery's — whatever came into it since: the turn each of them began, as
     * the door's `state` names it, and the run its aim reports.
     */
    turnSays: new Set<string>(s.kept.turnSays),
    /** The reminder this conversation's stop hook last asked omp to go on with. */
    continued: s.kept.continued,
    // Inside a turn from `before_agent_start` until its run is over (`agent_settled`, or an
    // `agent_end` that does not go on by itself), or until the harness drops the turn it
    // prepares ([`unprepared`]): the harness reads as idle while it prepares one, and between
    // the runs it goes on with, and the door must not.
    turning: s.kept.turning,
    /** The turn the harness prepares and has not started, where it prepares one. */
    preparation: s.kept.preparation,
    /** When the turn running now began. */
    began: s.kept.began,
    /**
     * omp's runs started (`agent_start`) whose `agent_end` is still to come, and how many of
     * those ends belong to a stretch an abort already ended ([`prepare`]): omp says an aborted
     * run's `agent_end` only after it prepared, or even started, the run of the words left
     * queued at the abort.
     */
    openRuns: 0,
    endsOfOver: 0,
    /**
     * The harness's line for the error the turn running now last stopped on, `""` where it
     * gave none, until an answer gets past it: the turn failed where it ends so.
     */
    failure: s.kept.failure,
    /** How the turn's last answer stopped, as the harness said it: what its `Stop` document carries. */
    stopped: undefined,
    /** A settle's answer kept the turn running now going once: what its `Stop` document says (`continued`). */
    keptGoing: false,
    /** Steery's turns that ended lately, oldest first, at most [`SETTLED_KEPT`]. */
    settled: s.kept.settled,
    // omp waits between its own retries after `agent_end` and reads as idle meanwhile; it
    // goes on by itself (`auto_retry_start` to `auto_retry_end`). pi's run is not over
    // until `agent_settled`, retries included.
    retrying: s.kept.retrying,
    /** While it waits to retry: the try that failed ([`retryOf`]). */
    retry: s.kept.retry,
    /** pi: this run's overflow recovery failed, so it settles with its context full. */
    overflowed: false,
    /** The calls the agent is inside, by id, oldest first: what the conversation waits on. */
    calls: new Map<string, Call>(s.kept.calls.map((call) => [call.id, call])),
    /** The calls it was inside that ended lately, oldest first, at most [`ENDED_KEPT`]. */
    ended: s.kept.ended,
    /** A dialog of the harness's own waiting on its person. */
    dialog: s.kept.dialog,
    /** In pi, PreToolUse cues stashed by `toolCallId` and delivered on `tool_result`. */
    pendingPreCues: new Map<string, string>(),
    /** The words a moment's or a settle's answer has for the agent: `ok.say`, where it says any. */
    sayOf: (answered: Frame | undefined): string | undefined => {
      const ok = answered?.ok;
      const say = ok && typeof ok === "object" && "say" in ok ? ok.say : undefined;
      return typeof say === "string" && say.trim() ? say : undefined;
    },
    /** Whether a moment's answer says the runtime tells this session nothing of Steery: `ok.quiet`. */
    quietOf: (answered: Frame | undefined): boolean => {
      const ok = answered?.ok;
      return !!ok && typeof ok === "object" && "quiet" in ok && ok.quiet === true;
    },
    /** A turn the person starts: whose it is, said to the runtime, and the runtime's answer, if it came in time. */
    prepare: async (event: Event, ctx: Context): Promise<Frame | undefined> => {
      // Steery's words the batch holds are taken once its run starts, or now where the batch
      // joins a run that started ([`heard`], [`started`]).
      // Whose the stretch is now. omp going on with the reminder its stop hook asked for
      // carries on whoever's turn that was.
      const input = typeof event.prompt === "string" ? event.prompt.trim() : "";
      const said = s.saying.whose(input);
      // omp prepares another turn only once it let go of the one a say's words opened, which
      // it says only once that turn's setup is over ([`droppedWith`]).
      const opener = turns.preparation?.opener;
      if (opener !== undefined && !said.mine.some((one) => one.id === opener)) s.saying.unprepared(ctx);
      // A run that stopped on an abort takes no more words: omp drains the words left queued
      // at the abort into a run of their own, and prepares it before it says the aborted run's
      // end. That batch opens the next stretch, and the says of the aborted one end now
      // (2026-12-12: a forced steer's run read finished 35 ms after the abort, while its agent
      // worked on it for 2 minutes). pi says the end once, after its last run.
      if (turns.turning && turns.stopped?.stop_reason === "aborted") {
        turns.settleStretch();
        if (HARNESS === "omp") turns.endsOfOver = turns.openRuns;
        turns.turning = false;
      }
      if (!turns.turning) {
        s.saying.opening = true;
        turns.began = Date.now();
        turns.turnSays = new Set();
        turns.failure = undefined;
        turns.stopped = undefined;
        turns.keptGoing = false;
        // Only a turn's first run can be dropped before it starts. omp 19 prepares each batch it
        // drains into a run that started as it prepares a turn: that batch joins the run, and its
        // words are taken now.
        turns.preparation ??= { says: [], busy: false };
      }
      turns.began ??= Date.now();
      const going = turns.continued !== undefined && input === turns.continued.trim();
      if (going) s.saying.opening = false;
      else s.saying.heard(said);
      turns.continued = undefined;
      if (!turns.starting && (ctx.isIdle?.() ?? false)) turns.starting = Promise.withResolvers<void>();
      turns.turning = true;
      turns.retrying = false;
      turns.retry = undefined;
      s.feed.noteState();
      turns.reminded = false;
      const prompt = typeof event.prompt === "string" ? { prompt: event.prompt } : {};
      return s.door.awaited(s.door.moment("UserPromptSubmit", document(ctx, prompt)), PROMPT_MS);
    },
    /** The run of the turn being prepared started: the words its batch held are taken. */
    started: () => {
      const run = turns.preparation;
      turns.preparation = undefined;
      for (const one of s.saying.says.filter((one) => run?.says.includes(one.id))) s.saying.took(one);
    },
    // Every other moment the state's fields may change at says them again.
    changed: (_event: Event, ctx: Context) => {
      s.live = ctx;
      s.feed.noteState();
    },
    // The calls the agent is inside, and the calls made from inside them that still run: a
    // codemode script's calls among them, which its transcript never names as calls of
    // their own. Ids of calls made from inside another are `<parent id>/<n>`, nested as
    // deep as the calls are, and each is filed under the call the agent made.
    outer: (id: string): Call | undefined => turns.calls.get(id) ?? turns.calls.get(id.split("/")[0] ?? ""),
    /**
     * Steery's words to keep a turn about to end going, from the runtime (`settle`'s answer,
     * `ok.say`), or none where the door is not open. From protocol 17 this copy says how the
     * turn ended and whether it was already kept going once (`continued`); the runtime holds
     * the rule — whether the turn asked its person, waits on Steery or was parked, failed or
     * stopped, or is a sub-agent's — and the words, which this copy wraps. Before 17 its
     * runtime reads a settle of 16, asked only after a turn of the conversation's own that
     * stopped by itself, and wraps the words.
     */
    settle: async (continued: boolean, outcome: string): Promise<string | undefined> => {
      if (!s.door.welcomed) return undefined;
      const id = nextId();
      const said = s.door.awaited(id, SETTLE_MS);
      s.door.settling.add(id);
      const frame = WORDS
        ? { t: "settle", id, continued, outcome }
        : { t: "settle", id, asked: false, parked: false, waiting: false, continued };
      if (!s.door.send(frame)) moments().waiting.get(id)?.(undefined);
      const answered = await said;
      s.door.settling.delete(id);
      const words = turns.sayOf(answered);
      return words && WORDS ? enveloped(words) : words;
    },
    /**
     * The stretch since `began` is over now: a turn Steery's words began says how it ended,
     * for the run its say's aim reports.
     */
    settleStretch: () => {
      if (turns.began === undefined || turns.turnSays.size === 0) return;
      turns.settled.push({
        began_at: turns.began,
        at: Date.now(),
        says: [...turns.turnSays],
        failed: turns.failure !== undefined,
        ...(turns.failure ? { error: turns.failure } : {}),
      });
      turns.settled.splice(0, turns.settled.length - SETTLED_KEPT);
    },
    /**
     * The turn is over: it ran to its end, or the harness dropped it before its run started
     * ([`unprepared`]). Said to the runtime as its `Stop`.
     */
    turnOver: (ctx: Context) => {
      turns.begun();
      s.compaction.compacted();
      turns.settleStretch();
      const how = turns.stopped ?? {};
      turns.turnSays = new Set();
      turns.failure = undefined;
      turns.stopped = undefined;
      const carried = turns.keptGoing;
      turns.keptGoing = false;
      turns.turning = false;
      turns.began = undefined;
      turns.calls.clear();
      turns.pendingPreCues.clear();
      if (oneShot(ctx)) s.ops.refuseWaiting(true);
      s.feed.noteState();
      s.door.moment("Stop", document(ctx, { ...how, continued: carried }));
    },
  };
  return turns;
}

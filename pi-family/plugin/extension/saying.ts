// Steery's words handed to the conversation (`say`): queued, taken, or refused.

import { HARNESS } from "./config.ts";
import { idsOf, isDropped } from "./kept.ts";
import { unstartable, unstarted } from "./models.ts";
import { answeredIn } from "./moments.ts";
import { handed } from "./pictures.ts";
import type { Context, Said } from "./api.ts";
import type { Say } from "./kept.ts";
import type { Unready } from "./models.ts";
import type { Session } from "./session.ts";

/** How many of Steery's says the door keeps until it sees their words go in. */
const SAYS_KEPT = 32;

/**
 * How long words put in through the door may take to be held by the harness — queued
 * into its running turn, or a turn starting with them — before the door says they were
 * not: under the ten seconds the runtime waits for its answer. Once held, they are waited
 * on for as long as the harness takes to take them in.
 */
const HELD_WITHIN_MS = 8000;

export type Saying = {
  readonly pending: {
    words: string;
    throw: string | undefined;
    handed: boolean;
    say?: Say;
    said: Promise<Said>;
    answer(said: Said): void;
  }[];
  readonly says: Say[];
  readonly saidOf: (say: Say) => Said;
  readonly takes: Map<string, ((said: Said) => void)[]>;
  readonly settleSay: (say: Say, said: Said) => void;
  readonly queued: (say: Say) => void;
  readonly took: (say: Say) => void;
  readonly lost: (say: Say, word: "not-taken" | Unready["word"], error: string) => void;
  readonly forcing: Map<Say, Promise<Said>>;
  ours: Set<string>;
  opening: boolean;
  readonly whose: (batch: string) => { mine: Say[]; theirs: boolean };
  readonly heard: ({ mine, theirs }: { mine: Say[]; theirs: boolean }) => void;
  readonly strand: (ctx: Context) => void;
  readonly dropping: (ctx: Context) => void;
  readonly unprepared: (ctx: Context) => void;
  readonly droppedWith: (ctx: Context, say: Say, error: unknown) => boolean;
  readonly deliver: (
    ctx: Context,
    id: string,
    words: string,
    mode: "steer" | "queue",
    thrown: string | undefined,
    alone: boolean,
  ) => Promise<Said>;
};

export function saying(s: Session): Saying {
  const saying: Saying = {
    /**
     * Words handed over through the door, until the harness is seen holding them: the throw
     * whose words they are, where an aim's, the say they went in under once handed, and the
     * answer they will be said with.
     */
    pending: [],
    /**
     * Steery's own words, put in through `say` and kept by the say's id until the harness is
     * seen taking them as input (`seen` once a batch held them, dropped once their message
     * goes into the transcript): what tells a turn Steery started from one its person did.
     */
    says: s.kept.says,
    /** A say's answer: when the harness held its words, and took them, as far as it has. */
    saidOf: (say: Say): Said => ({
      ok: {
        ...(say.queued_at !== undefined ? { queued_at: say.queued_at } : {}),
        ...(say.taken_at !== undefined ? { taken_at: say.taken_at } : {}),
      },
    }),
    /** Says asked again while the harness holds their words, by say id: answered once taken, or let go. */
    takes: new Map<string, ((said: Said) => void)[]>(),
    /**
     * Say what became of `say`'s words to everything waiting on them: its first ask, its asks
     * again, and the answer remembered for its ids ([`addressed`]). A refusal is forgotten
     * there, so the next ask of the say acts afresh.
     */
    settleSay: (say: Say, said: Said) => {
      for (const one of saying.pending.filter((one) => one.say === say)) one.answer(said);
      const answered = s.sessionId === undefined ? undefined : answeredIn(s.sessionId);
      for (const id of idsOf(say)) {
        if (answered?.has(id)) {
          if ("refused" in said) answered.delete(id);
          else answered.set(id, Promise.resolve(said));
        }
        for (const waiter of saying.takes.get(id) ?? []) waiter(said);
        saying.takes.delete(id);
      }
    },
    /** The harness holds `say`'s words now: queued into its turn, or a turn starting with them. */
    queued: (say: Say) => {
      if (say.queued_at !== undefined) return;
      say.queued_at = Date.now();
      for (const one of saying.pending.filter((one) => one.say === say)) one.answer(saying.saidOf(say));
    },
    /**
     * The harness took `say`'s words into its turn now: the run of a turn whose batch held
     * them started ([`started`]), or their message was written (`message_start`,
     * `message_end`). The first is their time.
     */
    took: (say: Say) => {
      if (say.taken_at !== undefined) return;
      say.taken_at = Date.now();
      say.queued_at ??= say.taken_at;
      saying.settleSay(say, saying.saidOf(say));
    },
    /**
     * The harness let `say`'s words go without taking them: nothing of them is in. `word`
     * says why: `not-taken` where its turn ended and its queue let them go, which the runtime
     * hands again once; `model-missing` or `signed-out` where it threw before it took them
     * ([`unstarted`]), which goes back to the person.
     */
    lost: (say: Say, word: "not-taken" | Unready["word"], error: string) => {
      if (saying.says.includes(say)) saying.says.splice(saying.says.indexOf(say), 1);
      saying.settleSay(say, { refused: word, error });
    },
    /**
     * The says a force is aborting a turn for now, with what it answers: their words wait on
     * that abort, never let go meanwhile ([`strand`]), and a second force of one waits on the
     * first, never aborting the turn that is taking them.
     */
    forcing: new Map<Say, Promise<Said>>(),
    /**
     * The says whose words began the stretch of the turn running now: none where its person
     * started it, or put words of their own into it. The one turn a `stop` may stop is the
     * stretch of the say it names.
     */
    ours: new Set<string>(s.kept.ours),
    /** A turn began, and the input it began with is still to be read. */
    opening: false,
    /** Steery's says among a batch of input, and whether anything else is in it: the person's. */
    whose: (batch: string): { mine: Say[]; theirs: boolean } => {
      let rest = `\n\n${batch.trim()}\n\n`;
      const mine = saying.says.filter((one) => rest.includes(`\n\n${one.words}\n\n`));
      for (const one of mine) rest = rest.replace(`\n\n${one.words}\n\n`, "\n\n");
      return { mine, theirs: rest.trim() !== "" };
    },
    /**
     * Input the harness is taking now, and so whose the turn's stretch is: words of the
     * person's make it theirs; Steery's words that open a turn, or follow one that has done
     * its work (`queue`), begin a stretch of Steery's; Steery's words steered into a turn
     * join whoever's it is, so a turn of the person's never becomes Steery's to stop. Steery's
     * words are taken now, or, in a turn still being prepared, once its run starts ([`started`]).
     */
    heard: ({ mine, theirs }: { mine: Say[]; theirs: boolean }) => {
      const began = saying.opening;
      saying.opening = false;
      for (const one of mine) {
        one.seen = true;
        if (s.turns.preparation) s.turns.preparation.says.push(one.id);
        else saying.took(one);
      }
      if (theirs) saying.ours = new Set();
      else if (began || mine.some((one) => one.mode === "queue")) saying.ours = new Set(mine.flatMap(idsOf));
      else if (saying.ours.size > 0) for (const id of mine.flatMap(idsOf)) saying.ours.add(id);
      for (const id of saying.ours) s.turns.turnSays.add(id);
    },
    /**
     * Words queued into a running turn that the harness let go unseen: no turn runs, nothing
     * waits to go in, and nothing took them ([`lost`]).
     */
    strand: (ctx: Context) => {
      if (s.feed.idle(ctx) !== true || s.turns.starting || s.compaction.compacting) return;
      for (const say of saying.says.filter(
        (say) => say.running && !saying.forcing.has(say) && say.queued_at !== undefined && say.taken_at === undefined,
      )) {
        saying.lost(say, "not-taken", "its turn ended, and its queue dropped the words");
      }
    },
    /**
     * The turn being prepared reads busy, or, read busy before, reads idle again with no run
     * started: the harness dropped it ([`unprepared`]). A harness that never read busy while
     * it prepared — pi — is never read as dropping one.
     */
    dropping: (ctx: Context) => {
      if (!s.turns.preparation) return;
      const reads = ctx.isIdle?.();
      if (reads === false) s.turns.preparation.busy = true;
      else if (reads === true && s.turns.preparation.busy) saying.unprepared(ctx);
    },
    /**
     * The harness dropped the turn it prepared before its run started: the turn is over as
     * one that ran is ([`turnOver`]), stopped, with none of its batch's words in. Only the
     * say whose own words started it is let go, so the runtime hands them again; Steery's
     * words given to the harness's queue are not, while it may still hold them ([`strand`]).
     */
    unprepared: (ctx: Context) => {
      const dropped = s.turns.preparation;
      if (!dropped) return;
      s.turns.preparation = undefined;
      s.turns.preparing = undefined;
      for (const one of saying.says.filter((one) => dropped.says.includes(one.id))) {
        one.seen = false;
        for (const id of idsOf(one)) s.turns.turnSays.delete(id);
      }
      const opener = saying.says.find((one) => one.id === dropped.opener && one.taken_at === undefined);
      if (opener) saying.lost(opener, "not-taken", "the harness dropped its turn before it started");
      if (s.turns.turning) {
        s.turns.stopped ??= { stop_reason: "aborted" };
        s.turns.turnOver(ctx);
      } else {
        s.turns.begun();
        s.feed.noteState();
      }
    },
    /**
     * omp rejected the words of `say` it was given with `error`: where it dropped them before
     * a run took them, they are let go `not-taken`, with the turn they would have started
     * ([`unprepared`]). Whether it did. omp says so only once that turn's setup is over, maybe
     * after the drop was read and the say handed again: words already let go are not these.
     */
    droppedWith: (ctx: Context, say: Say, error: unknown): boolean => {
      if (!isDropped(error)) return false;
      if (say.taken_at !== undefined || !saying.says.includes(say)) return true;
      if (s.turns.preparation?.opener === say.id) saying.unprepared(ctx);
      else saying.lost(say, "not-taken", "the harness dropped its words before a turn took them");
      return true;
    },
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
    deliver: (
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
        const handing = saying.pending.find((one) => one.throw === thrown);
        if (handing) {
          return handing.said.then((said) =>
            "refused" in said && said.refused !== "no-answer" && said.refused !== "ending"
              ? saying.deliver(ctx, id, words, mode, thrown, alone)
              : said,
          );
        }
        const waiting = saying.says.find((one) => one.throw === thrown);
        if (waiting && s.feed.idle(ctx) === true) saying.says.splice(saying.says.indexOf(waiting), 1);
        else if (waiting) {
          if (!waiting.also.includes(id) && waiting.id !== id) waiting.also.push(id);
          if (idsOf(waiting).some((one) => saying.ours.has(one))) saying.ours.add(id);
          before = waiting;
        }
      }
      const { promise, resolve } = Promise.withResolvers<Said>();
      // omp moves a session to another conversation in place: words are only ever handed
      // to, or heard in, the conversation they were asked for.
      const session = s.sessionId;
      const here = () => s.inSession(session);
      const one: (typeof saying.pending)[number] = {
        words: before?.words ?? words.trim(),
        throw: thrown,
        handed: before !== undefined,
        ...(before ? { say: before } : {}),
        said: promise,
        answer(said: Said) {
          const at = saying.pending.indexOf(one);
          if (at < 0) return;
          saying.pending.splice(at, 1);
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
      saying.pending.push(one);
      if (before) {
        if (before.queued_at !== undefined) one.answer(saying.saidOf(before));
        return promise;
      }
      const send = async () => {
        if (!saying.pending.includes(one)) return;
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
          if (!saying.pending.includes(one)) return;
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
          if (!s.feed.quiet(ctx)) {
            one.answer({
              refused: "harness-busy",
              error: "a turn runs, words wait, or somebody types in the conversation",
            });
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
        saying.says.push(say);
        if (saying.says.length > SAYS_KEPT) saying.says.shift();
        // Idle, the words open a turn the harness prepares until its run starts.
        if (!running) s.turns.preparation = { opener: id, says: [], busy: false };
        try {
          // pi reads `deliverAs` only while a turn runs, and refuses words without it then;
          // idle, the same call starts a turn. omp queues words given `deliverAs` even when
          // idle, where nothing takes them until some later turn: idle, they go in as the
          // person's own words would, which starts one.
          const content = handed(words);
          const sent =
            HARNESS === "pi" || running ? s.pi.sendUserMessage(content, { deliverAs }) : s.pi.sendUserMessage(content);
          if (sent instanceof Promise) {
            // omp's call settles once the turn its words started ends. Idle, it throws before
            // it takes them where it finds no model or credentials after all: nothing went in.
            // It throws too where it dropped them before a run took them ([`droppedWith`]).
            sent.catch(async (error: unknown) => {
              try {
                if (saying.droppedWith(ctx, say, error) || say.taken_at !== undefined) return;
                if (running) {
                  if (saying.pending.includes(one)) one.answer({ refused: "no-answer", error: String(error) });
                  return;
                }
                const why = await unstarted(ctx, error);
                if (say.taken_at !== undefined) return;
                if (!saying.pending.includes(one)) return saying.lost(say, why.word, why.error);
                if (saying.says.includes(say)) saying.says.splice(saying.says.indexOf(say), 1);
                one.answer({ refused: why.word, error: why.error });
              } catch {
                if (saying.pending.includes(one)) one.answer({ refused: "ending" });
              }
            });
          }
        } catch (error) {
          one.handed = false;
          if (s.turns.preparation?.opener === id) s.turns.preparation = undefined;
          if (saying.says.includes(say)) saying.says.splice(saying.says.indexOf(say), 1);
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
          if (s.ending || s.live !== ctx || !here() || say.queued_at !== undefined || !saying.says.includes(say))
            return;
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
            if (!running && s.turns.preparation?.opener === id) s.turns.preparation.busy = true;
            saying.queued(say);
            return;
          }
          tries += 1;
          if (tries === 1) queueMicrotask(look);
          else if (tries === 2) s.bgImmediate(look);
          else s.bgTimeout(look, tries <= 6 ? 2 : 10);
        };
        look();
      };
      void (async () => {
        try {
          while (!s.ending && (s.turns.starting || s.compaction.compacting))
            await (s.turns.starting ?? s.compaction.compacting)?.promise;
          await send();
        } catch {
          if (saying.pending.includes(one)) one.answer({ refused: "ending" });
        }
      })();
      return promise;
    },
  };
  return saying;
}

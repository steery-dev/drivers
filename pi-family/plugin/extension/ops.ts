// The runtime's asks over the door: pick a model, stop or force a turn, answer.

import { oneShot } from "./api.ts";
import { HARNESS } from "./config.ts";
import { idsOf } from "./kept.ts";
import { reread, signIn, unstarted } from "./models.ts";
import { REMEMBERED, answeredIn } from "./moments.ts";
import { handed } from "./pictures.ts";
import type { Context, Frame, Model, Said } from "./api.ts";
import type { Say } from "./kept.ts";
import type { Unready } from "./models.ts";
import type { Session } from "./session.ts";

/**
 * How long a stop waits for the conversation to go idle before it says a turn still runs:
 * under the 2.8 s the runtime waits for its answer, inside the one stop's 3 s graceful
 * window, after which the runtime ends the process anyway (`attach/native.rs` `GRACEFUL`).
 */
const STOPPED_WITHIN_MS = 2500;

export type Ops = {
  readonly pick: (ctx: Context, model: unknown, thinking: unknown) => Promise<Said>;
  readonly background: (ctx: Context) => string[];
  readonly stop: (ctx: Context, say: unknown) => Promise<Said>;
  readonly force: (ctx: Context, say: unknown) => Promise<Said>;
  readonly abortFor: (ctx: Context, one: Say, session: string | undefined, running: () => boolean) => Promise<Said>;
  readonly answer: (request: Frame) => Promise<Said> | Said;
  readonly addressed: (id: string, request: Frame) => Promise<Said>;
  readonly refuseWaiting: (ran?: boolean) => void;
};

export function ops(s: Session): Ops {
  const ops: Ops = {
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
    pick: async (ctx: Context, model: unknown, thinking: unknown): Promise<Said> => {
      const session = s.sessionId;
      if (
        (model !== undefined && typeof model !== "string") ||
        (thinking !== undefined && typeof thinking !== "string")
      ) {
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
          HARNESS === "pi"
            ? "run /reload in it when it is idle, or restart it"
            : `restart omp (omp --resume ${session})`;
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
          if ((await s.pi.setModel?.(found)) === true) return undefined;
          return {
            word: "signed-out",
            error: `${HARNESS} has no credentials for ${found.provider}/${found.id}: ${signIn(found.provider)}`,
          };
        } catch (error) {
          return {
            word: "model-missing",
            error: still(`could not set the model ${found.provider}/${found.id}: ${String(error)}`),
          };
        }
      };
      if (model !== undefined) {
        if (!s.pi.setModel || (!ctx.models?.resolve && !ctx.modelRegistry?.find)) {
          return { refused: "selection-unsupported", error: `this ${HARNESS} cannot switch models` };
        }
        let found = lookup(model);
        if (!found && (await again())) {
          if (!s.inSession(session)) return moved(false);
          found = lookup(model);
        }
        if (!found) return { refused: "model-missing", error: still(`does not know the model ${model}`) };
        let unset = await set(found);
        if (unset && s.inSession(session) && (await again())) {
          if (!s.inSession(session)) return moved(false);
          unset = await set(lookup(model) ?? found);
        }
        if (!s.inSession(session)) return moved(!unset);
        if (unset) return { refused: unset.word, error: unset.error };
      }
      if (thinking !== undefined) {
        if (!s.pi.setThinkingLevel) {
          return { refused: "selection-unsupported", error: `this ${HARNESS} cannot set thinking` };
        }
        s.pi.setThinkingLevel(thinking);
        // Both harnesses hold a level to what the session's own copy of its model can do, a
        // copy taken from the catalog before the files were read again: the model is set
        // again from the catalog read now, then the level.
        if (s.feed.current(ctx).thinking !== thinking && (await again())) {
          if (!s.inSession(session)) return moved(true);
          const held = s.feed.current(ctx).model;
          const fresh = held === undefined ? undefined : lookup(held);
          if (fresh) await set(fresh);
          if (!s.inSession(session)) return moved(true);
          s.pi.setThinkingLevel(thinking);
        }
      }
      s.feed.noteState();
      const now = s.feed.current(ctx);
      if (thinking !== undefined && now.thinking !== thinking) {
        return {
          refused: "selection-unsupported",
          error: still(`holds ${now.model ?? "its model"} at ${now.thinking ?? "no"} thinking, not ${thinking}`),
        };
      }
      return { ok: now };
    },
    /**
     * What the harness keeps running past a turn's stop, by name: an abort ends the turn and
     * leaves these going ([`Context.getAsyncJobSnapshot`]). None from a harness that has none.
     */
    background: (ctx: Context): string[] => {
      const running = s.feed.snapshot(ctx)?.running;
      return Array.isArray(running) ? running.map((job) => job?.label || job?.type || job?.id || "a job") : [];
    },
    /**
     * Abort a turn, and say so once no turn runs; with none running, nothing is stopped
     * (`stopped: false`). Either way it says what still runs past the turn (`running`), which
     * a stop that ends everything has not done. Named by a `say`, it is Steery's cancel of its
     * own words: only while the stretch running now is that say's ([`ours`]) and no words of
     * the person's wait to go into it. Any other turn is the person's, or holds their words,
     * and is refused `other-turn` with why. Named by no say, it is the person's own stop, said
     * from Steery (their Pause): whatever turn of this conversation runs stops.
     */
    stop: async (ctx: Context, say: unknown): Promise<Said> => {
      const session = s.sessionId;
      if (say !== undefined && (typeof say !== "string" || !say)) {
        return {
          refused: "refused",
          error: "a stop must name the say whose turn it stops, or no say for the person's own stop",
        };
      }
      if (!ctx.abort) return { refused: "selection-unsupported", error: `this ${HARNESS} cannot abort` };
      const running = () => s.turns.turning || ctx.isIdle?.() === false;
      if (!running()) return { ok: { stopped: false, running: ops.background(ctx) } };
      if (say !== undefined && !s.saying.ours.has(say)) {
        const waiting = s.saying.says.some((one) => idsOf(one).includes(say) && !one.seen);
        return {
          refused: "other-turn",
          error: waiting
            ? "its words wait to go into a turn of the person"
            : "the turn that runs is not the turn that its words started",
        };
      }
      if (say !== undefined && ctx.hasPendingMessages?.() === true && !s.saying.says.some((one) => !one.seen)) {
        return { refused: "other-turn", error: "the person's own words wait to go into it" };
      }
      ctx.abort();
      const deadline = Date.now() + STOPPED_WITHIN_MS;
      // A turn still being prepared is dropped by the abort, maybe silently ([`dropping`]).
      const stopping = () => {
        s.saying.dropping(ctx);
        return running();
      };
      while (s.inSession(session) && stopping() && Date.now() < deadline) {
        const { promise, resolve } = Promise.withResolvers<void>();
        const wait = setTimeout(resolve, 50);
        wait.unref?.();
        await promise;
      }
      if (!s.inSession(session)) return { refused: "no-answer", error: "the session moved before its turn stopped" };
      s.feed.noteState();
      return running()
        ? { refused: "no-answer", error: "a turn still runs" }
        : { ok: { stopped: true, running: ops.background(ctx) } };
    },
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
    force: async (ctx: Context, say: unknown): Promise<Said> => {
      const session = s.sessionId;
      if (typeof say !== "string" || !say)
        return { refused: "refused", error: "a force must name the say whose words it forces in" };
      if (!ctx.abort) return { refused: "selection-unsupported", error: `this ${HARNESS} cannot abort` };
      const one = s.saying.says.find((one) => idsOf(one).includes(say));
      if (!one) {
        return session !== undefined && answeredIn(session).has(say)
          ? { ok: { stopped: false, running: ops.background(ctx) } }
          : { refused: "refused", error: "no words of that say wait here" };
      }
      const running = () => s.turns.turning || ctx.isIdle?.() === false;
      if (one.taken_at !== undefined || !running() || s.turns.preparation)
        return { ok: { stopped: false, running: ops.background(ctx) } };
      let forced = s.saying.forcing.get(one);
      if (!forced) {
        forced = ops.abortFor(ctx, one, session, running).finally(() => s.saying.forcing.delete(one));
        s.saying.forcing.set(one, forced);
      }
      return forced;
    },
    /** [`force`]'s abort of the turn running, for `one`'s words. */
    abortFor: async (ctx: Context, one: Say, session: string | undefined, running: () => boolean): Promise<Said> => {
      ctx.abort?.();
      const deadline = Date.now() + STOPPED_WITHIN_MS;
      const settled = () => one.taken_at !== undefined || (!running() && s.feed.idle(ctx) === true);
      while (s.inSession(session) && !settled() && Date.now() < deadline) {
        const { promise, resolve } = Promise.withResolvers<void>();
        const wait = setTimeout(resolve, 50);
        wait.unref?.();
        await promise;
      }
      if (!s.inSession(session)) return { refused: "no-answer", error: "the session moved before its turn stopped" };
      if (one.taken_at === undefined && s.feed.idle(ctx) === true && !one.again && s.saying.says.includes(one)) {
        one.again = true;
        one.running = false;
        one.starting = Date.now();
        s.turns.preparation = { opener: one.id, says: [], busy: false };
        try {
          const sent = s.pi.sendUserMessage(handed(one.words));
          if (sent instanceof Promise) {
            sent.catch(async (error: unknown) => {
              try {
                if (s.saying.droppedWith(ctx, one, error) || one.taken_at !== undefined) return;
                const why = await unstarted(ctx, error);
                if (one.taken_at === undefined) s.saying.lost(one, why.word, why.error);
              } catch {
                // Context became stale before the late rejection was handled.
              }
            });
          }
        } catch (error) {
          if (s.turns.preparation?.opener === one.id) s.turns.preparation = undefined;
          const why = await unstarted(ctx, error);
          s.saying.lost(one, why.word, why.error);
        }
      }
      s.feed.noteState();
      // Neither taken, handed again, nor stopped: the turn aborted runs on.
      return one.taken_at === undefined && !one.again && running()
        ? { refused: "no-answer", error: "a turn still runs" }
        : { ok: { stopped: true, running: ops.background(ctx) } };
    },
    /**
     * What one ask of the runtime's asks, answered. A sub-agent's copy — whose conversation
     * is its lead's — takes no words, no pick, no stop and no compaction. A conversation's own copy takes
     * words and picks where a person is at it (`tui`, `rpc`) or a turn runs: a one-shot run's
     * words before its own turn would start a turn of their own ahead of the run's words.
     */
    answer: (request: Frame): Promise<Said> | Said => {
      const ctx = s.live;
      const op = request.op;
      if (s.ending || !s.door.wanted || !ctx) return { refused: "ending" };
      if (s.lifecycle.led(ctx))
        return { refused: "refused", error: "a sub-agent's conversation takes this only at its lead" };
      if ((op === "say" || op === "pick") && oneShot(ctx) && !s.turns.turning) {
        return { refused: "refused", error: "this one-shot run takes nothing before its own turn" };
      }
      switch (op) {
        case "say": {
          const { words, mode } = request;
          if (typeof words !== "string" || !words.trim()) return { refused: "refused", error: "no words" };
          if (mode !== "steer" && mode !== "queue") return { refused: "refused", error: "mode must be steer or queue" };
          if (typeof request.idle !== "boolean")
            return { refused: "refused", error: "a say must give idle as true or false" };
          // The throw whose words they are, where an aim's: one throw's go in once ([`deliver`]).
          const thrown =
            request.throw === undefined ? undefined : typeof request.throw === "string" ? request.throw : "";
          if (thrown === "") return { refused: "refused", error: "a say's throw must be the throw's id" };
          // Words said `idle` — Steery's own nobody asked for now, another member's, a
          // reviewed answer — go in only while nothing else would: no turn, nothing queued,
          // nobody typing at the input line, read as they arrive and again as they are
          // handed over ([`deliver`]).
          if (request.idle && !s.feed.quiet(ctx)) {
            return { refused: "harness-busy", error: "a turn runs, words wait, or somebody types in the conversation" };
          }
          return s.saying.deliver(ctx, String(request.id), words, mode, thrown, request.idle);
        }
        case "pick":
          return ops.pick(ctx, request.model, request.thinking);
        case "stop":
          return ops.stop(ctx, request.say);
        case "force":
          return ops.force(ctx, request.say);
        case "compact":
          return s.compaction.compact(ctx, String(request.id), request.before, request.summary, request.least);
        default:
          return { refused: "refused", error: `no op ${String(op)}` };
      }
    },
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
    addressed: (id: string, request: Frame): Promise<Said> => {
      const ctx = s.live;
      const session = s.sessionId;
      if (!ctx || session === undefined || !s.inSession(session)) return Promise.resolve({ refused: "ending" });
      const answered = answeredIn(session);
      const ask = (): Promise<Said> => {
        const asked = Promise.resolve()
          .then((): Promise<Said> | Said => (s.inSession(session) ? ops.answer(request) : { refused: "ending" }))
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
        const held = s.saying.says.find(
          (say) => idsOf(say).includes(id) && say.queued_at !== undefined && say.taken_at === undefined,
        );
        if (held && ("ok" in one || one.refused === "no-answer")) {
          const { promise, resolve } = Promise.withResolvers<Said>();
          s.saying.takes.set(id, [...(s.saying.takes.get(id) ?? []), resolve]);
          return promise;
        }
        if ("ok" in one || one.refused !== "no-answer" || now === undefined) return one;
        const unwritten = s.saying.says.filter((one) => idsOf(one).includes(id));
        let idleNow: boolean | undefined;
        try {
          idleNow = s.live ? s.feed.idle(s.live) : undefined;
        } catch {
          return one;
        }
        if (unwritten.length === 0 || !s.live || !s.inSession(session) || idleNow !== true || s.compaction.compacting)
          return one;
        for (const gone of unwritten) s.saying.says.splice(s.saying.says.indexOf(gone), 1);
        return ask();
      });
    },
    /**
     * Answer the words handed over and not yet seen taken, and the asks waiting on their
     * take. They may still be in — the harness's queue is its own — so they are never said to
     * be refused: said `no-answer`, they are neither put in again nor counted lost. At the end
     * of a one-shot run (`ran`) they cannot be: its process ends with its queue, so they are
     * `ending`, nothing went in, and the runtime puts them in afresh ([`deliver`]).
     */
    refuseWaiting: (ran = false) => {
      for (const one of [...s.saying.pending]) one.answer({ refused: one.handed && !ran ? "no-answer" : "ending" });
      for (const waiters of s.saying.takes.values())
        for (const waiter of waiters) waiter({ refused: ran ? "ending" : "no-answer" });
      s.saying.takes.clear();
    },
  };
  return ops;
}

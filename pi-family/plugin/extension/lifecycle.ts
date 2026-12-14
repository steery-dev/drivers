// How a copy begins with a conversation, moves with it, and lets go of it.

import { basename } from "node:path";
import { HARNESS, SKILL } from "./config.ts";
import { INHERITED, lead, leadOf, leads, ledByOther, marker, speaker, unlead } from "./lead.ts";
import { signals } from "./moments.ts";
import { skillBlock } from "./skill.ts";
import type { Context, Event } from "./api.ts";
import type { Running } from "./kept.ts";
import type { Session } from "./session.ts";

export type Lifecycle = {
  readonly clearBackground: () => void;
  readonly release: () => Promise<void>;
  readonly shut: () => void;
  readonly led: (ctx: Context) => boolean;
  readonly begin: (ctx: Context) => void;
  readonly unpicked: (ctx: Context) => string | undefined;
  readonly moved: (event: Event, ctx: Context) => void;
  readonly letGo: () => Promise<void>;
  readonly running: Running;
};

export function lifecycle(s: Session): Lifecycle {
  const lifecycle: Lifecycle = {
    /** Cancel all background polling timers and immediates so no stale ctx callback can fire. */
    clearBackground: () => {
      for (const timer of s.bgTimers) clearTimeout(timer);
      s.bgTimers.clear();
      for (const immediate of s.bgImmediates) clearImmediate(immediate);
      s.bgImmediates.clear();
      s.compaction.compactTimer = undefined;
      clearInterval(s.feed.looking);
      s.feed.looking = undefined;
      clearTimeout(s.feed.stateTimer);
      s.feed.stateTimer = undefined;
    },
    /** Stop taking words, answer the ones waiting, and let those answers go out on the door. */
    release: async () => {
      s.ending = true;
      lifecycle.clearBackground();
      s.turns.begun();
      s.compaction.compacted();
      s.ops.refuseWaiting();
      const { promise, resolve } = Promise.withResolvers<void>();
      setTimeout(resolve, 0);
      await promise;
    },
    /** Close the door for good. */
    shut: () => {
      s.door.wanted = false;
      lifecycle.clearBackground();
      clearTimeout(s.door.redial);
      s.door.redial = undefined;
      s.door.cut();
    },
    /**
     * Whether the conversation open here is another's sub-agent: omp says it runs one, its
     * process inherited a lead naming another conversation, another session in this process
     * leads it, or omp filed it inside another's transcript. A sub-agent's door takes no
     * words — its lead's does — and it is never told to ask its person: its lead does both.
     */
    led: (ctx: Context): boolean =>
      ctx.agent?.kind === "sub" ||
      (INHERITED !== undefined && INHERITED !== marker(ctx)) ||
      ledByOther(s.self) ||
      speaker(ctx).agent_id !== undefined,
    /**
     * The session is here: it leads this process where nothing else does, carries Steery's
     * MCP entry in pi, and opens its door. A sub-agent's door is filed under its lead; one
     * whose lead nothing names opens none.
     */
    begin: (ctx: Context) => {
      s.feed.unheld = false;
      s.live = ctx;
      s.sessionId = ctx.sessionManager.getSessionId();
      s.turns.skill = skillBlock(SKILL);
      s.feed.hold(ctx);
      // The first session here that no other leads is the lead of every process it starts,
      // said before any of them is started.
      if (!lifecycle.led(ctx)) lead(s.self, ctx);
      if (HARNESS === "pi") {
        signals();
        s.dialogs.attach(ctx);
      }
      s.mcp.register(ctx);
      if (s.door.wanted || (lifecycle.led(ctx) && !leadOf(ctx))) return;
      s.door.wanted = true;
      s.door.dial();
    },
    /**
     * pi: what a kept process the runtime started on a pick of its own refuses, where pi does
     * not run exactly that pick (`<word>: why`): pi takes a model it can only partly match
     * with a warning, and clamps a thinking level it cannot use, where Steery promised its
     * person the one they chose. Read at the process's first start, before its door opens
     * and any words go in; a `pick` through the door later moves it on its own terms.
     */
    unpicked: (ctx: Context): string | undefined => {
      const model = s.pi.getFlag?.("steery-model");
      const thinking = s.pi.getFlag?.("steery-thinking");
      const resolved = ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : "no model";
      if (typeof model === "string" && resolved !== model && !(!model.includes("/") && ctx.model?.id === model)) {
        return `model-missing: ${model} resolved as ${resolved}`;
      }
      const level = s.pi.getThinkingLevel?.();
      if (typeof thinking === "string" && level !== thinking) {
        return `selection-unsupported: thinking ${thinking} resolved as ${level ?? "none"}`;
      }
      return undefined;
    },
    // omp moves one session to another in place, without a new start: the door closes and
    // opens again, now for the conversation the session is. Its person's `/new` leaves the
    // conversation it was in for good, as pi's does with a `session_shutdown` of its own; a
    // resume or a fork leaves it to be come back to. pi replaces the whole extension
    // runtime instead — `session_shutdown` here, then `session_start` in a copy built anew —
    // and has neither event.
    moved: (event: Event, ctx: Context) => {
      s.live = ctx;
      s.sessionId = ctx.sessionManager.getSessionId();
      s.feed.hold(ctx);
      if (HARNESS === "pi") s.dialogs.attach(ctx);
      if (leads(s.self)) lead(s.self, ctx);
      const gone = typeof event.previousSessionFile === "string" ? basename(event.previousSessionFile, ".jsonl") : "";
      const at = gone.lastIndexOf("_");
      if (HARNESS === "omp" && event.reason === "new" && at >= 0) {
        s.door.moment("SessionEnd", {
          session_id: gone.slice(at + 1),
          cwd: ctx.cwd,
          mode: ctx.mode,
          reason: "new",
          at: Date.now(),
        });
      }
    },
    /** Let go of all this session holds here: its door and the lead. */
    letGo: async () => {
      await lifecycle.release();
      lifecycle.shut();
      unlead(s.self);
    },
    running: {
      /**
       * The loader moves this session onto a newer copy, or pi reloads: this one lets go of
       * the door and the lead, and says where the session stands. Words handed over and not
       * yet seen taken are said `no-answer`; moments the door did not carry wait for the
       * next copy's.
       */
      async stop() {
        s.ending = true;
        lifecycle.clearBackground();
        s.feed.unheld = true;
        s.feed.unhold();
        s.dialogs.restore();
        s.door.stopOsc?.();
        s.door.stopOsc = undefined;
        s.turns.pendingPreCues.clear();
        await s.observer.stop();
        await lifecycle.letGo();
        s.live = undefined;
        return {
          reminded: s.turns.reminded,
          turning: s.turns.turning,
          preparation: s.turns.preparation,
          began: s.turns.began,
          retrying: s.turns.retrying,
          retry: s.turns.retry,
          continued: s.turns.continued,
          says: [...s.saying.says],
          ours: [...s.saying.ours],
          turnSays: [...s.turns.turnSays],
          failure: s.turns.failure,
          settled: [...s.turns.settled],
          calls: [...s.turns.calls.values()],
          ended: [...s.turns.ended],
          dialog: s.turns.dialog,
          untold: s.turns.untold,
        };
      },
    },
  };
  return lifecycle;
}

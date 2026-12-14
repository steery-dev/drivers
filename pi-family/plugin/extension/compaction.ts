// Compactions: Steery's own (`compact`), and who made every other one.

import { readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { HARNESS } from "./config.ts";
import { cutOf, entriesOf, tokenRate, worth, writtenAt } from "./context.ts";
import type { Context, Said } from "./api.ts";
import type { Session } from "./session.ts";

/**
 * How long a `compact` ask may take the harness ([`compact`]): under the thirty seconds the
 * runtime waits for its answer.
 */
const COMPACTED_WITHIN_MS = 25_000;

/** What Steery's own compaction carries as the harness's `customInstructions`, before the ask's id. */
export const COMPACT_MARK = "steery-compact:";

export type Compaction = {
  compacting: PromiseWithResolvers<void> | undefined;
  compactTimer: ReturnType<typeof setTimeout> | undefined;
  readonly compacted: () => void;
  readonly piCompacted: (ctx: Context, reason: unknown) => void;
  ownCompaction: { id: string; marker: string; summary: string; cut: string; seen: boolean } | undefined;
  autoCompaction: { reason?: string } | undefined;
  askedCompaction: boolean;
  causeWritten: string | undefined;
  readonly compact: (ctx: Context, id: string, before: unknown, summary: unknown, least: unknown) => Promise<Said>;
  readonly compactAsked: (ctx: Context, file: string) => Promise<void>;
  readonly compactor: (reason: unknown) => { by: "harness"; reason?: string } | { by: "person" } | undefined;
};

export function compaction(s: Session): Compaction {
  const compaction: Compaction = {
    // pi refuses any words while it compacts — before its `input` event, and through this
    // API silently — so words handed over then would be lost: they wait until it is done,
    // and are refused `harness-busy` if it is not done in time ([`HELD_WITHIN_MS`]). Words
    // wait the same while Steery's own compaction runs in either harness ([`compact`]).
    compacting: undefined,
    compactTimer: undefined,
    compacted: () => {
      s.bgClearTimeout(compaction.compactTimer);
      compaction.compactTimer = undefined;
      compaction.compacting?.resolve();
      compaction.compacting = undefined;
    },
    /**
     * pi's compaction is over for words once pi takes them again. A compaction its person
     * asked for (`manual`) refuses words until its `session_compact` handlers have returned
     * (pi 1.0.0 `AgentSession.compact` clears its state after them), so that one is over once
     * pi reads idle; one pi started inside a run (`threshold`, `overflow`) queues words into
     * that run, and is over at once.
     */
    piCompacted: (ctx: Context, reason: unknown) => {
      if (reason === "threshold" || reason === "overflow") {
        compaction.compacted();
        return;
      }
      const gate = compaction.compacting;
      if (!gate) return;
      s.bgClearTimeout(compaction.compactTimer);
      compaction.compactTimer = undefined;
      const over = (late: boolean) => {
        compaction.compactTimer = undefined;
        if (s.ending || compaction.compacting !== gate || s.live !== ctx) return;
        let idleNow: boolean | undefined;
        try {
          idleNow = ctx.isIdle?.();
        } catch {
          // The harness retired this context on session replacement or reload.
          compaction.compacted();
          return;
        }
        if (idleNow !== false) {
          compaction.compacted();
          if (late) s.feed.noteState();
        } else {
          compaction.compactTimer = s.bgTimeout(() => over(true), 10);
        }
      };
      over(false);
    },
    /**
     * Steery's own compaction while its ask waits on the harness ([`compact`]): the ask, the
     * marker its `customInstructions` carry, the summary and cut the hook hands the harness,
     * and whether the harness wrote it.
     */
    ownCompaction: undefined,
    /**
     * omp: why it compacts on its own (`threshold`, `overflow`, `idle`, `incomplete`), from
     * its `auto_compaction_start` to its `auto_compaction_end`. omp says no reason at its
     * `session_before_compact`; every compaction it starts on its own and offers that hook
     * is announced first (v18.10.4 `session-maintenance.ts`), so one not announced was asked
     * for: `/compact`, rpc `compact`, or an extension's `compact`, as pi says `manual` too.
     */
    autoCompaction: undefined,
    /**
     * omp: a compaction it was asked for — `/compact`, rpc `compact` or another extension's,
     * Steery's own aside ([`compacting`]) — from its `session_before_compact` to its
     * `session_compact`. omp tells an extension nothing of one that fails (its
     * `manual_compaction_end` goes to its own listeners only, v18.16.0), so one is over too
     * once omp takes words or starts a run again.
     */
    askedCompaction: false,
    /**
     * The cause last written ([`COMPACTION`]), until a compaction or a message is written
     * after it: omp offers `session_before_compact` again for each method it tries
     * (v18.10.4), and the entry already stands before the compaction to come.
     */
    causeWritten: undefined,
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
    compact: async (ctx: Context, id: string, before: unknown, summary: unknown, least: unknown): Promise<Said> => {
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
      if (s.turns.turning || !s.feed.quiet(ctx)) {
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
      compaction.ownCompaction = own;
      compaction.compacting ??= Promise.withResolvers<void>();
      s.feed.noteState();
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
      if (compaction.ownCompaction === own) compaction.ownCompaction = undefined;
      // pi's own `session_compact` and `session_compact_failed` end what it compacts.
      if (HARNESS === "omp") compaction.compacted();
      s.feed.noteState();
      if (own.seen) return { ok: { from: at, forgot } };
      if (failed === undefined) return { refused: "refused", error: `${HARNESS} compacted without Steery's summary` };
      if (failed.startsWith("Nothing to compact") || failed === "Already compacted") return { ok: { from, forgot: 0 } };
      return { refused: "refused", error: failed };
    },
    /**
     * Answer a `compact` ask a turn the runtime started carries in a file ([`COMPACT_ASK`]),
     * as the door answers one ([`compact`]), before the turn's prompt runs: both harnesses
     * await `session_start` before it, and their prompt waits for the compaction to be over.
     * The answer frame goes to `compacted.json` beside the ask, readable by its owner only;
     * an ask that cannot be read is answered nothing. The ask is taken from its file before it
     * is read: omp's shells copy the process's own environment, which deleting the variable
     * from `process.env` leaves as it was, so a harness a tool starts finds it too.
     */
    compactAsked: async (ctx: Context, file: string) => {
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
      if (
        !ask ||
        typeof ask !== "object" ||
        !("t" in ask) ||
        ask.t !== "ask" ||
        !("op" in ask) ||
        ask.op !== "compact"
      ) {
        return;
      }
      const id = "id" in ask ? ask.id : undefined;
      if (typeof id !== "string" || !id) return;
      const before = "before" in ask ? ask.before : undefined;
      const summary = "summary" in ask ? ask.summary : undefined;
      const least = "least" in ask ? ask.least : undefined;
      const said: Said = s.lifecycle.led(ctx)
        ? { refused: "refused", error: "a sub-agent's conversation takes this only at its lead" }
        : await compaction
            .compact(ctx, id, before, summary, least)
            .catch((error: unknown): Said => ({ refused: "refused", error: String(error) }));
      try {
        writeFileSync(join(dirname(file), "compacted.json"), JSON.stringify({ t: "answer", id, ...said }), {
          mode: 0o600,
        });
      } catch {
        // The runtime reads no answer, and says the words as it would without one.
      }
    },
    /**
     * Who made the compaction `session_before_compact` announces: pi says why itself
     * (`manual`, `threshold`, `overflow`; pi 1.1.0), omp only through its
     * `auto_compaction_start` ([`autoCompaction`]). pi before 1.1.0 says nothing: nothing is
     * written, and the reader says the harness made it, why unrecorded.
     */
    compactor: (reason: unknown): { by: "harness"; reason?: string } | { by: "person" } | undefined => {
      if (HARNESS === "omp")
        return compaction.autoCompaction ? { by: "harness", ...compaction.autoCompaction } : { by: "person" };
      if (reason === "manual") return { by: "person" };
      return typeof reason === "string" ? { by: "harness", reason } : undefined;
    },
  };
  return compaction;
}

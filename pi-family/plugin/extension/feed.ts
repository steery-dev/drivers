// What the door says the conversation is doing (`state`), and its entries (`entries`).

import { closeSync, constants, openSync } from "node:fs";
import { left } from "./context.ts";
import { osc7501 } from "./osc7501.ts";
import { entryId } from "./text.ts";
import type { Context, Model } from "./api.ts";
import type { Session } from "./session.ts";

/** `O_CLOEXEC` from `<fcntl.h>`, which `node:fs` does not export. */
const O_CLOEXEC = process.platform === "darwin" ? 0x1000000 : 0o2000000;

/** The most bytes of records one `entries` frame carries, and the largest entry sent whole (PROTOCOL.md §9). */
const RECORDS_MAX = 8 << 20;

/**
 * How long words handed to start a turn are held as the harness's before it takes them: a
 * first turn waits for its MCP servers to connect.
 */
const STARTING_WITHIN_MS = 60_000;

/** At most one `state` per this many milliseconds; changes in between go in the next. */
const STATE_EVERY_MS = 25;

/** Where the conversation's entries stand on the door. */
type Stream = {
  session: string;
  after: string | undefined;
  sent: number;
  sending: boolean;
  again: boolean;
  opened: boolean;
};

export type Feed = {
  readonly idle: (ctx: Context) => boolean | undefined;
  readonly typing: (ctx: Context) => boolean | undefined;
  readonly quiet: (ctx: Context) => boolean;
  readonly current: (ctx: Context) => { model?: string; thinking?: string };
  readonly snapshot: (
    ctx: Context,
  ) =>
    | {
        running?: { id?: string; type?: string; label?: string }[];
        delivery?: { queued?: number; delivering?: boolean };
      }
    | undefined;
  readonly jobs: (ctx: Context) => number;
  readonly stateNow: (ctx: Context, forHello?: boolean) => Record<string, unknown>;
  stateSent: string;
  stateAt: number;
  stateTimer: NodeJS.Timeout | undefined;
  looking: NodeJS.Timeout | undefined;
  stream: Stream | undefined;
  entriesTimer: NodeJS.Timeout | undefined;
  readonly sendState: () => void;
  held: { file: string; fd: number } | undefined;
  unheld: boolean;
  readonly unhold: () => void;
  readonly hold: (ctx: Context | undefined) => void;
  readonly noteState: () => void;
  readonly sendStateNow: () => void;
  readonly noteEntries: () => void;
  readonly lose: (why: string) => void;
  readonly sendEntries: () => Promise<void>;
  readonly sendOnce: (one: Stream) => Promise<void>;
};

export function feed(s: Session): Feed {
  const feed: Feed = {
    /**
     * Whether the conversation can take words with no turn running and none waiting to go
     * in; unknown from a harness without the two questions. Words handed to start a turn wait
     * in the harness until it takes them — omp's first turn in a process waits for its MCP
     * servers — and it reads idle meanwhile: not idle while it holds them, for at most
     * [`STARTING_WITHIN_MS`].
     */
    idle: (ctx: Context): boolean | undefined => {
      if (s.turns.turning || s.turns.retrying) return false;
      const now = Date.now();
      if (
        s.saying.says.some(
          (say) => say.starting !== undefined && say.taken_at === undefined && now - say.starting < STARTING_WITHIN_MS,
        )
      ) {
        return false;
      }
      const running = ctx.isIdle?.();
      const queued = ctx.hasPendingMessages?.();
      if (running === undefined || queued === undefined) return undefined;
      return running && !queued;
    },
    /**
     * Whether somebody is typing at the conversation's input line: it holds words. A
     * session nobody can type into has nobody typing; one that cannot say is unknown.
     */
    typing: (ctx: Context): boolean | undefined => {
      if (ctx.hasUI === false) return false;
      try {
        const text = ctx.ui?.getEditorText?.();
        return typeof text === "string" ? text.trim() !== "" : undefined;
      } catch {
        return undefined;
      }
    },
    /**
     * Whether words that may go in only while nothing else would — Steery's own nobody
     * asked for now, another member's, a reviewed answer — may go in now: no turn, nothing
     * queued, nobody typing at the input line, no turn being prepared and no compaction,
     * read as they are handed over.
     */
    quiet: (ctx: Context): boolean =>
      feed.idle(ctx) === true && feed.typing(ctx) === false && !s.turns.starting && !s.compaction.compacting,
    /**
     * The session's model as Steery names it, `<provider>/<id>`, and how hard it thinks: a
     * pick's answer as read back. A field the harness does not say is absent.
     */
    current: (ctx: Context): { model?: string; thinking?: string } => {
      let model: Model | undefined;
      try {
        model = ctx.models?.current?.() ?? ctx.model;
      } catch {
        // A retired context says nothing of its model.
      }
      let thinking: string | undefined;
      try {
        thinking = s.pi.getThinkingLevel?.() ?? undefined;
      } catch {
        // A harness not yet running its actions says nothing of it.
      }
      return {
        ...(model ? { model: `${model.provider}/${model.id}` } : {}),
        ...(thinking === undefined ? {} : { thinking }),
      };
    },
    /** What the harness runs past a turn now; nothing from one that cannot say. */
    snapshot: (ctx: Context) => {
      try {
        return ctx.getAsyncJobSnapshot?.();
      } catch {
        return undefined;
      }
    },
    /**
     * How much background work runs in this process past its turns: the jobs running, and
     * their results waiting to be told or being told. Ended with the process, so a process
     * with any is never ended for being idle (LiveState `jobs`).
     */
    jobs: (ctx: Context): number => {
      const now = feed.snapshot(ctx);
      return (
        (Array.isArray(now?.running) ? now.running.length : 0) +
        (now?.delivery?.queued ?? 0) +
        (now?.delivery?.delivering ? 1 : 0)
      );
    },
    /** What the conversation is doing now: a LiveState (§4.3), its unknowns absent. */
    stateNow: (ctx: Context, forHello = false): Record<string, unknown> => {
      const known = (field: string, value: boolean | number | undefined) =>
        value === undefined ? {} : { [field]: value };
      const osc = s.lifecycle.led(ctx) ? undefined : osc7501();
      const statuses = !forHello && s.door.takesProgramStatus && osc ? osc.snapshot() : [];
      const running = Math.max(feed.jobs(ctx), osc ? osc.activeChildCount() : 0);
      return {
        ...(s.turns.turning && s.turns.began !== undefined
          ? { turn: { began_at: s.turns.began, says: [...s.turns.turnSays] } }
          : {}),
        ...known("idle", feed.idle(ctx)),
        ...known("pending", ctx.hasPendingMessages?.()),
        ...known("typing", feed.typing(ctx)),
        // Every compaction the harness runs: pi's from `session_before_compact` on
        // ([`compacting`]), omp's on its own and asked for, and Steery's own in either.
        compacting:
          s.compaction.compacting !== undefined ||
          s.compaction.autoCompaction !== undefined ||
          s.compaction.askedCompaction,
        retrying: s.turns.retrying,
        ...(s.turns.retry ? { retry: s.turns.retry } : {}),
        ...(running > 0 ? { jobs: running } : {}),
        ...feed.current(ctx),
        ...known("context_left", left(ctx)),
        calls: [...s.turns.calls.values()].map(({ id, tool, since, children, jobs }) => ({
          id,
          tool,
          since,
          children,
          ...(jobs
            ? { jobs: jobs.map(({ label, since, output, output_at }) => ({ label, since, output, output_at })) }
            : {}),
        })),
        ended: s.turns.ended,
        ...(s.turns.dialog ? { dialog: s.turns.dialog } : {}),
        settled: s.turns.settled,
        ...(statuses.length > 0 ? { statuses } : {}),
      };
    },
    /** The `state` last sent, when, and the one going out next. */
    stateSent: "",
    stateAt: 0,
    stateTimer: undefined,
    looking: undefined,
    /**
     * The entries this door sends, where the runtime's welcome asked for them: the session
     * they are of, the id of the last one sent (the runtime's `after` at first), how many of
     * the harness's entries that was, and whether a send runs or should run again.
     */
    stream: undefined,
    entriesTimer: undefined,
    /** Send what the conversation is doing, where it changed since it was last sent. */
    sendState: () => {
      feed.stateTimer = undefined;
      const ctx = s.live;
      if (s.ending || !s.door.welcomed || !ctx) return;
      let state: string;
      try {
        s.saying.dropping(ctx);
        s.saying.strand(ctx);
        state = JSON.stringify(feed.stateNow(ctx));
      } catch {
        // A context the harness already retired says nothing more.
        return;
      }
      if (state === feed.stateSent) return;
      if (s.door.socket?.readyState !== 1) return;
      try {
        s.door.socket.send(`{"t":"state","state":${state}}`);
      } catch {
        return;
      }
      feed.stateSent = state;
      feed.stateAt = Date.now();
    },
    /**
     * The conversation's transcript, held open for writing while this process is in it: the
     * kernel then names the process in its conversation even while its door is down. It
     * writes nothing; `O_RDWR` neither creates nor truncates. Close-on-exec: without it every
     * command the harness runs inherits the descriptor, and a background job that outlives
     * the turn goes on holding a transcript it is in no conversation of. pi writes a new
     * session's file only at its first message, so each look tries again until it is open; a
     * session that moves lets go of the old one first.
     */
    held: undefined,
    /** The session ended here or moved onto a newer copy: nothing is held again. */
    unheld: false,
    unhold: () => {
      if (!feed.held) return;
      try {
        closeSync(feed.held.fd);
      } catch {
        // Already closed: nothing is held.
      }
      feed.held = undefined;
    },
    hold: (ctx: Context | undefined) => {
      if (feed.unheld || !ctx) return;
      let file: string | undefined;
      try {
        file = ctx.sessionManager.getSessionFile?.();
      } catch {
        return;
      }
      if (feed.held?.file === file) return;
      feed.unhold();
      if (!file) return;
      try {
        feed.held = { file, fd: openSync(file, constants.O_RDWR | O_CLOEXEC) };
      } catch {
        // Not written yet, or unreadable: the next look tries again.
      }
    },
    /** Something the state says may have changed: sent within [`STATE_EVERY_MS`]. */
    noteState: () => {
      if (s.ending) return;
      feed.hold(s.live);
      feed.noteEntries();
      if (feed.stateTimer || !s.door.welcomed) return;
      feed.stateTimer = setTimeout(feed.sendState, Math.max(0, feed.stateAt + STATE_EVERY_MS - Date.now()));
      feed.stateTimer.unref?.();
    },
    /**
     * A call began or ended: the state goes now, unthrottled. The runtime forces a held steer
     * in once `calls` reads empty, so a call's end is read as it happens.
     */
    sendStateNow: () => {
      if (s.ending) return;
      feed.hold(s.live);
      feed.noteEntries();
      clearTimeout(feed.stateTimer);
      feed.sendState();
    },
    /** The harness may have appended entries: those not yet sent go on the next turn of the loop. */
    noteEntries: () => {
      if (!feed.stream || feed.entriesTimer) return;
      feed.entriesTimer = setTimeout(() => {
        feed.entriesTimer = undefined;
        void feed.sendEntries().catch(() => {});
      }, 0);
      feed.entriesTimer.unref?.();
    },
    /** This door carries no entries: the copy cannot go on from where the runtime stands. */
    lose: (why: string) => {
      feed.stream = undefined;
      s.door.send({ t: "lost", why });
    },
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
    sendEntries: async (): Promise<void> => {
      const one = feed.stream;
      if (!one) return;
      if (one.sending) {
        one.again = true;
        return;
      }
      one.sending = true;
      try {
        do {
          one.again = false;
          await feed.sendOnce(one);
        } while (one.again && feed.stream === one);
      } finally {
        one.sending = false;
      }
    },
    sendOnce: async (one: Stream): Promise<void> => {
      const ctx = s.live;
      // A session that moved to another conversation sends nothing more on this door.
      if (!ctx || s.sessionIdOf(ctx) !== one.session) return;
      let entries: unknown[] | undefined;
      try {
        entries = ctx.sessionManager.getEntries?.();
      } catch {
        return;
      }
      if (!entries) return feed.lose("this harness lists no entries");
      let from = one.sent;
      const known = one.after === undefined ? from === 0 : from > 0 && entryId(entries[from - 1]) === one.after;
      if (!known) {
        const at = entries.findIndex((entry) => entryId(entry) === one.after);
        if (at < 0) return feed.lose(`the session holds no entry ${one.after}`);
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
        if (feed.stream !== one || s.door.socket?.readyState !== 1) return;
        try {
          s.door.socket.send(`{"t":"entries",${after}"records":[${records.join(",")}]}`);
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
        if (feed.stream !== one) return;
      }
      // A connection's first frame says the feed is open even where nothing is new since
      // `welcome.entries.after`: the runtime reads silence as a copy that sends no entries.
      if (!one.opened && feed.stream === one && s.door.socket?.readyState === 1) {
        const after = one.after === undefined ? "" : `"after":${JSON.stringify(one.after)},`;
        try {
          s.door.socket.send(`{"t":"entries",${after}"records":[]}`);
          one.opened = true;
        } catch {
          // The drop that follows ends this connection's feed.
        }
      }
    },
  };
  return feed;
}

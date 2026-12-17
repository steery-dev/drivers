// The door: the WebSocket to this machine's runtime, the moments it carries and their answers.

import { reached } from "./api.ts";
import { DOOR, HARNESS } from "./config.ts";
import { leadOf } from "./lead.ts";
import { keep, moments, nextId, parsed } from "./moments.ts";
import { osc7501 } from "./osc7501.ts";
import type { Context, Frame, Said } from "./api.ts";
import type { Moment } from "./moments.ts";
import type { Session } from "./session.ts";

/** The plugin door version this copy speaks (PROTOCOL.md §4.4). */
const DOOR_VERSION = 1;

/** The first wait before dialing the door again, doubled at each failure up to the next. */
export const REDIAL_MIN_MS = 250;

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

/**
 * How often what nothing announces — somebody typing, words queued, omp's model and
 * thinking switched — is looked at again while the door is open. Sent only when it changed.
 */
const LOOK_EVERY_MS = 1000;

export type Door = {
  socket: WebSocket | undefined;
  welcomed: boolean;
  takesProgramStatus: boolean;
  stopOsc: (() => void) | undefined;
  wanted: boolean;
  unheard: boolean;
  redial: NodeJS.Timeout | undefined;
  backoff: number;
  missed: boolean;
  readonly inflight: Map<string, Moment>;
  readonly settling: Set<string>;
  readonly send: (frame: Frame) => boolean;
  readonly awaited: (id: string, ms: number) => Promise<Frame | undefined>;
  readonly post: (one: Moment) => void;
  readonly moment: (event: string, doc: Record<string, unknown>) => string;
  readonly welcome: (entries: unknown, relays: unknown, programStatus: unknown, acceptsDialog: unknown) => void;
  readonly detached: () => void;
  readonly arrived: (data: unknown) => void;
  readonly dial: () => void;
  readonly dropped: (code: number | undefined) => void;
  readonly cut: () => void;
  readonly modeOf: (ctx: Context) => string;
  readonly hello: (ctx: Context) => Frame;
};

export function door(s: Session): Door {
  const door: Door = {
    // The door: one WebSocket to the runtime, dialed again whenever it drops, for as long as
    // this copy holds the conversation here (`wanted`).
    socket: undefined,
    /** The runtime accepted this copy's `hello` on the door open now. */
    welcomed: false,
    /** The runtime welcomed this door with `program_status: true`: it reads `LiveState.statuses`. */
    takesProgramStatus: false,
    /** Unsubscribe handle for the process-global OSC 7501 stdout tap. */
    stopOsc: undefined,
    wanted: false,
    /** The runtime could not read this copy's hello (4400): it dials no more until the harness starts it again. */
    unheard: false,
    redial: undefined,
    backoff: REDIAL_MIN_MS,
    /** A dial failed before the runtime welcomed one: pi's own connection to Steery's tools may have failed too. */
    missed: false,
    /** Moments sent on the door open now that the runtime has not answered. */
    inflight: new Map<string, Moment>(),
    /**
     * This copy's settles still waiting for the runtime: answered nothing when the door
     * drops. A moment's waiter is the process's ([`moments`]): the moment goes again on the
     * next door, and its answer may yet arrive within its bound.
     */
    settling: new Set<string>(),
    send: (frame: Frame): boolean => {
      if (!door.socket || door.socket.readyState !== 1) return false;
      try {
        door.socket.send(JSON.stringify(frame));
        return true;
      } catch {
        return false;
      }
    },
    /**
     * The runtime's answer to the frame sent under `id`, or nothing once `ms` passed. Nothing
     * at once where no door is open or opening.
     */
    awaited: (id: string, ms: number): Promise<Frame | undefined> => {
      if (!door.socket) return Promise.resolve(undefined);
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
    },
    /** Send a moment on the door, or keep it for the next one. */
    post: (one: Moment) => {
      if (door.welcomed && door.send({ t: "moment", id: one.id, event: one.event, document: one.document })) {
        door.inflight.set(one.id, one);
      } else {
        keep(one);
      }
    },
    /** Say one moment happened, its hook document as the harness gave it: its id is what its answer comes back under. */
    moment: (event: string, doc: Record<string, unknown>): string => {
      const id = nextId();
      door.post({ id, event, document: doc });
      return id;
    },
    /**
     * The runtime accepted this copy: what was kept goes, then what the conversation is
     * doing, again, then, where the runtime takes them (`entries`), the entries after the
     * last one it holds; and, where it takes them (`live`), the agent's messages as they are
     * written from now on.
     */
    welcome: (entries: unknown, relays: unknown, programStatus: unknown, acceptsDialog: unknown) => {
      door.welcomed = true;
      s.relay.takesLive = relays === true;
      door.takesProgramStatus = programStatus === true;
      door.backoff = REDIAL_MIN_MS;
      for (const one of moments().queue.splice(0)) door.post(one);
      s.dialogs.welcomed(acceptsDialog);
      if (s.ending) return;
      if (!door.stopOsc) door.stopOsc = osc7501().subscribe(() => s.feed.noteState());
      s.feed.stateSent = "";
      s.feed.sendState();
      clearInterval(s.feed.looking);
      s.feed.looking = setInterval(s.feed.noteState, LOOK_EVERY_MS);
      s.feed.looking.unref?.();
      if (s.mcp.registers() && door.missed && !reached(s.pi)) s.mcp.reconnect();
      door.missed = false;
      const ctx = s.live;
      const sid = s.sessionIdOf(ctx);
      if (ctx && sid !== undefined && entries && typeof entries === "object") {
        const after = "after" in entries && typeof entries.after === "string" ? entries.after : undefined;
        s.feed.stream = { session: sid, after, sent: 0, sending: false, again: false, opened: false };
        void s.feed.sendEntries().catch(() => {});
      }
    },
    /** The door open now is gone: what it had not answered goes with the next. */
    detached: () => {
      door.socket = undefined;
      door.welcomed = false;
      clearInterval(s.feed.looking);
      s.feed.looking = undefined;
      clearTimeout(s.feed.stateTimer);
      s.feed.stateTimer = undefined;
      s.feed.stateSent = "";
      s.feed.stream = undefined;
      clearTimeout(s.feed.entriesTimer);
      s.feed.entriesTimer = undefined;
      s.relay.takesLive = false;
      door.takesProgramStatus = false;
      s.dialogs.takes = false;
      s.relay.speaking = undefined;
      clearTimeout(s.relay.liveTimer);
      s.relay.liveTimer = undefined;
      const unanswered = [...door.inflight.values()];
      door.inflight.clear();
      moments().queue.unshift(...unanswered);
      keep();
      const waiting = moments().waiting;
      for (const id of [...door.settling]) waiting.get(id)?.(undefined);
      door.settling.clear();
    },
    /** One frame from the runtime; one unreadable, or of a kind or a door this copy does not know, is dropped. */
    arrived: (data: unknown) => {
      const frame = parsed(typeof data === "string" ? data : String(data));
      if (!frame || typeof frame !== "object" || !("t" in frame)) return;
      const said = frame as Frame;
      switch (said.t) {
        case "welcome":
          if (said.door === DOOR_VERSION && !door.welcomed) door.welcome(said.entries, said.live, said.program_status, said.dialog);
          return;
        case "dialog":
          s.dialogs.answered(said.id, said.reply);
          return;
        case "answer": {
          if (typeof said.id !== "string" || !said.ok || typeof said.ok !== "object") return;
          door.inflight.delete(said.id);
          moments().waiting.get(said.id)?.(said);
          return;
        }
        case "ask": {
          const id = said.id;
          if (typeof id !== "string" || !id || typeof said.op !== "string") return;
          void s.ops
            .addressed(id, said)
            .catch((error: unknown): Said => ({ refused: "refused", error: String(error) }))
            .then((reply) => door.send({ t: "answer", id, ...reply }));
          return;
        }
        default:
          return;
      }
    },
    /** Dial the door, where this copy holds the conversation and no door is open or opening. */
    dial: () => {
      clearTimeout(door.redial);
      door.redial = undefined;
      const ctx = s.live;
      if (!door.wanted || door.unheard || door.socket || !ctx || typeof WebSocket === "undefined") return;
      let socket: WebSocket;
      try {
        socket = new WebSocket(DOOR);
      } catch {
        door.dropped(undefined);
        return;
      }
      door.socket = socket;
      door.welcomed = false;
      socket.onopen = () => {
        if (door.socket !== socket) return;
        const now = s.live ?? ctx;
        try {
          socket.send(JSON.stringify(door.hello(now)));
        } catch {
          socket.close();
        }
      };
      socket.onmessage = (message: MessageEvent) => {
        if (door.socket === socket) door.arrived(message.data);
      };
      socket.onclose = (closed: CloseEvent) => {
        if (door.socket === socket) door.dropped(closed.code);
      };
      socket.onerror = () => {
        // The close that follows says what became of it.
      };
    },
    /**
     * The door dropped: dial again after [`REDIAL_MIN_MS`], doubling to [`REDIAL_MAX_MS`],
     * from the least again once a door was welcomed; after [`OTHER_DOOR_MS`] where the runtime
     * speaks another door version; never where a newer door replaced this one, or the
     * runtime could not read this copy's hello.
     */
    dropped: (code: number | undefined) => {
      const was = door.welcomed;
      door.detached();
      if (!was) door.missed = true;
      if (code === UNHEARD) door.unheard = true;
      if (!door.wanted || door.unheard || code === REPLACED) return;
      if (was) door.backoff = REDIAL_MIN_MS;
      const wait = code === OTHER_DOOR ? OTHER_DOOR_MS : door.backoff;
      door.backoff = Math.min(door.backoff * 2, REDIAL_MAX_MS);
      door.redial = setTimeout(door.dial, wait);
      door.redial.unref?.();
    },
    /** Close the door open now, its conversation ended here or moved, keeping what it had not answered for the next. */
    cut: () => {
      const was = door.socket;
      door.detached();
      try {
        was?.close(LET_GO);
      } catch {
        // Already closed.
      }
    },
    /** Who is at the harness, as the hello says it: `tui` or `rpc` where a person is, `json` or `print` for a one-shot run. */
    modeOf: (ctx: Context): string =>
      ctx.mode === "tui" || ctx.mode === "rpc" || ctx.mode === "json" || ctx.mode === "print"
        ? ctx.mode
        : ctx.hasUI === false
          ? "print"
          : "tui",
    /** The first frame on every door: who this copy is, where it runs and what its conversation is doing now. */
    hello: (ctx: Context): Frame => {
      const lead = s.lifecycle.led(ctx) ? leadOf(ctx) : undefined;
      // Omit `statuses` on `hello`: older runtimes reject unknown `LiveState` fields with 4400.
      const state = s.feed.stateNow(ctx, true);
      s.feed.stateSent = JSON.stringify(state);
      s.feed.stateAt = Date.now();
      return {
        t: "hello",
        door: DOOR_VERSION,
        harness: HARNESS,
        pid: process.pid,
        session_id: ctx.sessionManager.getSessionId(),
        mode: door.modeOf(ctx),
        ...(lead ? { lead } : {}),
        state,
        cwd: ctx.cwd,
      };
    },
  };
  return door;
}

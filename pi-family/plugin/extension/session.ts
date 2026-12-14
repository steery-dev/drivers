// What one conversation's copy holds: what it kept, the context it speaks through,
// its background timers, and its parts, which reach each other through it.

import { restored } from "./kept.ts";
import type { Api, Context } from "./api.ts";
import type { Carried, Kept } from "./kept.ts";
import { turns } from "./turns.ts";
import type { Turns } from "./turns.ts";
import { saying } from "./saying.ts";
import type { Saying } from "./saying.ts";
import { compaction } from "./compaction.ts";
import type { Compaction } from "./compaction.ts";
import { door } from "./door.ts";
import type { Door } from "./door.ts";
import { feed } from "./feed.ts";
import type { Feed } from "./feed.ts";
import { relay } from "./relay.ts";
import type { Relay } from "./relay.ts";
import { mcp } from "./mcp.ts";
import type { Mcp } from "./mcp.ts";
import { ops } from "./ops.ts";
import type { Ops } from "./ops.ts";
import { lifecycle } from "./lifecycle.ts";
import type { Lifecycle } from "./lifecycle.ts";
import { dialogs } from "./dialogs.ts";
import type { Dialogs } from "./dialogs.ts";
import { observer } from "./observer.ts";
import type { Observer } from "./observer.ts";
import { HARNESS, MCP } from "./config.ts";

export class Session {
  readonly pi: Api;
  readonly carried: Carried;
  // Per conversation. pi builds this again for every session it replaces the last one
  // with and at every `/reload` ([`reloading`]), and omp for every session it runs, a
  // sub-agent's included; the loader builds it again for a session already under way,
  // carrying on from what the copy before kept.
  readonly kept: Kept;
  // The context the harness last handed a handler: the one the door speaks through.
  live: Context | undefined;
  // omp mutates its SessionManager in place before announcing a switch. Keep the
  // identity this copy took up, not another read through that mutable object.
  sessionId: string | undefined;
  readonly sessionIdOf = (ctx: Context | undefined): string | undefined => {
    try {
      return ctx?.sessionManager.getSessionId();
    } catch {
      return undefined;
    }
  };
  readonly inSession = (id: string | undefined): boolean =>
    !this.ending && id !== undefined && this.sessionId === id && this.sessionIdOf(this.live) === id;
  readonly self = {};
  /** Pending background timers and immediates owned by this copy: cancelled on shutdown, stop, or switch. */
  readonly bgTimers = new Set<ReturnType<typeof setTimeout>>();
  readonly bgImmediates = new Set<ReturnType<typeof setImmediate>>();
  readonly bgTimeout = (fn: () => void, ms: number): ReturnType<typeof setTimeout> => {
    const timer = setTimeout(() => {
      this.bgTimers.delete(timer);
      fn();
    }, ms);
    timer.unref?.();
    this.bgTimers.add(timer);
    return timer;
  };
  readonly bgClearTimeout = (timer: ReturnType<typeof setTimeout> | undefined) => {
    if (!timer) return;
    clearTimeout(timer);
    this.bgTimers.delete(timer);
  };
  readonly bgImmediate = (fn: () => void): ReturnType<typeof setImmediate> => {
    const immediate = setImmediate(() => {
      this.bgImmediates.delete(immediate);
      fn();
    });
    immediate.unref?.();
    this.bgImmediates.add(immediate);
    return immediate;
  };
  /** This copy is letting go: the runtime's asks are refused `ending`. */
  ending = false;
  readonly turns: Turns;
  readonly saying: Saying;
  readonly compaction: Compaction;
  readonly door: Door;
  readonly feed: Feed;
  readonly relay: Relay;
  readonly mcp: Mcp;
  readonly ops: Ops;
  readonly lifecycle: Lifecycle;
  /** pi: extension dialogs asked as cards over the door. */
  readonly dialogs: Dialogs;
  /** pi: the model apart from the session's that keeps its Steery timeline, where one is named. */
  readonly observer: Observer;

  constructor(pi: Api, carried: Carried) {
    this.pi = pi;
    this.carried = carried;
    this.kept = restored(carried.kept);
    this.turns = turns(this);
    this.saying = saying(this);
    this.compaction = compaction(this);
    this.door = door(this);
    this.feed = feed(this);
    this.relay = relay(this);
    this.mcp = mcp(this);
    this.ops = ops(this);
    this.lifecycle = lifecycle(this);
    this.dialogs = dialogs(this);
    this.observer = observer({
      pi,
      url: typeof MCP.url === "string" ? MCP.url : "",
      headers: (ctx) => this.mcp.callerHeaders(ctx),
      skill: () => this.turns.skill,
      keeps: (ctx) =>
        HARNESS === "pi" &&
        typeof MCP.url === "string" &&
        this.mcp.registers() &&
        !this.turns.untold &&
        !this.lifecycle.led(ctx),
    });
  }
}

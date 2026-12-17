// The agent's messages as the model writes them (`live` frames).

import { fitted, scalars, shared, voiced } from "./text.ts";
import type { Session } from "./session.ts";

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

/** The message the model writes now. */
type Speaking = {
  message: string;
  first_at: number;
  at: number;
  latest: unknown;
  /** How it stopped, once it ended: the end goes once all its text went. */
  stop?: string;
  forming?: string;
  agent: { text: string; count: number };
  thought: { text: string; count: number };
};

export type Relay = {
  takesLive: boolean;
  speaking: Speaking | undefined;
  liveTimer: NodeJS.Timeout | undefined;
  liveAt: number;
  readonly liveEnded: Set<string>;
  readonly speak: (id: string, now: number) => Speaking;
  readonly noteLive: () => void;
  readonly flushLive: () => boolean;
  readonly wrote: (message: unknown) => void;
  readonly liveEnd: (message: { timestamp?: unknown; stopReason?: unknown }) => void;
};

export function relay(s: Session): Relay {
  const relay: Relay = {
    /** The runtime welcomed this door with `live`: it takes the agent's messages as they are written. */
    takesLive: false,
    /**
     * The assistant message being written: `message` its `timestamp`, omp's own identity of
     * it and the reply's from its first piece on; its newest form; and of each voice the text
     * this door has sent, and its length in Unicode scalar values.
     */
    speaking: undefined,
    liveTimer: undefined,
    liveAt: 0,
    /** Messages that ended, oldest first, at most [`LIVE_ENDED_KEPT`]: their late pieces are dropped. */
    liveEnded: new Set<string>(),
    /** The message `id` is the one being written now; one that was before goes out first, whole. */
    speak: (id: string, now: number): Speaking => {
      const was = relay.speaking;
      if (was?.message === id) return was;
      while (was && relay.speaking === was && relay.flushLive());
      relay.speaking = {
        message: id,
        first_at: now,
        at: now,
        latest: undefined,
        agent: { text: "", count: 0 },
        thought: { text: "", count: 0 },
      };
      return relay.speaking;
    },
    /** The message changed: first token and end flush immediately; steady updates within [`LIVE_EVERY_MS`]. */
    noteLive: () => {
      const one = relay.speaking;
      if (!one) return;
      const urgent =
        (one.agent.count === 0 && one.thought.count === 0) ||
        one.stop !== undefined ||
        Date.now() >= relay.liveAt + LIVE_EVERY_MS;
      if (urgent) {
        relay.flushLive();
        return;
      }
      if (relay.liveTimer) return;
      relay.liveTimer = setTimeout(relay.flushLive, Math.max(1, relay.liveAt + LIVE_EVERY_MS - Date.now()));
      relay.liveTimer.unref?.();
    },
    /**
     * Send what of the message being written changed since the last frame: each voice's text
     * from where it first differs from what was sent, and its end once all its text went.
     * Returns whether text was left for the next frame.
     */
    flushLive: (): boolean => {
      clearTimeout(relay.liveTimer);
      relay.liveTimer = undefined;
      const one = relay.speaking;
      if (!one || !relay.takesLive) return false;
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
      const sent = s.door.send({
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
        relay.speaking = undefined;
        return false;
      }
      relay.liveAt = Date.now();
      if (end) relay.speaking = undefined;
      else if (left) relay.noteLive();
      return left;
    },
    /** omp wrote more of an assistant message. Runs for every piece, so it only keeps the newest form. */
    wrote: (message: unknown) => {
      if (!relay.takesLive || !message || typeof message !== "object") return;
      if (!("role" in message) || message.role !== "assistant") return;
      if (!("timestamp" in message) || typeof message.timestamp !== "number") return;
      const id = String(message.timestamp);
      // omp hands extensions a message's end before the pieces it queued for them.
      if (relay.liveEnded.has(id)) return;
      const now = Date.now();
      const one = relay.speak(id, now);
      one.latest = message;
      one.at = now;
      relay.noteLive();
    },
    /** An assistant message ended: its final text, then its end, go now. */
    liveEnd: (message: { timestamp?: unknown; stopReason?: unknown }) => {
      if (!relay.takesLive || typeof message.timestamp !== "number") return;
      const id = String(message.timestamp);
      if (relay.liveEnded.has(id)) return;
      const now = Date.now();
      const one = relay.speak(id, now);
      one.latest = message;
      one.at = now;
      one.stop = (typeof message.stopReason === "string" ? LIVE_STOPS[message.stopReason] : undefined) ?? "stop";
      relay.liveEnded.add(id);
      for (const old of relay.liveEnded) {
        if (relay.liveEnded.size <= LIVE_ENDED_KEPT) break;
        relay.liveEnded.delete(old);
      }
      relay.flushLive();
    },
  };
  return relay;
}

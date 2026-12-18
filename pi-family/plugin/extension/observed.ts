// What the observer reads of a conversation: the messages of its branch after a mark, as
// short plain text. Custom messages, Steery's reminders among them, are left out, and so are
// the session's own calls to Steery: the observer never reads Steery's words back.
//
// The agent's thinking goes in: its plan, the causes it found and what it decided live
// there, where its replies between calls are often a few words. When the window runs long,
// tool calls, results and thoughts shrink first; then the oldest calls go, then the oldest
// results, then the oldest thoughts, and the agent's and person's own words go last.

import { steerys } from "./api.ts";
import { entryId } from "./text.ts";

/** The longest piece of one entry the observer reads, in characters, and of all of them. */
const SAID_MAX = 1500;
const THOUGHT_MAX = 500;
const CALLED_MAX = 300;
/** A result says what the agent read: a sub-agent's report, a test run, a query's rows. */
const RESULT_MAX = 1500;
/** What a thought, a call and a result shrink to when the window runs long. */
const THOUGHT_SHORT = 240;
const CALLED_SHORT = 120;
const RESULT_SHORT = 300;
const ALL_MAX = 24_000;
/** The longest the person's last ask is said, where the window holds none. */
const ASKED_MAX = 800;
/** The most links the observer is offered. */
const LINKS_MAX = 12;

function flat(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function cut(text: string, most: number): string {
  const one = flat(text);
  return one.length <= most ? one : `${one.slice(0, most)}…`;
}

/** Its start and its end: a command's or a test run's summary is often its last line. */
function ends(text: string, most: number): string {
  const one = flat(text);
  if (one.length <= most) return one;
  const tail = Math.floor(most / 3);
  return `${one.slice(0, most - tail)} … ${one.slice(one.length - tail)}`;
}

function texts(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .flatMap((part: unknown) =>
      part &&
      typeof part === "object" &&
      "type" in part &&
      part.type === "text" &&
      "text" in part &&
      typeof part.text === "string"
        ? [part.text]
        : [],
    )
    .join("\n");
}

/** What goes first when the window runs long: calls, then results, then thoughts, then words. */
const KINDS = ["call", "result", "thought", "words"] as const;

/** One piece of the window: `short` is what it shrinks to before any piece goes. */
type Piece = { kind: (typeof KINDS)[number]; text: string; short?: string };

const LINKED = /\[([^\]\n]{1,80})\]\(((?:https?|steery):\/\/[^)\s]+)\)/g;
const BARE = /(?:https?|steery):\/\/[^\s)"'<>\]\\`]+/g;
/** The outside things a line names: a pull request, an issue, a commit, a run. */
const WORK = /\/(pull|pulls|issues?|commit|merge_requests|actions\/runs|browse)\/[\w.-]+|^steery:\/\//;

/** Links in `text`: written as a mention, or bare where `all`, or else only work things. */
function linksOf(text: string, all: boolean, into: Map<string, string>): void {
  const said = (url: string, as: string) => {
    into.delete(url);
    into.set(url, as);
  };
  for (const [, label, url] of text.matchAll(LINKED)) said(url!, `[${label}](${url})`);
  for (const [url] of text.matchAll(BARE)) {
    const clean = url.replace(/[.,;:]+$/, "");
    const known = into.get(clean);
    if (known !== undefined || all || WORK.test(clean)) said(clean, known ?? clean);
  }
}

/** One entry as the observer reads it, or nothing where it reads none of it. */
function pieces(entry: Record<string, unknown>, steery: Set<string>, links: Map<string, string>): Piece[] {
  if (entry.type === "compaction") return [{ kind: "words", text: "[The conversation was compacted here.]" }];
  if (entry.type !== "message") return [];
  const message = entry.message as Record<string, unknown> | undefined;
  switch (message?.role) {
    case "user": {
      const said = texts(message.content);
      if (!said.trim()) return [];
      linksOf(said, true, links);
      return [{ kind: "words", text: `PERSON: ${cut(said, SAID_MAX)}` }];
    }
    case "assistant": {
      const blocks = Array.isArray(message.content) ? message.content : [];
      const out: Piece[] = [];
      for (const block of blocks) {
        if (!block || typeof block !== "object") continue;
        const one = block as Record<string, unknown>;
        if (one.type === "thinking" && typeof one.thinking === "string" && one.thinking.trim())
          out.push({
            kind: "thought",
            text: `THINK: ${cut(one.thinking, THOUGHT_MAX)}`,
            short: `THINK: ${cut(one.thinking, THOUGHT_SHORT)}`,
          });
        if (one.type === "text" && typeof one.text === "string" && one.text.trim()) {
          linksOf(one.text, true, links);
          out.push({ kind: "words", text: `AGENT: ${cut(one.text, SAID_MAX)}` });
        }
        if (one.type === "toolCall" && typeof one.name === "string") {
          const args = JSON.stringify(one.arguments ?? {});
          if (steerys(one.name) !== undefined) {
            if (typeof one.id === "string") steery.add(one.id);
            continue;
          }
          linksOf(args, false, links);
          out.push({
            kind: "call",
            text: `CALL ${one.name} ${cut(args, CALLED_MAX)}`,
            short: `CALL ${one.name} ${cut(args, CALLED_SHORT)}`,
          });
        }
      }
      return out;
    }
    case "toolResult": {
      const said = texts(message.content);
      // Steery's answers name its things: their addresses are the mentions a line may use.
      if (typeof message.toolCallId === "string" && steery.has(message.toolCallId)) {
        linksOf(said, true, links);
        return [];
      }
      linksOf(said, false, links);
      const name = typeof message.toolName === "string" ? message.toolName : "tool";
      const head = `RESULT ${name}${message.isError === true ? " (error)" : ""}: `;
      return [{ kind: "result", text: `${head}${ends(said, RESULT_MAX)}`, short: `${head}${ends(said, RESULT_SHORT)}` }];
    }
    default:
      return [];
  }
}

export type Observed = {
  /** The window, as the observer reads it. */
  text: string;
  /** The newest entry it covers. */
  last: string | undefined;
  /** The person's newest words before the window, where the window holds none. */
  asked?: string;
  /** Things the window names with an address, newest last: what a line may mention. */
  links: string[];
};

/**
 * The branch after the entry `after` (all of it where `after` is not on it), as the observer
 * reads it. Where all of it would be too long: calls, results and thoughts shrink, then the
 * oldest of each kind go in [`KINDS`] order, the person's first words kept.
 */
export function observed(branch: readonly unknown[], after: string | undefined): Observed {
  const at = after === undefined ? -1 : branch.findIndex((entry) => entryId(entry) === after);
  const steery = new Set<string>();
  const links = new Map<string, string>();
  const window: Piece[] = [];
  let last: string | undefined;
  let asked: string | undefined;
  for (const [index, entry] of branch.entries()) {
    if (!entry || typeof entry !== "object") continue;
    const one = entry as Record<string, unknown>;
    if (index <= at) {
      const message = one.type === "message" ? (one.message as Record<string, unknown> | undefined) : undefined;
      if (message?.role === "user" && texts(message.content).trim()) asked = texts(message.content);
      // A call before the window whose result is in it.
      if (message?.role === "assistant" && Array.isArray(message.content))
        for (const block of message.content as Record<string, unknown>[])
          if (block?.type === "toolCall" && steerys(block.name) !== undefined && typeof block.id === "string")
            steery.add(block.id);
      continue;
    }
    last = entryId(one) ?? last;
    window.push(...pieces(one, steery, links));
  }
  let size = window.reduce((sum, piece) => sum + piece.text.length + 1, 0);
  if (size > ALL_MAX)
    for (const piece of window)
      if (piece.short) {
        size -= piece.text.length - piece.short.length;
        piece.text = piece.short;
      }
  const first = window.find((piece) => piece.text.startsWith("PERSON: "));
  const kept = new Set(window);
  for (const kind of KINDS)
    for (const piece of window) {
      if (size <= ALL_MAX) break;
      if (piece === first || piece.kind !== kind) continue;
      kept.delete(piece);
      size -= piece.text.length + 1;
    }
  const left = kept.size < window.length;
  const lines = window.filter((piece) => kept.has(piece)).map((piece) => piece.text);
  if (left) lines.splice(first && lines[0] === first.text ? 1 : 0, 0, "[Entries left out.]");
  const said = window.some((piece) => piece.text.startsWith("PERSON: "));
  return {
    text: lines.join("\n"),
    last,
    ...(asked && !said ? { asked: cut(asked, ASKED_MAX) } : {}),
    links: [...links.values()].slice(-LINKS_MAX),
  };
}

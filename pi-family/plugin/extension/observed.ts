// What the observer reads of a conversation: the messages of its branch after a mark, as
// short plain text. Custom messages, Steery's reminders among them, are left out, so the
// observer never reads Steery's words back.

import { entryId } from "./text.ts";

/** The longest piece of one entry the observer reads, in characters, and of all of them. */
const SAID_MAX = 1500;
const CALLED_MAX = 300;
const ALL_MAX = 24_000;

function cut(text: string, most: number): string {
  const flat = text.replace(/\s+/g, " ").trim();
  return flat.length <= most ? flat : `${flat.slice(0, most)}…`;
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

/** One entry as the observer reads it, or nothing where it reads none of it. */
function line(entry: Record<string, unknown>): string | undefined {
  if (entry.type === "compaction") return "[The conversation was compacted here.]";
  if (entry.type !== "message") return undefined;
  const message = entry.message as Record<string, unknown> | undefined;
  switch (message?.role) {
    case "user": {
      const said = texts(message.content);
      return said.trim() ? `PERSON: ${cut(said, SAID_MAX)}` : undefined;
    }
    case "assistant": {
      const blocks = Array.isArray(message.content) ? message.content : [];
      const out: string[] = [];
      for (const block of blocks) {
        if (!block || typeof block !== "object") continue;
        const one = block as Record<string, unknown>;
        if (one.type === "text" && typeof one.text === "string" && one.text.trim())
          out.push(`AGENT: ${cut(one.text, SAID_MAX)}`);
        if (one.type === "toolCall" && typeof one.name === "string")
          out.push(`CALL ${one.name} ${cut(JSON.stringify(one.arguments ?? {}), CALLED_MAX)}`);
      }
      return out.length ? out.join("\n") : undefined;
    }
    case "toolResult": {
      const name = typeof message.toolName === "string" ? message.toolName : "tool";
      return `RESULT ${name}${message.isError === true ? " (error)" : ""}: ${cut(texts(message.content), CALLED_MAX)}`;
    }
    default:
      return undefined;
  }
}

/**
 * The branch after the entry `after` (all of it where `after` is not on it), as the observer
 * reads it, with the newest entry it covers. Where all of it would be too long: the person's
 * first words in it, then its newest part.
 */
export function observed(
  branch: readonly unknown[],
  after: string | undefined,
): { text: string; last: string | undefined } {
  const at = after === undefined ? -1 : branch.findIndex((entry) => entryId(entry) === after);
  const lines: string[] = [];
  let last: string | undefined;
  for (const entry of branch.slice(at + 1)) {
    if (!entry || typeof entry !== "object") continue;
    const one = entry as Record<string, unknown>;
    last = entryId(one) ?? last;
    const said = line(one);
    if (said) lines.push(said);
  }
  const text = lines.join("\n");
  if (text.length <= ALL_MAX) return { text, last };
  const first = lines.find((one) => one.startsWith("PERSON: ")) ?? "";
  const tail = text.slice(text.length - (ALL_MAX - first.length));
  return { text: `${first}\n[Entries left out.]\n${tail.slice(tail.indexOf("\n") + 1)}`, last };
}

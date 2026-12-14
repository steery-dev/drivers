// Steery's skill block, which goes last into every turn's system prompt.

import { readFileSync } from "node:fs";
import { HARNESS } from "./config.ts";

/**
 * The skill's body, frontmatter cut, in one block that names it, or nothing where the file
 * is missing or empty. The block goes last in the system prompt of every turn
 * ([`skilled`]): read once per session, it is the same text each turn, so the provider's
 * cached prefix holds.
 */
export function skillBlock(file: string): string | undefined {
  let text: string;
  try {
    text = readFileSync(file, "utf8");
  } catch {
    return undefined;
  }
  const front = /^---\r?\n[\s\S]*?\r?\n---[ \t]*(?:\r?\n|$)/.exec(text);
  const body = (front ? text.slice(front[0].length) : text).trim();
  return body ? `<skill name="steery">\n${body}\n</skill>` : undefined;
}

/** The turn's system prompt with the skill's block after it: omp's is parts, pi's one text. */
export function skilled(system: unknown, block: string): string | string[] | undefined {
  if (HARNESS === "omp") return Array.isArray(system) ? [...system, block] : undefined;
  return typeof system === "string" ? `${system}\n\n${block}` : undefined;
}

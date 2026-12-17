// Text helpers the door's frames share: Unicode counts, JSON-sized cuts and Steery's envelope.

import { stripVTControlCharacters } from "node:util";

/** Steery's words as the agent reads every moment's: a reminder the harness gives, named Steery's. */
export function enveloped(line: string): string {
  return `<system-reminder reason="steery">\n${line}\n</system-reminder>`;
}

/** An entry's id, as both harnesses name every entry after the `session` header. */
export function entryId(entry: unknown): string | undefined {
  if (!entry || typeof entry !== "object" || !("id" in entry)) return undefined;
  return typeof entry.id === "string" && entry.id ? entry.id : undefined;
}

/**
 * One voice's whole text of an assistant message: its non-blank `kind` blocks' `field`
 * joined with `"\n"`, as the driver's fold joins them (`events.rs` `answer`), so the live
 * text and the recorded words agree.
 */
export function voiced(blocks: readonly unknown[], kind: string, field: string): string {
  const said: string[] = [];
  for (const block of blocks) {
    if (!block || typeof block !== "object") continue;
    const one = block as Record<string, unknown>;
    const text = one[field];
    if (one.type === kind && typeof text === "string" && text.trim()) said.push(text);
  }
  return said.join("\n");
}

function highSurrogate(unit: number): boolean {
  return unit >= 0xd800 && unit <= 0xdbff;
}

/** The length of `text` in Unicode scalar values, as the door counts `from`. */
export function scalars(text: string): number {
  let count = 0;
  for (let at = 0; at < text.length; at++) {
    if (highSurrogate(text.charCodeAt(at)) && at + 1 < text.length) at++;
    count++;
  }
  return count;
}

/** How many leading UTF-16 units `a` and `b` share, never ending inside a character. */
export function shared(a: string, b: string): number {
  const most = Math.min(a.length, b.length);
  let at = 0;
  while (at < most && a.charCodeAt(at) === b.charCodeAt(at)) at++;
  if (at > 0 && highSurrogate(b.charCodeAt(at - 1))) at--;
  return at;
}

/** The longest start of `text` whose JSON takes at most `room` bytes, never ending inside a character. */
export function fitted(text: string, room: number): string {
  const size = Buffer.byteLength(JSON.stringify(text));
  if (size <= room) return text;
  let end = Math.floor((text.length * room) / size);
  while (end > 0) {
    if (highSurrogate(text.charCodeAt(end - 1))) end--;
    const cut = text.slice(0, end);
    if (Buffer.byteLength(JSON.stringify(cut)) <= room) return cut;
    end = Math.floor(end * 0.9);
  }
  return "";
}

/** `text` on one line, its whitespace collapsed and its terminal styling gone, cut to `max` characters with `…`. */
export function oneLine(text: string, max: number): string {
  const line = stripVTControlCharacters(text).replace(/\s+/g, " ").trim();
  const chars = [...line];
  return chars.length > max ? `${chars.slice(0, max - 1).join("")}…` : line;
}

export function str(value: unknown): string {
  return typeof value === "string" ? value : "";
}

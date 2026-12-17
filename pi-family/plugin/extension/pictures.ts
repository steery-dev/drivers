// The words and pictures the door hands to the harness, as the parts `sendUserMessage` takes.

import { readFileSync, statSync } from "node:fs";
import { isAbsolute } from "node:path";

/** A user message's words, as the text the harness took. */
export function spoken(message: unknown): string | undefined {
  if (!message || typeof message !== "object" || !("role" in message) || message.role !== "user") return undefined;
  const content = "content" in message ? message.content : undefined;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return undefined;
  return content
    .flatMap((part: unknown) =>
      part && typeof part === "object" && "type" in part && part.type === "text" && "text" in part ? [part.text] : [],
    )
    .join("\n");
}

/** A part of what both harnesses' `sendUserMessage` takes: pi-ai's `TextContent` or `ImageContent`. */
export type Part = { type: "text"; text: string } | { type: "image"; data: string; mimeType: string };

/**
 * The most pictures one say hands in: the fewest a model of either harness takes in one
 * message (pi 1.0.0's catalog, Bedrock's `inputLimits.images.maxPerMessage`); omp shrinks
 * every picture of a request that holds more (`ANTHROPIC_MANY_IMAGE_THRESHOLD`).
 */
const PICTURES_MAX = 20;
/**
 * The largest picture file handed in: omp's `MAX_IMAGE_INPUT_BYTES`, the largest image file
 * it reads in itself. Each harness shrinks every picture to its model's size before it
 * goes out (omp to 500 KiB, pi to 4.5 MiB).
 */
const PICTURE_BYTES_MAX = 20 << 20;
/** A Markdown picture and its target: in `<…>` where the runtime wrapped a path holding a space or a parenthesis. */
const PICTURE = /!\[[^\]\n]*\]\((?:<([^<>\n]+)>|([^\s()<>]+))\)/g;
/** A file the runtime wrote for a Steery blob: `<config>/blobs/<sha256>/<name>`. */
const BLOB = /[\\/]blobs[\\/][0-9a-f]{64}[\\/][^\\/]+$/;
const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

/** A picture's media type, from its leading bytes, where it is one both harnesses take. */
function pictureType(bytes: Buffer): string | undefined {
  if (bytes.subarray(0, PNG.length).equals(PNG)) return "image/png";
  if (bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) return "image/jpeg";
  const head = bytes.toString("latin1", 0, 12);
  if (head.startsWith("GIF87a") || head.startsWith("GIF89a")) return "image/gif";
  if (head.startsWith("RIFF") && head.slice(8) === "WEBP") return "image/webp";
  return undefined;
}

/**
 * What the harness is handed for `words`: the words themselves where they show no picture
 * it can take; else the words, unchanged, as one text part, then each picture they show
 * from a file the runtime wrote for a Steery blob (`blobs.rs` `localize`), read in once.
 * A picture missing, of another type, or past [`PICTURES_MAX`] or [`PICTURE_BYTES_MAX`]
 * stays its path in the words only.
 */
export function handed(words: string): string | Part[] {
  const parts: Part[] = [{ type: "text", text: words }];
  const read = new Set<string>();
  for (const [, wrapped, bare] of words.matchAll(PICTURE)) {
    if (parts.length > PICTURES_MAX) break;
    const path = wrapped ?? bare;
    if (path === undefined || read.has(path) || !isAbsolute(path) || !BLOB.test(path)) continue;
    read.add(path);
    try {
      if (statSync(path).size > PICTURE_BYTES_MAX) continue;
      const bytes = readFileSync(path);
      const mimeType = pictureType(bytes);
      if (mimeType) parts.push({ type: "image", data: bytes.toString("base64"), mimeType });
    } catch {
      continue;
    }
  }
  return parts.length > 1 ? parts : words;
}

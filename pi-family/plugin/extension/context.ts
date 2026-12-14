// What a conversation's context holds and costs: its tokens, where a compaction would cut
// it, whether the cut is worth a cache write, and the prelude that keeps a compacted context cached.

import type { Context, Model } from "./api.ts";

/** What pi counts an image as, in characters, for its four-to-a-token estimate. */
const IMAGE_CHARS = 4800;

/** Characters to a token where a branch's model counted none of it ([`tokenRate`]): pi's own estimate. */
const CHARS_PER_TOKEN = 4;

/**
 * The least share of what the context holds after a compaction that the compaction must
 * forget while the provider still caches the context ([`worth`]). Every call after it then
 * reads what it forgot no more, at a cache read each, but the first writes all that stays to
 * the cache again, twenty times a read for Anthropic's one-hour entries. Over Steery's 145
 * compactions on one Mac on 2026-10-15, the 27 a half would have stopped lost $7.37 in 18
 * and saved $2.57 in 9.
 */
const WARM_SHARE = 0.5;

/** How long a provider caches a context after its last call: five minutes, or an hour where its writes say so ([`worth`]). */
const CACHED_MS = 5 * 60_000;
const CACHED_HOUR_MS = 60 * 60_000;

/**
 * The turn and its answer a compacted context opens with, before its summary ([`opened`]).
 * A proxy that cloaks the harness as Claude Code on a Claude subscription (CLIProxyAPI) sends
 * the system prompt as a turn after the first person's turn, so a compaction changed what
 * comes before it and the call after wrote it to the cache again; after these it stays
 * cached, its breakpoint kept ([`unanchored`]). Through omp on 2026-10-16, the call after a
 * new summary read 22,427 tokens from the cache and wrote 1,369 with both; with either
 * missing it read 8,339, the tools alone, and wrote about 15,400. A bare marker: the summary
 * after it, Steery's or the harness's own, says what it is.
 */
const OPENING = "Earlier work follows.";
const OPENED = "Understood.";

/** The fields of a message and its parts whose characters a model reads. */
const READ_FIELDS: Record<string, true> = {
  content: true,
  text: true,
  thinking: true,
  name: true,
  command: true,
  output: true,
  summary: true,
};

/**
 * How much of its context window the conversation has left, 0 to 1, where it is known.
 *
 * The harness's own figure is an estimate wherever it stops trusting the model's count:
 * pi, after any edit to the context, counts four characters to a token, and read 630,362
 * tokens for a conversation the model had counted at 1,000,920 — 63% used while the model
 * refused every request as too long. The model's own count stands until a compaction or a
 * branch summary replaces what it read ([`newest`]), so the larger of the two is used.
 */
export function left(ctx: Context): number | undefined {
  try {
    const usage = ctx.getContextUsage?.();
    const window = usage?.contextWindow;
    if (typeof window !== "number" || !(window > 0)) return undefined;
    const estimate = typeof usage?.tokens === "number" ? usage.tokens : undefined;
    const model = newest(ctx.sessionManager.getBranch?.() ?? [])?.total;
    const tokens = estimate === undefined ? model : Math.max(estimate, model ?? 0);
    if (tokens === undefined) return undefined;
    return Math.min(1, Math.max(0, 1 - tokens / window));
  } catch {
    return undefined;
  }
}

/**
 * What the model counted for a response of the assistant's: the tokens it read (`read`),
 * all it read and wrote (`total`), and whether it wrote the cache's one-hour entries (omp's
 * `usage.cttl`). None for a failed or aborted response, or one that counted nothing.
 */
function countedOf(entry: Entry): { read: number; total: number; hour: boolean } | undefined {
  if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return undefined;
  const message = entry.message as { role?: unknown; stopReason?: unknown; usage?: Record<string, unknown> };
  if (message.role !== "assistant" || message.stopReason === "error" || message.stopReason === "aborted") return undefined;
  const usage = message.usage ?? {};
  const n = (key: string) => (typeof usage[key] === "number" ? (usage[key] as number) : 0);
  const read = n("input") + n("cacheRead") + n("cacheWrite");
  const total = n("totalTokens") || read + n("output");
  if (!(total > 0)) return undefined;
  const ttl = usage.cttl && typeof usage.cttl === "object" ? (usage.cttl as Record<string, unknown>) : {};
  return { read, total, hour: typeof ttl.ephemeral1h === "number" && ttl.ephemeral1h > 0 };
}

/**
 * The newest response of a branch while it is still what the conversation holds — none once
 * a compaction or a branch summary came after it — at its index, with all its model counted.
 */
function newest(branch: readonly unknown[]): { at: number; entry: Entry; total: number } | undefined {
  for (let at = branch.length - 1; at >= 0; at--) {
    const entry = branch[at];
    if (!entry || typeof entry !== "object" || !("type" in entry)) continue;
    const one = entry as Entry;
    if (one.type === "compaction" || one.type === "branch_summary") return undefined;
    const counted = countedOf(one);
    if (counted) return { at, entry: one, total: counted.total };
  }
  return undefined;
}

/** A branch entry as both harnesses write one, its fields as far as they are read here. */
type Entry = {
  id?: unknown;
  type?: unknown;
  timestamp?: unknown;
  message?: unknown;
  firstKeptEntryId?: unknown;
  summary?: unknown;
  /** A compaction's: what its writer kept beside it, Steery's ask id for its own. */
  details?: unknown;
};

export function entriesOf(list: unknown): Entry[] {
  return Array.isArray(list) ? list.filter((one): one is Entry => !!one && typeof one === "object") : [];
}

/** When an entry was written, in milliseconds: both harnesses stamp it in ISO 8601. */
export function writtenAt(entry: Entry | undefined): number | undefined {
  const at = typeof entry?.timestamp === "string" ? Date.parse(entry.timestamp) : Number.NaN;
  return Number.isFinite(at) ? at : undefined;
}

/** The characters of what a model reads of an entry, as pi counts them for its estimate. */
function chars(value: unknown): number {
  if (typeof value === "string") return value.length;
  if (Array.isArray(value)) return value.reduce((sum: number, one) => sum + chars(one), 0);
  if (!value || typeof value !== "object") return 0;
  let sum = 0;
  for (const [key, field] of Object.entries(value)) {
    if (key === "type" && field === "image") return IMAGE_CHARS;
    if (key === "arguments") sum += JSON.stringify(field)?.length ?? 0;
    else if (READ_FIELDS[key]) sum += chars(field);
  }
  return sum;
}

/**
 * Tokens to a character of what the model reads of a branch, as its own model counted them:
 * how much more each response read than the one before it in the same context, over the
 * characters of the entries between ([`chars`]). Code and tool output run near two
 * characters a token, and pi's four counted about half of what Steery's compactions forgot.
 * Where the branch's model counted no such growth, pi's four ([`CHARS_PER_TOKEN`]).
 */
export function tokenRate(branch: Entry[]): number {
  let tokens = 0;
  let read = 0;
  let previous: { at: number; read: number } | undefined;
  for (let at = 0; at < branch.length; at++) {
    const entry = branch[at];
    if (entry.type === "compaction" || entry.type === "branch_summary") {
      previous = undefined;
      continue;
    }
    const counted = countedOf(entry);
    if (!counted || !(counted.read > 0)) continue;
    if (previous) {
      let between = 0;
      for (let one = previous.at; one < at; one++) between += chars(branch[one].message ?? branch[one]);
      const grew = counted.read - previous.read;
      if (grew > 0 && between > 0) {
        tokens += grew;
        read += between;
      }
    }
    previous = { at, read: counted.read };
  }
  return tokens > 0 ? tokens / read : 1 / CHARS_PER_TOKEN;
}

/**
 * Where Steery's compaction of a branch would cut ([`compact`]). The context starts at the
 * first entry the latest compaction kept, else at the first entry (`from`). The cut is the
 * last message of the person's or the assistant's — never a tool result — written at or
 * before `before`, after the latest compaction and the context's start; what it forgets is
 * every entry from the start to the cut but that compaction, at `rate` tokens a character
 * ([`tokenRate`]).
 */
export function cutOf(branch: Entry[], before: number, rate: number): { from: number; cut?: Entry; forgot: number } {
  const latest = branch.findLastIndex((entry) => entry.type === "compaction");
  const kept = latest < 0 ? 0 : branch.findIndex((entry) => entry.id === branch[latest]?.firstKeptEntryId);
  const start = kept < 0 ? latest : kept;
  const from = writtenAt(branch[start]) ?? Date.now();
  for (let at = branch.length - 1; at > Math.max(latest, start); at--) {
    const entry = branch[at];
    const message = entry?.message;
    const role = message && typeof message === "object" && "role" in message ? message.role : undefined;
    const when = writtenAt(entry);
    if (entry?.type !== "message" || (role !== "user" && role !== "assistant") || when === undefined || when > before) {
      continue;
    }
    let read = 0;
    for (const one of branch.slice(start, at)) read += one.type === "compaction" ? 0 : chars(one.message ?? one);
    return { from, cut: entry, forgot: Math.ceil(read * rate) };
  }
  return { from, forgot: 0 };
}

/**
 * Whether forgetting `forgot` tokens for a summary of `summary` tokens pays for itself
 * ([`WARM_SHARE`]). Always where the provider caches nothing of the context: no response
 * since the latest compaction ([`newest`]), or the newest written longer ago than the cache
 * lives — an hour where a response of the context wrote one-hour entries, else five
 * minutes. Else only where it forgets at least that share of what the context holds after.
 */
export function worth(branch: Entry[], forgot: number, summary: number, now: number): boolean {
  const last = newest(branch);
  const at = writtenAt(last?.entry);
  if (!last || at === undefined || now - at >= CACHED_HOUR_MS) return true;
  let cached = now - at < CACHED_MS;
  for (let one = last.at; !cached && one >= 0; one--) {
    const entry = branch[one];
    if (entry.type === "compaction" || entry.type === "branch_summary") break;
    cached = countedOf(entry)?.hour === true;
  }
  return !cached || forgot >= WARM_SHARE * (last.total - forgot + summary);
}

function hasCompactionBlock(value: unknown): boolean {
  return (
    Array.isArray(value) &&
    value.some((block) => !!block && typeof block === "object" && "type" in block && block.type === "compaction")
  );
}

/**
 * Whether a `compactionSummary` message carries a provider-owned compaction payload or
 * native `compaction` block. Providers require their own compaction block to stay first in
 * the request (Anthropic rejects a shifted block with `compaction_block_misplaced`), so
 * [`opened`] must leave it untouched.
 */
function hasProviderCompaction(message: object): boolean {
  if ("providerPayload" in message && message.providerPayload != null) return true;
  if ("content" in message && hasCompactionBlock(message.content)) return true;
  if ("blocks" in message && hasCompactionBlock(message.blocks)) return true;
  return false;
}

/**
 * The messages a call hands `model`, opened with [`OPENING`] and its answer where they start
 * with a plain compaction's summary; else nothing, and the call goes as it was. A summary
 * carrying a provider's own compaction payload or block stays first unchanged.
 */
export function opened(messages: unknown, model: Model | undefined): unknown[] | undefined {
  if (!Array.isArray(messages) || !model?.api) return undefined;
  const first: unknown = messages[0];
  if (!first || typeof first !== "object" || !("role" in first) || first.role !== "compactionSummary") return undefined;
  if (hasProviderCompaction(first)) return undefined;
  const timestamp = "timestamp" in first && typeof first.timestamp === "number" ? first.timestamp : Date.now();
  const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
  const usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost };
  return [
    { role: "user", content: [{ type: "text", text: OPENING }], timestamp },
    {
      role: "assistant",
      content: [{ type: "text", text: OPENED }],
      api: model.api,
      provider: model.provider,
      model: model.id,
      usage,
      stopReason: "stop",
      timestamp,
    },
    ...messages,
  ];
}

/**
 * A provider request with no cache breakpoint on its tools, else nothing where none carries
 * one. A request takes at most four; omp spends one on its tools, which every breakpoint
 * after them covers too. A proxy that cloaks it as Claude Code (CLIProxyAPI) adds its own and
 * then drops the earliest message's, the system prompt it moved into a turn ([`OPENING`]).
 */
export function unanchored(payload: unknown): unknown {
  if (!payload || typeof payload !== "object" || !("tools" in payload) || !Array.isArray(payload.tools)) return undefined;
  const anchored = (tool: unknown): tool is { cache_control: unknown } =>
    !!tool && typeof tool === "object" && "cache_control" in tool;
  if (!payload.tools.some(anchored)) return undefined;
  const tools = payload.tools.map((tool: unknown) => {
    if (!anchored(tool)) return tool;
    const { cache_control: _, ...rest } = tool;
    return rest;
  });
  return { ...payload, tools };
}

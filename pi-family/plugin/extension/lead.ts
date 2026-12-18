// Which conversation leads this process: a sub-agent's moments are filed under its lead,
// and the lead is the one the runtime's words reach.

import { existsSync } from "node:fs";
import { basename, dirname } from "node:path";
import type { Context } from "./api.ts";
import { HARNESS } from "./config.ts";

/**
 * Whose moment this is: the conversation, and for a sub-agent omp filed inside another's
 * transcript — `<lead>/<AgentId>.jsonl`, nested at most eight deep — the lead, with the
 * sub-agent's own identifier beside it, as the probe reads it. A sub-agent the lead marker
 * says ([`LEAD`]) is named by the document's `lead`.
 */
export function speaker(ctx: Context): { session_id: string; agent_id?: string } {
  const own = ctx.sessionManager.getSessionId();
  const file = ctx.sessionManager.getSessionFile?.();
  if (!file) return { session_id: own };
  let root = file;
  for (let depth = 0; depth < 8 && existsSync(`${dirname(root)}.jsonl`); depth++) {
    root = `${dirname(root)}.jsonl`;
  }
  const stem = basename(root, ".jsonl");
  const cut = stem.lastIndexOf("_");
  if (root === file || cut < 0) return { session_id: own };
  return { session_id: stem.slice(cut + 1), agent_id: own };
}

/**
 * The variable naming the conversation that leads every process started from it,
 * `<harness>:<session id>`: the runtime reads a harness process that inherited one naming
 * another conversation as that one's sub-agent, and files its Steery calls under it.
 */
const LEAD = "STEERY_LEAD";

/**
 * The lead this process inherited from whatever started it, read before any session here
 * says one. The first copy to read it keeps it on the process: a copy that takes over from
 * an earlier one reads what the process inherited, not what that one's lead set.
 */
export const INHERITED: string | undefined = inherited();

function inherited(): string | undefined {
  const shared = globalThis as unknown as Record<symbol, { lead?: string } | undefined>;
  const key = Symbol.for("steery.inherited");
  shared[key] ??= { lead: process.env[LEAD] || undefined };
  return shared[key].lead;
}

/**
 * The session in this process that leads it: the first one no other leads. omp runs its
 * sub-agents in the same process, and every one of them is led by it.
 */
let leading: object | undefined;

/** Whether a session of this process other than `self` leads it. */
export function ledByOther(self: object): boolean {
  return leading !== undefined && leading !== self;
}

/**
 * `self` leads this process, and every process it starts, as the conversation open in
 * `ctx`: said again where `self` already leads and its conversation moved.
 */
export function lead(self: object, ctx: Context): void {
  leading = self;
  process.env[LEAD] = marker(ctx);
}

/** Whether `self` leads this process. */
export function leads(self: object): boolean {
  return leading === self;
}

/** A session that led this process leads it no more: the next here may. */
export function unlead(self: object): void {
  if (leading !== self) return;
  leading = undefined;
  if (INHERITED === undefined) delete process.env[LEAD];
  else process.env[LEAD] = INHERITED;
}

/** What the lead marker says of the conversation open in `ctx`. */
export function marker(ctx: Context): string {
  return `${HARNESS}:${ctx.sessionManager.getSessionId()}`;
}

/** A conversation as Steery names one across harnesses. */
type Named = { harness: string; external_id: string };

/** The conversation the lead marker of this process names, where it names one other than `ctx`'s. */
function marked(ctx: Context): Named | undefined {
  const said = process.env[LEAD];
  if (!said || said === marker(ctx)) return undefined;
  const cut = said.indexOf(":");
  if (cut <= 0 || cut === said.length - 1) return undefined;
  return { harness: said.slice(0, cut), external_id: said.slice(cut + 1) };
}

/**
 * The conversation leading the one open in `ctx`: the one omp filed it inside, else the
 * one the lead marker names.
 */
export function leadOf(ctx: Context): Named | undefined {
  const who = speaker(ctx);
  if (who.agent_id !== undefined) return { harness: HARNESS, external_id: who.session_id };
  return marked(ctx);
}

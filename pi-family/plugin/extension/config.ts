// What `steery setup` writes into this copy for its machine and harness: the only module
// with placeholders (`build.rs`). Each sits inside a string literal, so the source stays valid.

/** `pi` or `omp`: the harness this copy was written for. */
export const HARNESS: string = "__STEERY_HARNESS__";

/**
 * Steery's skill, where `steery setup` wrote it: beside this copy, outside the harness's own
 * skills folder, so the harness lists it nowhere and only this copy's block carries it.
 */
export const SKILL: string = "__STEERY_SKILL__";

/**
 * `yes` where the driver picked protocol 17 (`steery_sdk::WORDS`): a turn's `settle` says
 * how the turn ended and the runtime decides from its own record whether its end is told
 * anything; the words come back bare, for this copy to wrap as every other moment's. Else
 * `no`: the runtime reads the settle of 16 and wraps its words itself.
 */
const PICKED: string = "__STEERY_WORDS__";
export const WORDS = PICKED === "yes";

/** The runtime's door. */
export const DOOR: string = "__STEERY_DOOR__";

/**
 * Steery's MCP entry, as `steery setup` would have written it into `mcp.json`, where this
 * copy registers it itself (pi); none where the harness reads its own file (omp).
 */
export const MCP: Record<string, unknown> = entry("__STEERY_MCP__");

/** Whether this copy registers Steery's MCP entry for each conversation. */
export const REGISTERS = Object.keys(MCP).length > 0;

/** The MCP entry this copy carries, or none where it carries none. */
function entry(json: string): Record<string, unknown> {
  try {
    const parsed: unknown = JSON.parse(json);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? (parsed as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}

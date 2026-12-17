// pi: Steery's MCP entry, registered for each conversation with headers naming it.

import { HARNESS, MCP, REGISTERS } from "./config.ts";
import { leadOf } from "./lead.ts";
import type { Context } from "./api.ts";
import type { Session } from "./session.ts";

export type Mcp = {
  readonly callerHeaders: (ctx: Context) => Record<string, string>;
  readonly bare: () => boolean;
  readonly registers: () => boolean;
  readonly register: (ctx: Context) => void;
  readonly reconnect: () => void;
};

export function mcp(s: Session): Mcp {
  const mcp: Mcp = {
    /**
     * pi: the headers that name the conversation on every call to Steery's tools: its own,
     * or for a sub-agent its lead's with its own id beside it. A sub-agent whose lead
     * nothing names says nobody, and its calls are filed as any unnamed caller's: it is
     * never named as a conversation of its own.
     */
    callerHeaders: (ctx: Context): Record<string, string> => {
      const own = ctx.sessionManager.getSessionId();
      if (!s.lifecycle.led(ctx)) return { "Steery-Harness": HARNESS, "Steery-External-Id": own };
      const lead = leadOf(ctx);
      return lead
        ? { "Steery-Harness": lead.harness, "Steery-External-Id": lead.external_id, "Steery-Sub-Agent": own }
        : {};
    },
    /**
     * A bare run (`--steery-bare`): its system prompt alone, with no skill block of Steery's,
     * and in pi its only tool the shell, with no MCP support.
     */
    bare: (): boolean => s.pi.getFlag?.("steery-bare") === true,
    /** pi: whether this conversation gets Steery's MCP entry: not in a bare run. */
    registers: (): boolean => REGISTERS && !mcp.bare(),
    /**
     * pi: Steery's MCP entry for this conversation, with headers naming it. pi connects it
     * as the session starts, and a registration the same as the one it holds changes
     * nothing. One pi refuses leaves the harness as it is without Steery.
     */
    register: (ctx: Context) => {
      if (!mcp.registers() || !s.pi.registerMcpServer) return;
      try {
        s.pi.registerMcpServer("steery", { ...MCP, headers: mcp.callerHeaders(ctx) });
      } catch {
        // The harness runs as without Steery's tools.
      }
    },
    /**
     * pi: connect Steery's tools again. A first connection that failed while the runtime
     * was away listed no tools, and one taken away hid them ([`reached`]): pi calls nothing
     * it does not list, so it never tries again by itself. A registration taken away and
     * given back connects at once. Given back a moment later, so pi sees two changes and
     * not one that changed nothing.
     */
    reconnect: () => {
      if (!mcp.registers() || !s.pi.unregisterMcpServer) return;
      try {
        s.pi.unregisterMcpServer("steery");
      } catch {
        return;
      }
      s.bgTimeout(() => {
        if (s.live && !s.ending) mcp.register(s.live);
      }, 0);
    },
  };
  return mcp;
}

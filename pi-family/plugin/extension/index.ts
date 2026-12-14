// Steery's extension, written by the runtime once per version, and run by the loader
// `steery setup` writes into each harness's `extensions/` (`loader.ts`).
//
// One extension for pi and for omp, which is pi's fork and keeps its extension API: one copy
// per harness, naming the harness in `config.ts`, and the loader moves every session of a process
// onto a newer copy as soon as the runtime names one: a copy lets go of all it holds when
// it is stopped, and the next takes the session up where it stood ([`Carried`]).
//
// Each conversation's copy opens one door: a WebSocket to this machine's runtime on its
// loopback listener, speaking the plugin door, version 1 (PROTOCOL.md §4.4). Over it the
// copy says what the conversation is doing as it changes (`state`, a LiveState) and the
// harness's moments as they happen (`moment`, the hook document the driver's `hook/read`
// reads), and, where the runtime asks, the session's entries as the harness appends them
// (`entries`, which the driver's `sessions/fold` reads) and the agent's messages as the
// model writes them (`live`); at each turn the person starts
// the runtime answers the one paragraph Steery has for its agent (`say`), and at a turn's
// end (`settle`) the words that keep it going. In a
// conversation Steery started, the runtime asks the copy over the same door to hand words
// to it (`say`: the words, and each picture they show from a file the runtime wrote for a
// Steery blob read in beside them, [`handed`]), switch its model (`pick`), stop a turn
// (`stop`) and compact it (`compact`). The copy draws nothing in the harness and takes no
// answer there: a person answers Steery on Steery's own surfaces. pi's copy also carries
// Steery's MCP entry, registering it for each conversation with headers naming it; omp
// lets no extension register one, so its copy carries none and omp reaches Steery through
// the entry `steery setup` writes into its own `mcp.json`. Each place the two harnesses'
// APIs differ is a branch on `HARNESS` (`config.ts`), in this folder and nowhere else. Nothing here decides
// anything or stands in a call's way: every handler
// observes, the only waits are short and bounded — a moment's answer, a settle's, and a
// conversation's last moments as it closes — a failure is swallowed, and a Steery that
// is gone leaves the harness exactly as it would be without this file.

import type { Api } from "./api.ts";
import { HARNESS } from "./config.ts";
import type { Carried, Running } from "./kept.ts";
import { hooks } from "./hooks.ts";
import { Session } from "./session.ts";

export const surfaces = {
  // The pick a run the runtime starts was given, beside pi's own `--model` and
  // `--thinking`, which pi may resolve to something else: checked as the run's words
  // come in (`input`, below). pi refuses a flag nobody registered before anything
  // starts, which is the runtime's sign this copy is absent. omp is given none: the
  // runtime checks a pick against omp's own catalog before the run starts.
  // `steery-bare`, in both: a bare run ([`bare`]).
  flags: [
    ...(HARNESS === "pi"
      ? [
          { name: "steery-model", description: "The model that Steery's runtime picked", type: "string" as const },
          {
            name: "steery-thinking",
            description: "The thinking level that Steery's runtime picked",
            type: "string" as const,
          },
        ]
      : []),
    {
      name: "steery-bare",
      description: "A bare run: no skill block or MCP entry of Steery's",
      type: "boolean" as const,
    },
  ],
};

export default function steery(pi: Api, carried: Carried = {}): Running {
  const s = new Session(pi, carried);
  hooks(s);
  // A session already under way that the loader moved onto this copy begins here, with
  // no SessionStart moment: nothing started.
  if (carried.ctx) s.lifecycle.begin(carried.ctx);
  return s.lifecycle.running;
}

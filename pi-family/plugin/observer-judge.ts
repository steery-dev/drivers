// Grades observer replays (`observer-replay.ts`) against the lines the session's own model
// wrote live: which of its findings the observer kept, and which concluded lines say a
// result rather than the steps taken.
//
//   node observer-judge.ts --model <provider>/<id> [--facts <dir>] <replay.json>...
//
// The judge reads both timelines, never the transcript: the session model's lines are the
// reference for what was found. Their key facts are listed once per session, in `--facts`
// (beside the replays by default), so every replay of a session is held to the same list.
// Concluded lines are graded blind, shuffled, with no side named.

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { parseArgs } from "node:util";
import { createAgentSession, ModelRegistry, ModelRuntime, SessionManager } from "@earendil-works/pi-coding-agent";

type Entry = Record<string, any>;

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: { model: { type: "string" }, facts: { type: "string" } },
});
if (!values.model || !positionals.length) {
  console.error("usage: node observer-judge.ts --model <provider>/<id> <replay.json>...");
  process.exit(64);
}

const runtime = await ModelRuntime.create();
const { session: host } = await createAgentSession({ modelRuntime: runtime, sessionManager: SessionManager.inMemory() });
await (host as unknown as { bindExtensions?(bindings: object): Promise<void> }).bindExtensions?.({});
const registry = new ModelRegistry(runtime);
const [provider, ...rest] = values.model.split("/");
const model = registry.find(provider!, rest.join("/"));
if (!model) throw new Error(`no model ${values.model}`);

/** What a timeline says, one line per describe that Steery took, oldest first. */
function said(lines: { at: string; fields: Entry }[]): string[] {
  const out: string[] = [];
  for (const { at, fields } of lines) {
    const time = at.slice(11, 16);
    if (fields.chapter) out.push(`${time} CHAPTER ${fields.chapter}`);
    if (fields.text) out.push(`${time} ${fields.done ? "DONE" : "OPEN"} ${fields.text}`);
    if (fields.outcome) out.push(`${time} OUTCOME ${fields.outcome}`);
    if (fields.next?.chapter) out.push(`${time} CHAPTER ${fields.next.chapter}`);
    if (fields.next?.text) out.push(`${time} OPEN ${fields.next.text}`);
  }
  // A describe sent twice in a row (a retry) counts once.
  return out.filter((line, at) => line.slice(6) !== out[at - 1]?.slice(6));
}

async function ask(system: string, user: string): Promise<any> {
  let why = "";
  for (let attempt = 0; attempt < 3; attempt++) {
    const answer = await registry
      .streamSimple(model!, { systemPrompt: system, messages: [{ role: "user", content: user, timestamp: Date.now() }] }, { maxTokens: 8000 })
      .result();
    const text = (answer.content ?? [])
      .filter((part: Entry) => part.type === "text")
      .map((part: Entry) => part.text)
      .join("");
    why = answer.errorMessage ?? text.slice(0, 200);
    try {
      return JSON.parse(text.slice(text.indexOf("{"), text.lastIndexOf("}") + 1));
    } catch {
      // asked again
    }
  }
  throw new Error(`the judge gave no JSON: ${why}`);
}

const FACTS = `You read a timeline that a person reads on their phone to follow a coding agent's session, written live by the agent. List its key facts: what the work found, decided or produced. Root causes, results, numbers, names, decisions. Skip the steps taken ("read X", "ran Y") and the plans. One fact per item, at most 15 words: split a sentence that holds two facts. At most 20, most important first.

Answer with one JSON object and nothing else: {"facts": ["...", ...]}`;

const MATCH = `You grade a timeline that a person reads on their phone to follow a coding agent's session. You get the key FACTS of the session and a CANDIDATE timeline, written by a model that read the session's transcript.

1. For each fact, say whether the CANDIDATE states it: "yes" (same fact, same exactness), "partial" (vaguer, or half of it), "no".
2. List facts that the CANDIDATE states and the FACTS do not, where the candidate's fact is a finding or result.

Answer with one JSON object and nothing else:
{"facts": [{"fact": "...", "candidate": "yes" | "partial" | "no"}], "extra": ["..."]}`;

const KINDS = `You grade the lines of a coding agent's timeline that a person reads on their phone. Each line below concluded a step of work, or gave a chapter's outcome. Grade each line on its own:

- "result": it says what the work found, decided, measured or produced: a cause, a fact, a number, a state reached.
- "steps": it says what was read, run, edited or tried, without what came of it.
- "noise": it is about tooling trouble, Steery bookkeeping, or nothing the person needs.

Answer with one JSON object and nothing else: {"kinds": ["result" | "steps" | "noise", ...]}, one per line, in order.`;

for (const file of positionals) {
  const replay = JSON.parse(readFileSync(file, "utf8"));
  const reference = said(replay.reference);
  const candidate = said(replay.observer.filter((one: Entry) => one.ok));
  const factsDir = values.facts ?? join(dirname(file), "facts");
  mkdirSync(factsDir, { recursive: true });
  const factsFile = join(factsDir, `${replay.session}.json`);
  if (!existsSync(factsFile)) writeFileSync(factsFile, JSON.stringify(await ask(FACTS, reference.join("\n")), null, 1));
  const listed: string[] = JSON.parse(readFileSync(factsFile, "utf8")).facts ?? [];
  const recall = await ask(
    MATCH,
    `FACTS:\n${listed.map((fact, at) => `${at + 1}. ${fact}`).join("\n")}\n\nCANDIDATE:\n${candidate.join("\n")}`,
  );
  const ended = (lines: string[]) => lines.filter((line) => / (DONE|OUTCOME) /.test(line)).map((line) => line.slice(6));
  const pool = [
    ...ended(reference).map((line) => ({ side: "reference", line })),
    ...ended(candidate).map((line) => ({ side: "candidate", line })),
  ].sort(() => Math.random() - 0.5);
  const kinds = pool.length ? await ask(KINDS, pool.map((one, at) => `${at + 1}. ${one.line}`).join("\n")) : { kinds: [] };
  const count = (side: string, kind: string) =>
    pool.filter((one, at) => one.side === side && kinds.kinds?.[at] === kind).length;
  const facts: Entry[] = recall.facts ?? [];
  const score = facts.reduce((sum, one) => sum + (one.candidate === "yes" ? 1 : one.candidate === "partial" ? 0.5 : 0), 0);
  const grade = {
    session: replay.session,
    observer: replay.model,
    calls: replay.calls,
    cost: replay.cost,
    refused: replay.observer.filter((one: Entry) => !one.ok).length,
    bareIds: replay.observer.filter((one: Entry) => !one.ok && /bare id/.test(one.why ?? "")).length,
    recall: facts.length ? score / facts.length : null,
    facts,
    extra: recall.extra ?? [],
    lines: Object.fromEntries(
      ["reference", "candidate"].map((side) => [
        side,
        { result: count(side, "result"), steps: count(side, "steps"), noise: count(side, "noise") },
      ]),
    ),
    graded: pool.map((one, at) => ({ ...one, kind: kinds.kinds?.[at] })),
  };
  writeFileSync(file.replace(/\.json$/, ".grade.json"), JSON.stringify(grade, null, 1));
  console.log(
    `${replay.session} ${replay.model}: recall ${grade.recall === null ? "-" : (100 * grade.recall).toFixed(0) + "%"} of ${facts.length} facts; candidate lines ${JSON.stringify(grade.lines.candidate)}, reference ${JSON.stringify(grade.lines.reference)}; refused ${grade.refused} (bare ids ${grade.bareIds}); $${replay.cost.toFixed(3)} over ${replay.calls} calls`,
  );
}
host.dispose();
process.exit(0);

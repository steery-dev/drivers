// Steery's observer: a model apart from the session's own reads what the conversation did
// and writes its Steery timeline, its lines and chapters, so the session's model spends no
// turn on them. pi only, and only where the person named a model for it in pi's settings:
// `"steery": {"observer": {"model": "<provider>/<id>"}}`.
//
// What the observer wrote last, and the newest entry it accounts for, is a custom entry on
// the conversation's branch ([`MARK`]): a reload, a `/tree` move or a resume reads the
// timeline from the branch it is on. The mark moves only once Steery took a describe, so a
// failed call is read again, with what came after it, at the next turn's end. Where the
// observer's model keeps failing (a provider refusing the conversation), the observer lets
// go until the next restore, and the session's model keeps its own timeline again.

import type { Api, Context, Model } from "./api.ts";
import { describe, spec, type Spec } from "./describe.ts";
import { observed } from "./observed.ts";

/** The custom entry each describe the observer made leaves on the branch. */
const MARK = "steery-observer";

/** How old a line is before a turn's end asks the observer whether its work moved on. */
const LINE_MS = 5 * 60_000;

/** How long the observer rests after a call that failed, before a turn's end calls it again. */
const REST_MS = 5 * 60_000;

/** The most tokens of one answer: a model that thinks of its own accord spends part of them first. */
const ANSWER_TOKENS = 8192;

/** The most answers of one run: a refused or unfit answer is asked again. */
const ATTEMPTS = 3;

/** How long the conversation's end waits for the observer's last describe. */
const LAST_MS = 5000;

/** How many consecutive runs whose model failed before the session's model keeps its own timeline again. */
const FAILURES = 3;

/** The most concluded lines of the chapter in hand the observer reads back. */
const LINES = 12;

/** The line in hand, as the observer opened it. */
type Line = { text: string; work: string; at: number };

/**
 * What the observer wrote last on this branch ([`MARK`]): the line and chapter in hand, and
 * the lines the chapter concluded so far, which its outcome sums up.
 */
type Mark = { session: string; upTo?: string; line?: Line; chapter?: string; lines?: string[] };

/** What the observer decided: the line to conclude, the one to open, and the chapter's result. */
type Decision = {
  /** `work` only where no line is in hand: the line said is a finished one. */
  conclude?: { text: string; work?: string };
  open?: { text: string; work: string; chapter?: string };
  outcome?: string;
};

/** Why the observer runs: a turn of the agent ended, or all of its run did. */
type Why = "progress" | "end";

/** What the observer needs of the conversation's copy of Steery's extension. */
export type Host = {
  pi: Api;
  /** Steery's MCP entry's address, and the headers naming the conversation. */
  url: string;
  headers(ctx: Context): Record<string, string>;
  /** Steery's skill block, the rules of every word a person reads. */
  skill(): string | undefined;
  /** Whether the conversation open in `ctx` keeps a timeline of its own now. */
  keeps(ctx: Context): boolean;
};

export type Observer = {
  /** The rules the session's own model reads beside Steery's skill while the observer keeps its timeline. */
  note(ctx: Context): string | undefined;
  /** Read the timeline again from the branch open in `ctx`. */
  restore(ctx: Context): void;
  /** A turn of the agent ended. */
  turn(ctx: Context): void;
  /** The agent's run ended. */
  settled(ctx: Context): void;
  /** Let go: what runs is dropped, its last describe waited for a short while. */
  stop(): Promise<void>;
};

const NOTE = `<steery-observer>
Steery's observer keeps this session's timeline. It reads the transcript and sends each line and chapter: \`text\`, \`work\`, \`done\`, \`next\`, \`chapter\` and \`outcome\` of \`sessions_describe\`. Never send those fields yourself. Skip each Steery reminder that asks you to open, conclude or describe a line. Still send \`topic\`, \`workstream\`, \`abstract\`, \`pointers\`, \`wait\` and \`park\` as the skill says, and still raise cards.
</steery-observer>`;

function rules(told: Spec): string {
  return `You are Steery's observer for one coding-agent session. You do not do the session's work. You read what the session did, and you keep its Steery timeline: its lines and chapters, as the skill above says a session keeps them. Every word you write follows the skill's rules for words a person reads.

The transcript gives the person's words (PERSON), the agent's replies (AGENT), the agent's own thinking (THINK), and its tool calls and their results (CALL, RESULT), cut short.

Answer with one JSON object and nothing else:
{"conclude": {"text": "...", "work": "..." or null} or null, "open": {"text": "...", "work": "...", "chapter": "..." or null} or null, "outcome": "..." or null}

- conclude: ends the line in hand. Its text says what came of the line's work: the cause found, the decision made, the number measured, the state reached. Never the steps taken: not "Read X", "Ran Y", "Staged Z", "Checked W". Where no line is in hand, it says work already finished, and names its work.
- open: starts the next line. Its text says the work the agent does now, and what for. Its chapter starts a new chapter, only where the phase of the work changed: 2 to 6 everyday words.
- outcome: the result of the chapter in hand, from all of its lines: what the phase found or produced, never its last step. Only where open.chapter starts a new chapter or all the work is over.
- Trigger "end": the agent stopped and waits for its person. Conclude the line in hand, or say the finished work where no line is in hand. Open nothing.
- Trigger "progress": the agent goes on. Where no line is in hand, open one. Keep the line in hand while its work goes on and nothing came of it yet: answer all null. Conclude it and open the next where its work found or finished something, or where it is older than 10 minutes: then say what is known now.
- Say what the agent found and decided, as its THINK and AGENT words and the results show. A cause that THINK only guesses is a guess: say "likely", or wait for the result.
- Leave out trouble that did not change the work: a command run again, a tool's own errors, the agent's calls to Steery.
- Name a thing that has an address as a mention, \`[label](address)\`, from the links listed. Name nothing by an id, hash or number that a person cannot read.${
    told.works.length ? `\n- work is one of: ${told.works.join(", ")}.` : ""
  }${Object.entries(told.fields)
    .map(([name, said]) => `\n\nSteery holds each ${name} to this:\n${said}`)
    .join("")}`;
}

function isMark(value: unknown): value is Mark {
  return !!value && typeof value === "object" && typeof (value as Mark).session === "string";
}

/** The newest mark on `branch`. */
function markOf(branch: readonly unknown[]): Mark | undefined {
  for (let at = branch.length - 1; at >= 0; at--) {
    const entry = branch[at] as { type?: unknown; customType?: unknown; data?: unknown } | undefined;
    if (entry?.type === "custom" && entry.customType === MARK && isMark(entry.data)) return entry.data;
  }
  return undefined;
}

/** The first JSON object in a model's answer, as a decision, or nothing where it holds none. */
function decided(said: string): Decision | undefined {
  const start = said.indexOf("{");
  const end = said.lastIndexOf("}");
  if (start < 0 || end <= start) return undefined;
  let parsed: unknown;
  try {
    parsed = JSON.parse(said.slice(start, end + 1));
  } catch {
    return undefined;
  }
  if (!parsed || typeof parsed !== "object") return undefined;
  const raw = parsed as Record<string, unknown>;
  const text = (value: unknown) => (typeof value === "string" && value.trim() ? value.trim() : undefined);
  const decision: Decision = {};
  const conclude = raw.conclude as Record<string, unknown> | null | undefined;
  if (conclude && text(conclude.text)) {
    decision.conclude = { text: text(conclude.text)! };
    if (text(conclude.work)) decision.conclude.work = text(conclude.work);
  }
  const open = raw.open as Record<string, unknown> | null | undefined;
  if (open && text(open.text) && text(open.work)) {
    decision.open = { text: text(open.text)!, work: text(open.work)! };
    if (text(open.chapter)) decision.open.chapter = text(open.chapter);
  }
  if (text(raw.outcome)) decision.outcome = text(raw.outcome);
  return decision;
}

/** The describe a decision makes, where it makes one, with the line in hand after it. */
function fieldsOf(
  decision: Decision,
  line: Line | undefined,
): { fields: Record<string, unknown>; line: Line | undefined } | undefined {
  const outcome = decision.outcome ? { outcome: decision.outcome } : {};
  const open = decision.open;
  const opened = open ? { text: open.text, work: open.work, at: Date.now() } : undefined;
  const chapter = open?.chapter ? { chapter: open.chapter } : {};
  const conclude = decision.conclude;
  const next = open ? { next: { text: open.text, work: open.work, ...chapter } } : {};
  if (conclude && line) return { fields: { text: conclude.text, done: true, ...next, ...outcome }, line: opened };
  if (conclude?.work)
    return { fields: { text: conclude.text, work: conclude.work, done: true, ...next, ...outcome }, line: opened };
  if (open) return { fields: { text: open.text, work: open.work, ...chapter, ...outcome }, line: opened };
  if (decision.outcome) return { fields: { ...outcome }, line };
  return undefined;
}

/** The text of a model's answer. */
function answerText(message: { content?: unknown }): string {
  const content = Array.isArray(message.content) ? message.content : [];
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

/** The model named in pi's settings for Steery's observer, where one is named and signed in. */
function modelOf(pi: Api, ctx: Context): Model | undefined {
  let named: unknown;
  try {
    named = (pi.getSettings?.() as { steery?: { observer?: { model?: unknown } } } | undefined)?.steery?.observer
      ?.model;
  } catch {
    return undefined;
  }
  if (typeof named !== "string") return undefined;
  const cut = named.indexOf("/");
  if (cut <= 0 || cut === named.length - 1) return undefined;
  const model = ctx.modelRegistry?.find?.(named.slice(0, cut), named.slice(cut + 1));
  return model && ctx.modelRegistry?.hasConfiguredAuth?.(model) ? model : undefined;
}

export function observer(host: Host): Observer {
  const { pi } = host;
  /** What the observer wrote last on the branch open now. */
  let mark: Mark | undefined;
  /** Bumped at every restore and stop: a run that began before is aborted, and writes nothing after. */
  let epoch = 0;
  let running: Promise<void> | undefined;
  /** Aborts the run under way: a restore or a stop makes what it would say stale. */
  let controller: AbortController | undefined;
  /**
   * Whether the agent's run ended while the observer ran: the end runs next. A turn's end
   * during a run asks nothing more: the next turn's end looks at the line again.
   */
  let ending = false;
  let restingUntil = 0;
  /** Runs in a row whose model failed; at [`FAILURES`] the session's model keeps its own timeline again. */
  let failures = 0;
  /** Letting go: no new run starts, and the end asked for still runs. */
  let closing = false;
  let stopped = false;
  /** The context the harness handed last: where a run asked for during another runs. */
  let latest: Context | undefined;

  /** The observer's model, where the observer keeps the timeline of the conversation open in `ctx` now. */
  const ready = (ctx: Context): Model | undefined => {
    if (stopped || failures >= FAILURES) return undefined;
    try {
      if (!host.keeps(ctx) || !ctx.modelRegistry?.streamSimple) return undefined;
      return modelOf(pi, ctx);
    } catch {
      return undefined;
    }
  };

  /**
   * Ask the model what the timeline says next, and say it to Steery. `began` is the epoch
   * the run began in, `signal` aborts it, and `rest` makes the observer rest after a failure.
   */
  const run = async (
    ctx: Context,
    why: Why,
    model: Model,
    began: number,
    signal: AbortSignal,
    rest: () => void,
  ): Promise<void> => {
    let session: string;
    let branch: readonly unknown[];
    try {
      session = ctx.sessionManager.getSessionId();
      branch = ctx.sessionManager.getBranch?.() ?? [];
    } catch {
      return;
    }
    const was = mark?.session === session ? mark : undefined;
    const seen = observed(branch, was?.upTo);
    if (!seen.text.trim()) return;
    const line = was?.line;
    const headers = host.headers(ctx);
    const told = await spec(host.url, headers);
    const list = (title: string, items: readonly string[] | undefined) =>
      items?.length ? [title, ...items.map((item) => `- ${item}`)] : [];
    const state = [
      `Trigger: "${why}".`,
      ...(seen.asked ? [`The person asked last: ${JSON.stringify(seen.asked)}`] : []),
      `Chapter in hand: ${was?.chapter ? JSON.stringify(was.chapter) : "none"}.`,
      ...list("Lines the chapter in hand concluded:", was?.lines),
      line
        ? `Line in hand: ${JSON.stringify(line.text)} (${line.work}), opened ${Math.round((Date.now() - line.at) / 60_000)} minutes ago.`
        : "Line in hand: none.",
      ...list("Links you may use:", seen.links),
      "",
      "Transcript since the line in hand opened:",
      seen.text,
    ].join("\n");
    const systemPrompt = [host.skill() ?? "", rules(told)].filter(Boolean).join("\n\n");
    // The model's own answers go back whole: a provider reads their usage and signatures.
    const messages: unknown[] = [{ role: "user", content: state, timestamp: Date.now() }];
    for (let attempt = 1; attempt <= ATTEMPTS; attempt++) {
      if (began !== epoch) return;
      let answer: { content?: unknown; stopReason?: string; provider?: string; model?: string; usage?: unknown };
      try {
        answer = await ctx.modelRegistry!.streamSimple!(
          model,
          { systemPrompt, messages },
          {
            maxTokens: ANSWER_TOKENS,
            signal,
            sessionId: `steery-observer:${session}`,
          },
        ).result();
      } catch {
        if (began === epoch) failures++;
        rest();
        return;
      }
      if (began !== epoch) return;
      try {
        pi.appendUsage?.({
          kind: "steery-observer",
          provider: answer.provider,
          model: answer.model,
          usage: answer.usage,
        });
      } catch {
        // The usage goes unsaid, as without the observer.
      }
      if (answer.stopReason === "error" || answer.stopReason === "aborted") {
        // A model that refuses the conversation (a provider's safeguards) refuses it again:
        // after a few, the session's model keeps its own timeline.
        if (answer.stopReason === "error" && began === epoch) failures++;
        rest();
        return;
      }
      failures = 0;
      const last = attempt === ATTEMPTS;
      const again = (reason: string) =>
        messages.push(answer, { role: "user", content: `${reason}\nAnswer again, fixed.`, timestamp: Date.now() });
      // A run's end opens nothing and must conclude the line in hand: asked again for the
      // line's result, and at the last attempt concluded in the line's own words.
      const ends = why === "end" && line !== undefined;
      let decision = decided(answerText(answer));
      if (!decision && !last) {
        again("That answer was not one JSON object of the shape asked.");
        continue;
      }
      if (why === "end" && decision) delete decision.open;
      if (ends && !decision?.conclude) {
        if (!last) {
          again('Trigger "end" concludes the line in hand: give `conclude` with what came of its work.');
          continue;
        }
        decision = { ...decision, conclude: { text: line.text } };
      }
      if (!decision) {
        rest();
        return;
      }
      const made = fieldsOf(decision, line);
      if (!made) return;
      const answered = await describe(host.url, headers, made.fields, signal);
      if (began !== epoch) return;
      if (answered.ok) {
        // A new chapter starts with no lines; a concluded line joins the chapter in hand.
        const lines = decision.open?.chapter
          ? []
          : [...(was?.lines ?? []), ...(decision.conclude ? [decision.conclude.text] : [])].slice(-LINES);
        mark = {
          session,
          upTo: made.line === line ? was?.upTo : seen.last,
          ...(made.line ? { line: made.line } : {}),
          ...((decision.open?.chapter ?? was?.chapter) ? { chapter: decision.open?.chapter ?? was?.chapter } : {}),
          ...(lines.length ? { lines } : {}),
        };
        try {
          pi.appendEntry?.(MARK, mark);
        } catch {
          // The branch keeps the mark before: the next run reads from there again.
        }
        return;
      }
      if (!last) again(`Steery refused that describe: ${answered.why}`);
    }
    rest();
  };

  /** Run the observer, one run at a time. */
  const trigger = (ctx: Context, why: Why) => {
    latest = ctx;
    if (closing) return;
    start(ctx, why);
  };
  const start = (ctx: Context, why: Why) => {
    const model = ready(ctx);
    if (!model) return;
    if (running) {
      ending ||= why === "end";
      return;
    }
    const began = epoch;
    const abort = new AbortController();
    controller = abort;
    const rest = () => {
      if (began === epoch) restingUntil = Date.now() + REST_MS;
    };
    running = run(ctx, why, model, began, abort.signal, rest)
      .catch(rest)
      .finally(() => {
        if (controller === abort) controller = undefined;
        running = undefined;
        const next = ending;
        ending = false;
        if (next && latest) start(latest, "end");
      });
  };

  return {
    note(ctx) {
      return ready(ctx) ? NOTE : undefined;
    },
    restore(ctx) {
      epoch++;
      controller?.abort();
      ending = false;
      restingUntil = 0;
      failures = 0;
      try {
        mark = markOf(ctx.sessionManager.getBranch?.() ?? []);
      } catch {
        mark = undefined;
      }
    },
    turn(ctx) {
      if (Date.now() < restingUntil) return;
      let session: string;
      try {
        session = ctx.sessionManager.getSessionId();
      } catch {
        return;
      }
      const line = mark?.session === session ? mark.line : undefined;
      if (line && Date.now() - line.at < LINE_MS) return;
      trigger(ctx, "progress");
    },
    settled(ctx) {
      trigger(ctx, "end");
    },
    async stop() {
      closing = true;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const late = new Promise<void>((resolve) => (timer = setTimeout(resolve, LAST_MS)));
      const drained = (async () => {
        while (running) await running;
      })();
      await Promise.race([drained, late]);
      clearTimeout(timer);
      stopped = true;
      ending = false;
      epoch++;
      controller?.abort();
    },
  };
}

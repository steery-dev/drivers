// The harness's events, each handed to the part it concerns. The loader maps handlers to
// slots by the order they are registered for each event: keep that order.

import { steerys } from "./api.ts";
import { COMPACT_MARK } from "./compaction.ts";
import { HARNESS, WORDS } from "./config.ts";
import { entriesOf, opened, unanchored } from "./context.ts";
import { REDIAL_MIN_MS } from "./door.ts";
import { DIALOG_KINDS, ENDED_KEPT, reloading, retryOf, waitedOn } from "./kept.ts";
import { unlead } from "./lead.ts";
import { called, closing, commandOf, document, forgotten, signals, startOf } from "./moments.ts";
import { osc7501 } from "./osc7501.ts";
import { spoken } from "./pictures.ts";
import { skilled } from "./skill.ts";
import { enveloped, str } from "./text.ts";
import type { Context, Event } from "./api.ts";
import type { Session } from "./session.ts";

/** How long a call waits for what Steery has to say beside it before going on without it. */
const CALL_MS = 500;

/**
 * How long a call to one of Steery's own tools waits for the runtime to have written it
 * down: which conversation makes it, where the MCP connection names none, and its place
 * among the calls of its message. The runtime answers a moment once it has; a call sent
 * before that is made as nobody's where no connection names it, in the machine's
 * Personal workspace, and may be applied out of its order. Under a busy runtime the answer
 * was measured 1.3–6.5 s late on 2026-10-15.
 */
const STAMP_MS = 15_000;

/** How long a conversation's end waits for its moments to reach the runtime. */
const FLUSH_MS = 500;

/**
 * The custom entry a pi run that settled with its context full ends on: pi's own overflow
 * recovery failed. The machine's witness reads it by this name (`PI_CONTEXT_FULL`).
 */
const CONTEXT_FULL = "steery-context-full";

/**
 * The custom entry written just before a compaction that is not Steery's, saying who made
 * it: `{by: "harness", reason}` where the harness compacted on its own, `{by: "person"}`
 * where it was asked. The driver's reader takes it by this name (`COMPACTION`) for the
 * compaction entry after it.
 */
const COMPACTION = "steery-compaction";

/**
 * The variable naming a file that holds a `compact` ask, exactly as the door carries one,
 * for a turn the runtime starts: the door opens only as its prompt runs, and the ask must be
 * answered before. The answer goes to `compacted.json` beside it (PROTOCOL.md §4.4).
 */
const COMPACT_ASK = "STEERY_COMPACT";

export function hooks(s: Session): void {
  const { pi } = s;
  pi.on("session_start", (event, ctx) => {
    // A pick not met is refused in one line the runtime reads off standard error, and the
    // process ends before anything went in: its turn ends on that refusal.
    const refused = HARNESS === "pi" && event.reason === "startup" ? s.lifecycle.unpicked(ctx) : undefined;
    if (refused) {
      process.stderr.write(`steery-refused: ${refused}\n`);
      process.exit(1);
    }
    const id = ctx.sessionManager.getSessionId();
    if (s.sessionId !== undefined && s.sessionId !== id) {
      s.lifecycle.clearBackground();
      s.compaction.compacted();
    }
    const stood = HARNESS === "pi" && event.reason === "reload" ? reloading().get(id) : undefined;
    reloading().delete(id);
    if (stood) {
      ({
        reminded: s.turns.reminded,
        turning: s.turns.turning,
        began: s.turns.began,
        retrying: s.turns.retrying,
        retry: s.turns.retry,
        continued: s.turns.continued,
        dialog: s.turns.dialog,
        untold: s.turns.untold,
      } = stood);
      s.saying.says.splice(0, s.saying.says.length, ...stood.says);
      s.saying.ours = new Set(stood.ours);
      s.turns.calls.clear();
      for (const call of stood.calls) s.turns.calls.set(call.id, call);
    }
    s.lifecycle.begin(ctx);
    s.observer.restore(ctx);
    s.lifecycle.moved(event, ctx);
    s.door.moment("SessionStart", document(ctx, startOf(event.reason, event.previousSessionFile)));
    // Only the process's first start finds the ask: nothing it starts may inherit it.
    const file = process.env[COMPACT_ASK];
    delete process.env[COMPACT_ASK];
    return file ? s.compaction.compactAsked(ctx, file) : undefined;
  });
  if (HARNESS === "omp") {
    // Words asked for the conversation the session leaves never go into the one it moves
    // to: those not yet handed over are refused `ending`, those handed and not seen taken
    // `no-answer`, and Steery's words of that conversation are forgotten. The door opens
    // again for the conversation the session is now.
    const switched = async (event: Event, ctx: Context, reason: unknown) => {
      const was = s.sessionId;
      s.lifecycle.moved(event, ctx);
      if (was === undefined || was === ctx.sessionManager.getSessionId()) return;
      // Until the door opens again, asks the old door carries are refused `ending`; the
      // refusals go out on it before it closes.
      s.ending = true;
      s.lifecycle.clearBackground();
      s.compaction.compacted();
      s.ops.refuseWaiting();
      s.saying.says.splice(0, s.saying.says.length);
      s.saying.ours = new Set();
      s.turns.turnSays = new Set();
      s.turns.settled.splice(0, s.turns.settled.length);
      s.turns.continued = undefined;
      // The conversation moved to is told what its own answers say.
      s.turns.untold = false;
      const { promise, resolve } = Promise.withResolvers<void>();
      const yieldTimer = setTimeout(resolve, 0);
      yieldTimer.unref?.();
      await promise;
      if (!s.door.wanted) return;
      s.ending = false;
      s.door.cut();
      s.door.backoff = REDIAL_MIN_MS;
      s.door.dial();
      // The conversation moved to starts a fresh context here, as a start does: a fork or a
      // branch names the conversation it came from.
      s.door.moment("SessionStart", document(ctx, startOf(reason, event.previousSessionFile)));
    };
    pi.on("session_switch", (event, ctx) => switched(event, ctx, event.reason));
    pi.on("session_branch", (event, ctx) => switched(event, ctx, "branch"));
  }
  // The person has just sent something: the moment a paragraph reaches the agent. Both
  // harnesses' own notices to their agent arrive as `<system-reminder>` blocks, which the
  // agent reads as the harness speaking; bare text beside the person's turn is read,
  // rightly, as words the person did not write, and a line at the end of the system
  // text is read as nothing much at all.
  pi.on("before_agent_start", async (event, ctx) => {
    s.live = ctx;
    const turn =
      s.turns.preparing !== undefined && s.turns.preparing.prompt === event.prompt
        ? s.turns.preparing
        : (s.turns.preparing = { prompt: event.prompt, answer: s.turns.prepare(event, ctx) });
    const answer = await turn.answer;
    // An answer that did not come in time leaves the session as it was.
    if (s.turns.quietOf(answer)) s.turns.untold = true;
    const line = s.turns.sayOf(answer);
    const note = s.observer.note(ctx);
    const systemPrompt =
      s.turns.skill === undefined || s.turns.untold || s.mcp.bare() || s.lifecycle.led(ctx)
        ? undefined
        : skilled(event.systemPrompt, note ? `${s.turns.skill}\n\n${note}` : s.turns.skill);
    if (!line && systemPrompt === undefined) return undefined;
    return {
      ...(systemPrompt === undefined ? {} : { systemPrompt }),
      ...(line
        ? {
            message: {
              customType: "steery",
              content: enveloped(line),
              display: false,
            },
          }
        : {}),
    };
  });
  pi.on("agent_start", (_event, ctx) => {
    s.live = ctx;
    s.turns.preparing = undefined;
    s.turns.started();
    s.turns.begun();
    s.turns.turning = true;
    s.turns.openRuns++;
    // A run starts only once omp's asked compaction is over, failed or not ([`askedCompaction`]).
    s.compaction.askedCompaction = false;
    s.turns.began ??= Date.now();
    s.feed.noteState();
  });
  // omp's own retries between runs: it goes on by itself, so the conversation is not idle.
  // Each try that failed starts the wait for the next, saying which it was and why; the
  // end comes once one went through, or the harness gave up.
  pi.on("auto_retry_start", (event, ctx) => {
    s.live = ctx;
    s.turns.retrying = true;
    s.turns.retry = retryOf(event);
    s.feed.noteState();
  });
  pi.on("auto_retry_end", (_event, ctx) => {
    s.live = ctx;
    s.turns.retrying = false;
    s.turns.retry = undefined;
    s.feed.noteState();
  });
  // Words the harness took, as they go into the transcript: its queue just changed. A
  // person's message is input; Steery's, once its batch was read as the turn took it, is
  // read again here and nothing more.
  pi.on("message_start", (event, ctx) => {
    s.live = ctx;
    const text = spoken(event.message);
    if (text !== undefined) {
      const one = s.saying.says.find((one) => one.words === text.trim());
      if (one) s.saying.says.splice(s.saying.says.indexOf(one), 1);
      s.turns.writing = one;
      if (!one?.seen) s.saying.heard({ mine: one ? [one] : [], theirs: !one });
    }
    s.feed.noteState();
  });
  // Both harnesses write the person's message into the transcript as its `message_end`
  // handlers return: words not heard sooner ([`deliver`]) are heard here. An answer of the
  // model's says whether the turn stands on an error: one that stopped on an error until
  // a later one gets past it, a stopped request saying nothing either way; and how the
  // turn's last answer stopped, as the turn's `Stop` says it.
  pi.on("message_end", (event, ctx) => {
    s.live = ctx;
    s.turns.taken(spoken(event.message));
    s.compaction.causeWritten = undefined;
    const answer = event.message as { role?: unknown; stopReason?: unknown; errorMessage?: unknown } | null | undefined;
    if (answer && typeof answer === "object" && answer.role === "assistant") {
      s.relay.liveEnd(answer);
      if (answer.stopReason === "error")
        s.turns.failure = typeof answer.errorMessage === "string" ? answer.errorMessage : "";
      else if (answer.stopReason !== "aborted") s.turns.failure = undefined;
      s.turns.stopped = {
        ...(typeof answer.stopReason === "string" ? { stop_reason: answer.stopReason } : {}),
        ...(typeof answer.errorMessage === "string" ? { error_message: answer.errorMessage } : {}),
      };
    }
    s.feed.noteState();
    return undefined;
  });
  // The assistant message as omp writes it, piece by piece (`live` frames).
  pi.on("message_update", (event) => s.relay.wrote(event.message));
  pi.on("turn_start", s.turns.changed);
  pi.on("turn_end", (event, ctx) => {
    s.turns.changed(event, ctx);
    s.observer.turn(ctx);
  });
  // A move along the conversation's tree: the same conversation, from another entry.
  pi.on("session_tree", (event, ctx) => {
    s.turns.changed(event, ctx);
    s.observer.restore(ctx);
  });
  pi.on("tool_execution_start", (event, ctx) => {
    s.live = ctx;
    const id = str(event.toolCallId);
    if (!id) return;
    // Named as a Call names it (PROTOCOL.md §4.1): Steery's own as `mcp__steery__<tool>`.
    const own = steerys(event.toolName);
    const tool = own === undefined ? str(event.toolName) : `mcp__steery__${own}`;
    const parent = str(event.parentToolCallId);
    if (!parent) s.turns.calls.set(id, { id, tool, since: Date.now(), children: [] });
    else s.turns.outer(parent)?.children.push({ id, tool });
    s.feed.sendStateNow();
  });
  // omp's `wait` reports the background jobs it waits on every 500 ms: those still running
  // stand on its call, and leave with it at its end. pi has no `wait`.
  pi.on("tool_execution_update", (event, ctx) => {
    if (event.toolName !== "wait") return;
    const call = s.turns.calls.get(str(event.toolCallId));
    if (!call) return;
    s.live = ctx;
    const partial = event.partialResult;
    const details = partial && typeof partial === "object" && "details" in partial ? partial.details : undefined;
    const reported = details && typeof details === "object" && "jobs" in details ? details.jobs : undefined;
    if (waitedOn(call, Array.isArray(reported) ? reported : [], Date.now())) s.feed.noteState();
  });
  pi.on("tool_execution_end", (event, ctx) => {
    s.live = ctx;
    const id = str(event.toolCallId);
    const parent = str(event.parentToolCallId);
    if (!parent) {
      if (s.turns.calls.delete(id)) {
        s.turns.ended.push({ id, at: Date.now() });
        s.turns.ended.splice(0, s.turns.ended.length - ENDED_KEPT);
      }
    } else {
      const call = s.turns.outer(parent);
      if (call) call.children = call.children.filter((child) => child.id !== id);
    }
    s.feed.sendStateNow();
  });
  // A dialog of the harness's own waits on its person: a local dialog, never a request.
  pi.on("ui_prompt_start", (event, ctx) => {
    s.live = ctx;
    const kind = DIALOG_KINDS.find((one) => one === event.kind) ?? "custom";
    s.turns.dialog = { kind, title: str(event.title), since: Date.now() };
    s.feed.noteState();
  });
  pi.on("ui_prompt_end", (_event, ctx) => {
    s.live = ctx;
    s.turns.dialog = null;
    s.feed.noteState();
  });
  if (HARNESS === "pi") {
    // pi says when the person switches model or thinking. omp tells an extension of neither
    // (v18.16.0), but its `ctx.model` and `getThinkingLevel` read the session's own as they
    // are now, which the door's look reads again every [`LOOK_EVERY_MS`] ([`current`]).
    pi.on("model_select", s.turns.changed);
    pi.on("thinking_level_select", s.turns.changed);
    pi.on("session_compact_failed", (event, ctx) => {
      s.live = ctx;
      s.compaction.compacted();
      // pi's own overflow recovery could not make the context fit — the model refused the
      // prompt as over its limit and compacting it failed, or failed again — so the run
      // ends on that refusal: what it settles on is a context that is full.
      if (event.reason === "overflow" && event.aborted !== true) s.turns.overflowed = true;
      s.feed.noteState();
    });
  }
  if (HARNESS === "omp") {
    pi.on("auto_compaction_start", (event, ctx) => {
      s.live = ctx;
      s.compaction.autoCompaction = typeof event.reason === "string" ? { reason: event.reason } : {};
      s.feed.noteState();
    });
    pi.on("auto_compaction_end", (_event, ctx) => {
      s.live = ctx;
      s.compaction.autoCompaction = undefined;
      s.feed.noteState();
    });
  }
  // pi compacts after a run as well as when its person asks, and takes no words until it is
  // done ([`compacting`]). Steery's own compaction is answered here with its summary and
  // cut, and no model runs ([`compact`]); every other compaction passes untouched, after
  // saying who made it ([`COMPACTION`]). One carrying Steery's marker for an ask that already
  // gave up is cancelled: the harness would summarise it with its model.
  pi.on("session_before_compact", (event, ctx) => {
    s.live = ctx;
    if (HARNESS === "pi") s.compaction.compacting ??= Promise.withResolvers<void>();
    const asked = event.customInstructions;
    const steerys = typeof asked === "string" && asked.startsWith(COMPACT_MARK);
    if (HARNESS === "omp" && !s.compaction.autoCompaction && !steerys) s.compaction.askedCompaction = true;
    s.feed.noteState();
    if (!steerys) {
      const by = s.compaction.compactor(event.reason);
      const cause = by && JSON.stringify(by);
      if (cause && cause !== s.compaction.causeWritten) {
        try {
          pi.appendEntry?.(COMPACTION, by);
          s.compaction.causeWritten = cause;
        } catch {
          // A transcript that cannot be written says only the compaction.
        }
      }
      return undefined;
    }
    const own = s.compaction.ownCompaction;
    if (own?.marker !== asked) return { cancel: true };
    const preparation = event.preparation && typeof event.preparation === "object" ? event.preparation : {};
    const said = "previousSummary" in preparation ? preparation.previousSummary : undefined;
    const latest = entriesOf(event.branchEntries).findLast((entry) => entry.type === "compaction")?.summary;
    const previous = typeof said === "string" ? said : typeof latest === "string" ? latest : "";
    const tokensBefore = "tokensBefore" in preparation ? preparation.tokensBefore : undefined;
    return {
      compaction: {
        summary: previous ? `${previous}\n\n${own.summary}` : own.summary,
        firstKeptEntryId: own.cut,
        tokensBefore: typeof tokensBefore === "number" ? tokensBefore : 0,
        details: { steery: own.id },
      },
    };
  });
  pi.on("session_compact", (event, ctx) => {
    s.live = ctx;
    s.compaction.causeWritten = undefined;
    s.compaction.askedCompaction = false;
    const details = entriesOf([event.compactionEntry])[0]?.details;
    const own = s.compaction.ownCompaction;
    if (own && details && typeof details === "object" && "steery" in details && details.steery === own.id) {
      own.seen = true;
    }
    if (HARNESS === "pi") s.compaction.piCompacted(ctx, event.reason);
    s.feed.noteState();
    // A compacted context lost what Steery said at its start: the runtime owes it again.
    s.door.moment("SessionStart", document(ctx, { reason: "compact" }));
  });
  // Every call of a compacted context, whoever compacted it, opens before its summary
  // ([`opened`]), and no call spends a cache breakpoint on its tools ([`unanchored`]).
  pi.on("context", (event, ctx) => {
    const messages = opened(event.messages, ctx.model);
    return messages && { messages };
  });
  pi.on("before_provider_request", (event) => unanchored(event.payload));
  // The turn is about to end: this copy says how, and the runtime's words, if any, keep it
  // going once.
  if (HARNESS === "omp") {
    // omp's own stop hook, which it offers the main session and never a sub-agent. Once
    // is omp's to count: it runs a reminder as a turn of its own, which prepares like any
    // turn the person starts, so only `stop_hook_active` still knows the turn was already
    // reminded. The turn it runs carries on the one that ended ([`continued`]). omp offers
    // it after a run whose last answer failed too (omp 18.4.12 `AgentSession`).
    pi.on("session_stop", async (event, ctx) => {
      s.live = ctx;
      const last = event.last_assistant_message;
      const how = last && typeof last === "object" && "stopReason" in last ? last.stopReason : undefined;
      const outcome = how === "error" ? "failed" : how === "aborted" ? "interrupted" : "finished";
      if (!WORDS && (outcome !== "finished" || s.lifecycle.led(ctx))) return undefined;
      const reminder = await s.turns.settle(event.stop_hook_active === true, outcome);
      if (!reminder) return undefined;
      s.turns.keptGoing = true;
      s.turns.continued = reminder;
      return { continue: true, additionalContext: reminder };
    });
  } else {
    // pi's own last word before a run settles: a handler may add entries and ask for one
    // more request, which pi makes inside the same run — no new turn the person started,
    // so `reminded` holds until they start one.
    pi.on("agent_before_settle", async (event, ctx) => {
      s.live = ctx;
      const outcome =
        event.outcome === "completed" ? "finished" : event.outcome === "aborted" ? "interrupted" : "failed";
      if (!WORDS && (outcome !== "finished" || s.turns.reminded || s.lifecycle.led(ctx))) return undefined;
      const reminder = await s.turns.settle(s.turns.reminded, outcome);
      if (!reminder) return undefined;
      s.turns.keptGoing = true;
      s.turns.reminded = true;
      return {
        entries: [{ type: "custom_message", customType: "steery", content: reminder, display: false }],
        continue: true,
      };
    });
  }
  // A call the agent makes. Only the agent's own calls are moments: a call made from inside
  // another is said by the door's `calls`. The moment carries the call as the harness gave
  // it — its tool, its id and its input — and the driver's `hook/read` reads what call it is.
  pi.on("tool_call", async (event, ctx) => {
    s.live = ctx;
    const tool = called(event);
    if (typeof event.parentToolCallId === "string" && event.parentToolCallId) return undefined;
    const id = s.door.moment(
      "PreToolUse",
      document(ctx, { tool_name: event.toolName, tool_use_id: event.toolCallId, tool_input: event.input ?? null }),
    );
    // A call to Steery's own tools goes once the runtime wrote it down: the runtime
    // answers this moment only then. Where the MCP connection names no conversation, that
    // word says whose the call is. Everywhere, it says the order: pi sends one message's
    // calls at once, each on its own request, and they reach the runtime in any order; it
    // applies them in the order their words were written, which is the message's, as pi
    // asks this handler about each call in turn before it sends any.
    if (tool !== undefined) {
      await s.door.awaited(id, STAMP_MS);
      return undefined;
    }
    // A shell command a resource's cue names is told, with the call's result, which
    // resource it acts on and who holds it: omp hands a `tool_call` handler's
    // `additionalContext` to the model beside the result; pi delivers the cue in
    // `tool_result` (pi's `tool_call` return shape has no `additionalContext`). Only a
    // shell command waits, and never longer than the bound; anything else goes on at once.
    if (!commandOf(event.input)) return undefined;
    const line = s.turns.sayOf(await s.door.awaited(id, CALL_MS));
    if (!line) return undefined;
    if (HARNESS === "omp") return { additionalContext: enveloped(line) };
    if (typeof event.toolCallId === "string" && event.toolCallId) {
      s.turns.pendingPreCues.set(event.toolCallId, line);
      while (s.turns.pendingPreCues.size > 64) {
        const oldest = s.turns.pendingPreCues.keys().next().value;
        if (oldest === undefined) break;
        s.turns.pendingPreCues.delete(oldest);
      }
    }
    return undefined;
  });
  pi.on("tool_result", async (event, ctx) => {
    s.live = ctx;
    s.feed.noteEntries();
    if (typeof event.parentToolCallId === "string" && event.parentToolCallId) return undefined;
    // The call that came back, by the id the transcript writes it under, and whether it failed.
    const id = s.door.moment(
      "PostToolUse",
      document(ctx, { tool_name: event.toolName, tool_use_id: event.toolCallId, is_error: event.isError === true }),
    );
    const callId = typeof event.toolCallId === "string" ? event.toolCallId : undefined;
    const preLine = callId ? s.turns.pendingPreCues.get(callId) : undefined;
    if (callId && preLine !== undefined) s.turns.pendingPreCues.delete(callId);
    // A sub-agent works as one long turn: deliver `PostToolUse` `Says::Working` cues when
    // this copy is led, and in pi also deliver any stashed `PreToolUse` shell cue while
    // preserving `structuredContent` alongside `content`.
    const postLine = s.lifecycle.led(ctx) ? s.turns.sayOf(await s.door.awaited(id, CALL_MS)) : undefined;
    if (HARNESS === "omp") {
      return postLine ? { additionalContext: enveloped(postLine) } : undefined;
    }
    const cues = [preLine, postLine].filter((cue): cue is string => Boolean(cue));
    if (cues.length === 0) return undefined;
    const content = Array.isArray(event.content) ? [...event.content] : [];
    content.push({ type: "text", text: enveloped(cues.join("\n\n")) });
    return {
      content,
      ...(event.structuredContent !== undefined ? { structuredContent: event.structuredContent } : {}),
    };
  });
  // The turn is over. pi's `agent_end` can be followed by a retry, a compaction or queued
  // words, and `agent_settled` is when none is left. omp's run is over at an `agent_end`
  // that does not go on by itself (`willContinue`: a retry, a continuation, its stop hook's
  // reminder), or that yields while work it started runs on in the background or waits to
  // hand its results back, which wakes the conversation later (omp 18.4.12
  // `awaitingAsyncWork`, which an extension is not told apart from a run going on). One
  // that goes on is still the turn. A one-shot run takes no words past its own turn: what
  // waits is answered.
  pi.on(HARNESS === "pi" ? "agent_settled" : "agent_end", (event, ctx) => {
    s.live = ctx;
    // pi keeps no classification beside the error it recorded: the run's end says, in the
    // conversation's own transcript, that it ended with its context full, for the
    // machine's witness to read beside that error (`witness/failure.rs`, `PI_CONTEXT_FULL`).
    if (s.turns.overflowed) {
      s.turns.overflowed = false;
      try {
        pi.appendEntry?.(CONTEXT_FULL, {});
      } catch {
        // A transcript that cannot be written says only the error it holds.
      }
    }
    s.turns.openRuns = Math.max(0, s.turns.openRuns - 1);
    // The end of a run whose stretch an abort ended already: the next stretch runs.
    if (s.turns.endsOfOver > 0) {
      s.turns.endsOfOver--;
      s.feed.noteState();
      return;
    }
    if (event.willContinue === true) {
      if (s.feed.jobs(ctx) === 0) {
        s.feed.noteState();
        return;
      }
    }
    s.turns.turnOver(ctx);
    s.observer.settled(ctx);
  });
  // Both harnesses wait for this handler before tearing the session down, and pi's RPC
  // mode ends the process straight after: the conversation's end is said before it goes,
  // with how it ends, so the runtime can tell its person closing it from a signal or a run
  // nobody sat at. Its moments go out within a short bound; what does not stays on the
  // process for the next copy's door.
  pi.on("session_shutdown", async (event, ctx) => {
    // pi's `/reload` builds this copy again over the same conversation, which goes on:
    // nothing ended, and the copy built next takes up where it stood and says it started.
    if (HARNESS === "pi" && event.reason === "reload") {
      const id = s.sessionIdOf(ctx);
      const stood = await s.lifecycle.running.stop();
      if (id !== undefined) reloading().set(id, stood);
      return;
    }
    s.ending = true;
    s.lifecycle.clearBackground();
    s.dialogs.cancelAll();
    s.dialogs.restore();
    s.live = ctx;
    if (!s.lifecycle.led(ctx)) osc7501().onExit();
    s.door.stopOsc?.();
    s.door.stopOsc = undefined;
    s.turns.pendingPreCues.clear();
    // The conversation's last entries go before the door closes with it.
    await s.feed.sendEntries().catch(() => {});
    s.feed.unheld = true;
    s.feed.unhold();
    await s.observer.stop();
    await s.lifecycle.release();
    unlead(s.self);
    // pi's own signal handler can reach here inside the dispatch of the signal, before
    // Steery's listener ran ([`signals`]); one turn of the queue lets it. pi's document
    // always says it, `null` for none.
    await Promise.resolve();
    const signal = HARNESS === "pi" ? { signal: signals().by ?? null } : {};
    const id = s.door.moment("SessionEnd", document(ctx, { mode: ctx.mode, reason: closing(event, ctx), ...signal }));
    if (s.door.wanted && !s.door.socket) s.door.dial();
    await s.door.awaited(id, FLUSH_MS);
    s.lifecycle.shut();
    s.live = undefined;
    const closedId = s.sessionIdOf(ctx);
    if (closedId !== undefined) forgotten(closedId);
  });
}

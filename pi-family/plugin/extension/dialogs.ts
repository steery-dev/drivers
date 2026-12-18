// pi: an extension's `ctx.ui` dialogs in a headless run Steery started, asked as cards over
// the door (`PluginFrame::Dialog`) and answered by the person (`RuntimeFrame::Dialog`).

import { randomBytes } from "node:crypto";
import { HARNESS } from "./config.ts";
import { str } from "./text.ts";
import type { Context, DialogOptions, Ui } from "./api.ts";
import type { Dialog } from "./kept.ts";
import type { Session } from "./session.ts";

/** A harness UI dialog prompt relayed over the door (`PluginFrame::Dialog`). */
type DialogPrompt =
  | { kind: "select"; title: string; options: string[] }
  | { kind: "confirm"; title: string; message?: string }
  | { kind: "input"; title: string; placeholder?: string }
  | { kind: "editor"; title: string; prefill?: string };

/** The runtime's answer to a relayed dialog (`RuntimeFrame::Dialog`). */
export type DialogReply =
  | { outcome: "value"; value: string }
  | { outcome: "confirmed"; confirmed: boolean }
  | { outcome: "cancelled"; why?: string };

type PendingDialog = {
  id: string;
  kind: Dialog["kind"];
  title: string;
  since: number;
  prompt: DialogPrompt;
  timeoutMs: number | undefined;
  settle: (reply: DialogReply) => void;
  cancel: () => void;
};

/** How long a dialog waits for a connecting door's welcome before falling back. */
const DIALOG_WELCOME_WAIT_MS = 2_000;

/** Generate an RFC 9562 UUIDv7 so the runtime can use the dialog id directly as its card id. */
function uuidv7(): string {
  const bytes = randomBytes(16);
  const ms = BigInt(Date.now());
  bytes[0] = Number((ms >> 40n) & 0xffn);
  bytes[1] = Number((ms >> 32n) & 0xffn);
  bytes[2] = Number((ms >> 24n) & 0xffn);
  bytes[3] = Number((ms >> 16n) & 0xffn);
  bytes[4] = Number((ms >> 8n) & 0xffn);
  bytes[5] = Number(ms & 0xffn);
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** The dialog prompt frame, sent again with the same id on a door that welcomes after a drop. */
const dialogFrame = (one: { id: string; prompt: DialogPrompt; timeoutMs: number | undefined }) => ({
  t: "dialog",
  id: one.id,
  prompt: one.prompt,
  ...(one.timeoutMs !== undefined ? { timeout_ms: one.timeoutMs } : {}),
});

export type Dialogs = {
  /** The runtime welcomed this door with `dialog: true`: it relays extension UI dialogs as cards. */
  takes: boolean;
  /** The door was welcomed: wake the waiting dialogs, and ask again the ones still open. */
  readonly welcomed: (accepts: unknown) => void;
  /** The runtime answered the dialog asked under `id`. */
  readonly answered: (id: unknown, reply: unknown) => void;
  /** Wrap `ctx.ui`'s dialog methods where Steery started this headless run. */
  readonly attach: (ctx: Context) => void;
  /** Give `ctx.ui` its own methods back, and wake whatever waits for a welcome. */
  readonly restore: () => void;
  /** Cancel every open dialog with the runtime, each answered its default. */
  readonly cancelAll: () => void;
};

export function dialogs(s: Session): Dialogs {
  /** Waiters notified when the door welcomes or this copy lets go. */
  const welcomeWaiters = new Set<() => void>();
  /** Extension UI dialogs currently waiting for a card answer over the door. */
  const pending = new Map<string, PendingDialog>();
  /** Wrapped `ctx.ui` target and its original methods, restored on stop/shutdown. */
  let wrappedUi:
    { target: Ui; select: Ui["select"]; confirm: Ui["confirm"]; input: Ui["input"]; editor: Ui["editor"] } | undefined;

  const restoreUi = () => {
    if (!wrappedUi) return;
    const { target, select, confirm, input, editor } = wrappedUi;
    target.select = select;
    target.confirm = confirm;
    target.input = input;
    target.editor = editor;
    wrappedUi = undefined;
  };

  const notifyWelcomeWaiters = () => {
    for (const wake of [...welcomeWaiters]) wake();
    welcomeWaiters.clear();
  };

  const syncPendingDialogState = () => {
    const active = pending.values().next().value;
    s.turns.dialog = active ? { kind: active.kind, title: active.title, since: active.since } : null;
    s.feed.noteState();
  };

  const waitForDialogCapability = async (signal?: AbortSignal): Promise<boolean> => {
    if (s.door.welcomed) return self.takes;
    if (!s.door.wanted || s.door.unheard || s.ending || signal?.aborted) return false;
    return await new Promise<boolean>((resolve) => {
      let done = false;
      const finish = (ok: boolean) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        welcomeWaiters.delete(onWake);
        resolve(ok);
      };
      const onWake = () => finish(s.door.welcomed && self.takes);
      const onAbort = () => finish(false);
      const timer = setTimeout(() => finish(s.door.welcomed && self.takes), DIALOG_WELCOME_WAIT_MS);
      timer.unref?.();
      welcomeWaiters.add(onWake);
      signal?.addEventListener("abort", onAbort, { once: true });
    });
  };

  /** A Steery-started headless pi run: the only one whose dialogs go over the door. */
  const relays = (ctx: Context) => HARNESS === "pi" && ctx.mode === "rpc" && !!process.env.STEERY_STARTED?.trim();

  /**
   * Relay a headless Steery-started pi extension dialog (`select`, `confirm`, `input`, `editor`)
   * over the plugin door so Steery shows a card and returns the person's answer.
   */
  const relayDialog = async <T>(
    ctx: Context,
    kind: Dialog["kind"],
    prompt: DialogPrompt,
    defaultValue: T,
    opts: DialogOptions | undefined,
    parseReply: (reply: DialogReply) => T,
    fallback: () => Promise<T>,
  ): Promise<T> => {
    if (!relays(ctx)) return fallback();
    if (s.ending || opts?.signal?.aborted) return defaultValue;
    if (!(await waitForDialogCapability(opts?.signal))) {
      if (s.ending || opts?.signal?.aborted) return defaultValue;
      return fallback();
    }
    if (s.ending || opts?.signal?.aborted) return defaultValue;

    const id = uuidv7();
    const timeoutMs =
      typeof opts?.timeout === "number" && Number.isFinite(opts.timeout) && opts.timeout > 0
        ? Math.floor(opts.timeout)
        : undefined;
    const since = Date.now();

    return await new Promise<T>((resolve) => {
      let finished = false;
      let timer: NodeJS.Timeout | undefined;
      const cleanup = () => {
        if (timer) clearTimeout(timer);
        opts?.signal?.removeEventListener("abort", onAbort);
        pending.delete(id);
        syncPendingDialogState();
      };
      const finish = (value: T) => {
        if (finished) return;
        finished = true;
        cleanup();
        resolve(value);
      };
      const onAbort = () => {
        s.door.send({ t: "dialog_cancel", id });
        finish(defaultValue);
      };
      opts?.signal?.addEventListener("abort", onAbort, { once: true });
      if (timeoutMs !== undefined) {
        timer = setTimeout(() => {
          s.door.send({ t: "dialog_cancel", id });
          finish(defaultValue);
        }, timeoutMs);
        timer.unref?.();
      }
      pending.set(id, {
        id,
        kind,
        title: prompt.title,
        since,
        prompt,
        timeoutMs,
        settle: (reply) => finish(parseReply(reply)),
        cancel: () => finish(defaultValue),
      });
      syncPendingDialogState();
      s.door.send(dialogFrame({ id, prompt, timeoutMs }));
    });
  };

  const valueOf = (reply: DialogReply) =>
    reply.outcome === "value" && typeof reply.value === "string" ? reply.value : undefined;

  const self: Dialogs = {
    takes: false,
    welcomed: (accepts) => {
      self.takes = accepts === true;
      notifyWelcomeWaiters();
      if (self.takes) for (const one of pending.values()) s.door.send(dialogFrame(one));
    },
    answered: (id, reply) => {
      if (typeof id !== "string" || !reply || typeof reply !== "object") return;
      pending.get(id)?.settle(reply as DialogReply);
    },
    /**
     * Wrap pi's shared `ctx.ui` dialog methods when Steery launched this process in headless RPC
     * mode (`STEERY_STARTED` set). Non-RPC and non-Steery runs pass straight through untouched.
     */
    attach: (ctx) => {
      if (!relays(ctx)) return;
      let ui: Ui | undefined;
      try {
        ui = ctx.ui;
      } catch {
        return;
      }
      if (!ui || typeof ui !== "object") return;
      if (wrappedUi?.target === ui) return;
      restoreUi();
      const origSelect = ui.select?.bind(ui);
      const origConfirm = ui.confirm?.bind(ui);
      const origInput = ui.input?.bind(ui);
      const origEditor = ui.editor?.bind(ui);
      wrappedUi = { target: ui, select: ui.select, confirm: ui.confirm, input: ui.input, editor: ui.editor };
      ui.select = (title, options, opts) =>
        relayDialog(
          ctx,
          "select",
          { kind: "select", title: str(title), options: Array.isArray(options) ? options.map((opt) => str(opt)) : [] },
          undefined,
          opts,
          valueOf,
          () => (origSelect ? origSelect(title, options, opts) : Promise.resolve(undefined)),
        );
      ui.confirm = (title, message, opts) =>
        relayDialog(
          ctx,
          "confirm",
          { kind: "confirm", title: str(title), ...(typeof message === "string" && message ? { message } : {}) },
          false,
          opts,
          (reply) => (reply.outcome === "confirmed" && typeof reply.confirmed === "boolean" ? reply.confirmed : false),
          () => (origConfirm ? origConfirm(title, message, opts) : Promise.resolve(false)),
        );
      ui.input = (title, placeholder, opts) =>
        relayDialog(
          ctx,
          "input",
          {
            kind: "input",
            title: str(title),
            ...(typeof placeholder === "string" && placeholder ? { placeholder } : {}),
          },
          undefined,
          opts,
          valueOf,
          () => (origInput ? origInput(title, placeholder, opts) : Promise.resolve(undefined)),
        );
      ui.editor = (title, prefill) =>
        relayDialog(
          ctx,
          "editor",
          { kind: "editor", title: str(title), ...(typeof prefill === "string" ? { prefill } : {}) },
          undefined,
          undefined,
          valueOf,
          () => (origEditor ? origEditor(title, prefill) : Promise.resolve(undefined)),
        );
    },
    restore: () => {
      restoreUi();
      notifyWelcomeWaiters();
    },
    cancelAll: () => {
      for (const one of [...pending.values()]) {
        s.door.send({ t: "dialog_cancel", id: one.id });
        one.cancel();
      }
      pending.clear();
    },
  };
  return self;
}

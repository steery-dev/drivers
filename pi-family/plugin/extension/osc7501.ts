// OSC 7501 Program Status Protocol (rev 0.4): a tap on this process's stdout that reads
// what the programs it runs say of themselves.

type ProgramStatusState = "idle" | "working" | "done" | "blocked" | "error";
type ProgramStatusKind = "permission" | "question" | "auth";
type ProgramStatus = {
  id?: string;
  state: ProgramStatusState;
  kind?: ProgramStatusKind;
  progress?: number;
  app?: string;
  title?: string;
  msg?: string;
  since: number;
  updated_at: number;
};

type Osc7501Report = {
  state: ProgramStatusState | "clear";
  id?: string;
  kind?: ProgramStatusKind;
  progress?: number;
  app?: string;
  title?: string;
  msg?: string;
};

const OSC7501_MAX_SEQ = 4096;
const OSC7501_MAX_BODY = OSC7501_MAX_SEQ - 9;
const OSC7501_MAX_RECORDS = 256;
const OSC7501_SEG_RE = /^[A-Za-z0-9_.+-]{1,32}$/;
const OSC7501_B64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const OSC7501_CTRL_RE = /[\u0000-\u001f\u007f-\u009f]/;
const OSC7501_UTF8 = new TextDecoder("utf-8", { fatal: true });

function osc7501ValidId(id: string): boolean {
  if (!id || id.length > 128) return false;
  const parts = id.split("/");
  if (parts.length > 8) return false;
  return parts.every((seg) => OSC7501_SEG_RE.test(seg));
}

function osc7501DecodeText(encoded: string, maxEncoded: number, maxDecoded: number): string | undefined {
  if (encoded.length > maxEncoded) return undefined;
  if (encoded.length === 0) return "";
  if (!OSC7501_B64_RE.test(encoded)) return undefined;
  const padMatch = /=*$/.exec(encoded);
  const pad = padMatch ? padMatch[0].length : 0;
  if (pad > 2 || (pad > 0 && encoded.length % 4 !== 0)) return undefined;
  const trimmed = pad > 0 ? encoded.slice(0, encoded.length - pad) : encoded;
  const rem = trimmed.length % 4;
  if (rem === 1) return undefined;
  const b64Idx = (ch: string): number => {
    const c = ch.charCodeAt(0);
    if (c >= 65 && c <= 90) return c - 65;
    if (c >= 97 && c <= 122) return c - 71;
    if (c >= 48 && c <= 57) return c + 4;
    return c === 43 ? 62 : 63;
  };
  // Reject non-zero trailing pad bits per strict standard base64.
  if (rem === 2 && (b64Idx(trimmed[trimmed.length - 1]) & 0x0f) !== 0) return undefined;
  if (rem === 3 && (b64Idx(trimmed[trimmed.length - 1]) & 0x03) !== 0) return undefined;
  const padded = rem === 0 ? trimmed : trimmed + "=".repeat(4 - rem);
  const bytes = Buffer.from(padded, "base64");
  if (bytes.length > maxDecoded) return undefined;
  let text: string;
  try {
    text = OSC7501_UTF8.decode(bytes);
  } catch {
    return undefined;
  }
  if (OSC7501_CTRL_RE.test(text)) return undefined;
  return text;
}

function parseOsc7501Body(body: string): Osc7501Report | undefined {
  if (!body || body.length > OSC7501_MAX_BODY || body.startsWith("?")) return undefined;
  let state: ProgramStatusState | "clear" | undefined;
  let id: string | undefined;
  let kind: ProgramStatusKind | undefined;
  let progress: number | undefined;
  let app: string | undefined;
  let title: string | undefined;
  let msg: string | undefined;
  for (const part of body.split(":")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const key = part.slice(0, eq);
    const val = part.slice(eq + 1);
    if (key.length > 16) return undefined;
    switch (key) {
      case "state":
        if (val === "idle" || val === "working" || val === "done" || val === "blocked" || val === "error" || val === "clear") {
          state = val;
        } else {
          return undefined;
        }
        break;
      case "id":
        if (!osc7501ValidId(val)) return undefined;
        id = val;
        break;
      case "kind":
        kind = val === "permission" || val === "question" || val === "auth" ? val : undefined;
        break;
      case "progress":
        if (/^\d{1,3}$/.test(val)) {
          const n = Number(val);
          progress = n <= 100 ? n : undefined;
        } else {
          progress = undefined;
        }
        break;
      case "app":
        if (val.length > 32) return undefined;
        app = OSC7501_SEG_RE.test(val) ? val : undefined;
        break;
      case "title": {
        const decoded = osc7501DecodeText(val, 256, 192);
        if (decoded === undefined) return undefined;
        title = decoded;
        break;
      }
      case "msg": {
        const decoded = osc7501DecodeText(val, 2732, 2048);
        if (decoded === undefined) return undefined;
        msg = decoded;
        break;
      }
      default:
        break;
    }
  }
  if (!state) return undefined;
  if (state !== "blocked") kind = undefined;
  if (state !== "working" && state !== "blocked") progress = undefined;
  return { state, id, kind, progress, app, title, msg };
}

type Osc7501Bus = {
  snapshot(): ProgramStatus[];
  activeChildCount(): number;
  onExit(): void;
  subscribe(listener: () => void): () => void;
};

/**
 * Process-global passive OSC 7501 rev 0.4 stdout tap. Wraps `process.stdout.write` once per
 * process (surviving `/reload`), forwards every byte synchronously untouched, and maintains
 * the bounded 256-entry LRU Program Status record table.
 */
export function osc7501(): Osc7501Bus {
  const shared = globalThis as unknown as Record<symbol, Osc7501Bus | undefined>;
  const key = Symbol.for("steery.osc7501");
  const existing = shared[key];
  if (existing) return existing;

  const records = new Map<string, ProgramStatus>();
  const listeners = new Set<() => void>();
  const notify = () => {
    for (const listener of listeners) {
      try {
        listener();
      } catch {
        // Never let a listener disrupt stdout.
      }
    }
  };

  const inheritedApp = (id: string | undefined): string | undefined => {
    let cur = id;
    while (cur !== undefined) {
      const slash = cur.lastIndexOf("/");
      cur = slash >= 0 ? cur.slice(0, slash) : undefined;
      const ancestor = records.get(cur ?? "");
      if (ancestor?.app) return ancestor.app;
      if (cur === undefined) break;
    }
    return undefined;
  };

  const sameStatus = (a: ProgramStatus, b: ProgramStatus): boolean =>
    a.id === b.id &&
    a.state === b.state &&
    a.kind === b.kind &&
    a.progress === b.progress &&
    a.app === b.app &&
    a.title === b.title &&
    a.msg === b.msg;

  const applyReport = (report: Osc7501Report, now: number): boolean => {
    if (report.state === "clear") {
      if (report.id === undefined) {
        if (records.size === 0) return false;
        records.clear();
        return true;
      }
      const prefix = `${report.id}/`;
      let removed = false;
      for (const k of [...records.keys()]) {
        if (k === report.id || k.startsWith(prefix)) {
          records.delete(k);
          removed = true;
        }
      }
      return removed;
    }
    const idKey = report.id ?? "";
    const prev = records.get(idKey);
    const app = report.app ?? prev?.app ?? inheritedApp(report.id);
    const since =
      prev && (prev.state === "working" || prev.state === "blocked") && (report.state === "working" || report.state === "blocked")
        ? prev.since
        : now;
    if (!prev && records.size >= OSC7501_MAX_RECORDS) {
      let evictKey: string | undefined;
      let evictAt = Number.POSITIVE_INFINITY;
      for (const [k, rec] of records) {
        if (rec.updated_at < evictAt) {
          evictAt = rec.updated_at;
          evictKey = k;
        }
      }
      if (evictKey !== undefined) records.delete(evictKey);
    }
    const next: ProgramStatus = {
      ...(report.id !== undefined ? { id: report.id } : {}),
      state: report.state,
      ...(report.kind !== undefined ? { kind: report.kind } : {}),
      ...(report.progress !== undefined ? { progress: report.progress } : {}),
      ...(app !== undefined ? { app } : {}),
      ...(report.title !== undefined ? { title: report.title } : {}),
      ...(report.msg !== undefined ? { msg: report.msg } : {}),
      since,
      updated_at: now,
    };
    const changed = !prev || !sameStatus(prev, next);
    records.set(idKey, next);
    return changed;
  };

  const onPrompt = (): boolean => {
    let removed = false;
    for (const [k, rec] of [...records.entries()]) {
      if (rec.state === "working" || rec.state === "blocked") {
        records.delete(k);
        removed = true;
      }
    }
    return removed;
  };

  const onReset = (): boolean => {
    if (records.size === 0) return false;
    records.clear();
    return true;
  };

  const onExit = (): void => {
    let removed = false;
    for (const [k, rec] of [...records.entries()]) {
      if (rec.state === "working" || rec.state === "blocked" || rec.state === "idle") {
        records.delete(k);
        removed = true;
      }
    }
    if (removed) notify();
  };

  // Streaming byte-level scanner (handles escape sequences split across writes).
  let mode: "normal" | "esc" | "osc" | "oscEsc" = "normal";
  let oscBuf = "";
  let oscOverflow = false;

  const finishOsc = (): boolean => {
    if (oscOverflow) return false;
    if (oscBuf.startsWith("7501;")) {
      const report = parseOsc7501Body(oscBuf.slice(5));
      return report ? applyReport(report, Date.now()) : false;
    }
    if (oscBuf === "133;A" || oscBuf.startsWith("133;A;")) {
      return onPrompt();
    }
    return false;
  };

  const feedText = (text: string): void => {
    if (mode === "normal" && !text.includes("\x1b")) return;
    let changed = false;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (mode === "normal") {
        if (ch === "\x1b") mode = "esc";
      } else if (mode === "esc") {
        if (ch === "]") {
          mode = "osc";
          oscBuf = "";
          oscOverflow = false;
        } else if (ch === "c") {
          mode = "normal";
          if (onReset()) changed = true;
        } else if (ch === "\x1b") {
          mode = "esc";
        } else {
          mode = "normal";
        }
      } else if (mode === "osc") {
        if (ch === "\x07") {
          mode = "normal";
          if (finishOsc()) changed = true;
        } else if (ch === "\x1b") {
          mode = "oscEsc";
        } else if (!oscOverflow) {
          if (oscBuf.length < OSC7501_MAX_SEQ) oscBuf += ch;
          else oscOverflow = true;
        }
      } else {
        // oscEsc
        if (ch === "\\") {
          mode = "normal";
          if (finishOsc()) changed = true;
        } else if (ch === "]") {
          mode = "osc";
          oscBuf = "";
          oscOverflow = false;
        } else if (ch === "c") {
          mode = "normal";
          if (onReset()) changed = true;
        } else if (ch === "\x1b") {
          mode = "esc";
        } else {
          mode = "normal";
        }
      }
    }
    if (changed) notify();
  };

  try {
    const stdout = process.stdout;
    const origWrite = stdout.write.bind(stdout);
    const wrapped: typeof stdout.write = function (
      chunk: Uint8Array | string,
      encodingOrCb?: BufferEncoding | ((err?: Error | null) => void),
      cb?: (err?: Error | null) => void,
    ): boolean {
      try {
        if (typeof chunk === "string") {
          feedText(chunk);
        } else if (chunk instanceof Uint8Array) {
          feedText(Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength).toString("utf8"));
        }
      } catch {
        // Never disrupt stdout writes.
      }
      if (typeof encodingOrCb === "function") return origWrite(chunk, encodingOrCb);
      if (encodingOrCb !== undefined) return origWrite(chunk, encodingOrCb, cb);
      return origWrite(chunk);
    };
    stdout.write = wrapped;
  } catch {
    // Non-writable stdout: bus still works with empty store.
  }

  const bus: Osc7501Bus = {
    snapshot() {
      const list = [...records.values()];
      list.sort((a, b) => (a.id ?? "").localeCompare(b.id ?? ""));
      return list;
    },
    activeChildCount() {
      let count = 0;
      for (const rec of records.values()) {
        if (rec.id !== undefined && (rec.state === "working" || rec.state === "blocked")) count++;
      }
      return count;
    },
    onExit,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
  shared[key] = bus;
  return bus;
}


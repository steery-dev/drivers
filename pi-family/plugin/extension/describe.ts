// Steery's `sessions_describe`, called over Steery's MCP entry with the headers that name
// the conversation, as the session's own model would call it: how the observer writes.

/** How long one call to Steery's MCP entry may take. */
const CALL_MS = 30_000;

/** What Steery answered a describe: done, or refused with its words. */
export type Described = { ok: true } | { ok: false; why: string };

/** One JSON-RPC answer of Steery's MCP entry, which answers as JSON or as one server-sent event. */
function answerOf(body: string): Record<string, unknown> | undefined {
  const data = body.trimStart().startsWith("{")
    ? body
    : body
        .split("\n")
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).trim())
        .join("");
  try {
    const parsed: unknown = JSON.parse(data);
    return parsed && typeof parsed === "object" ? (parsed as Record<string, unknown>) : undefined;
  } catch {
    return undefined;
  }
}

/** One JSON-RPC call to Steery's MCP entry: its `result`, or why there is none. */
async function call(
  url: string,
  headers: Record<string, string>,
  method: string,
  params: Record<string, unknown>,
  signal: AbortSignal | undefined,
): Promise<{ result: Record<string, unknown> } | { why: string }> {
  let response: Response;
  try {
    response = await fetch(url, {
      method: "POST",
      headers: { ...headers, "content-type": "application/json", accept: "application/json, text/event-stream" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      signal: AbortSignal.any([AbortSignal.timeout(CALL_MS), ...(signal ? [signal] : [])]),
    });
  } catch (error) {
    return { why: String(error) };
  }
  const body = await response.text().catch(() => "");
  if (!response.ok) return { why: `HTTP ${response.status}: ${body.slice(0, 500)}` };
  const answer = answerOf(body);
  const result = answer?.result;
  if (result && typeof result === "object") return { result: result as Record<string, unknown> };
  const error = answer?.error as { message?: unknown } | undefined;
  return { why: typeof error?.message === "string" ? error.message : body.slice(0, 500) };
}

/** Say `fields` of the conversation `headers` name. */
export async function describe(
  url: string,
  headers: Record<string, string>,
  fields: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<Described> {
  const called = await call(url, headers, "tools/call", { name: "sessions_describe", arguments: fields }, signal);
  if ("why" in called) return { ok: false, why: called.why };
  if (called.result.isError !== true) return { ok: true };
  const content = Array.isArray(called.result.content) ? called.result.content : [];
  const said = content
    .flatMap((part: unknown) =>
      part && typeof part === "object" && "text" in part && typeof part.text === "string" ? [part.text] : [],
    )
    .join("\n");
  return { ok: false, why: said || "refused" };
}

/** What Steery says of `sessions_describe`'s fields: the kinds of work, and each field the observer writes. */
export type Spec = {
  works: string[];
  /** Steery's own description of `text`, `chapter` and `outcome`: the rules each one is held to. */
  fields: Record<string, string>;
};

const WRITTEN = ["text", "chapter", "outcome"];

/** `sessions_describe`'s schema, as Steery's MCP entry lists it: asked once per URL, empty where the entry fails. */
const specs = new Map<string, Promise<Spec>>();

export function spec(url: string, headers: Record<string, string>): Promise<Spec> {
  let known = specs.get(url);
  if (!known) {
    known = call(url, headers, "tools/list", {}, undefined).then((called) => {
      if ("why" in called) {
        specs.delete(url);
        return { works: [], fields: {} };
      }
      const tools = Array.isArray(called.result.tools) ? called.result.tools : [];
      const tool = tools.find((one: { name?: unknown }) => one?.name === "sessions_describe") as
        | { inputSchema?: { properties?: Record<string, { enum?: unknown; description?: unknown } | undefined> } }
        | undefined;
      const properties = tool?.inputSchema?.properties ?? {};
      const listed = properties.work?.enum;
      const fields: Record<string, string> = {};
      for (const name of WRITTEN) {
        const said = properties[name]?.description;
        if (typeof said === "string" && said.trim()) fields[name] = said.trim();
      }
      return {
        works: Array.isArray(listed) ? listed.filter((one): one is string => typeof one === "string") : [],
        fields,
      };
    });
    specs.set(url, known);
  }
  return known;
}

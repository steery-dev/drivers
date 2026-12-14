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

/**
 * The kinds of work a line names, as Steery's MCP entry lists them in `sessions_describe`'s
 * schema: asked once per URL, none where the entry does not say them.
 */
const kinds = new Map<string, Promise<string[]>>();

export function works(url: string, headers: Record<string, string>): Promise<string[]> {
  let known = kinds.get(url);
  if (!known) {
    known = call(url, headers, "tools/list", {}, undefined).then((called) => {
      if ("why" in called) {
        kinds.delete(url);
        return [];
      }
      const tools = Array.isArray(called.result.tools) ? called.result.tools : [];
      const tool = tools.find((one: { name?: unknown }) => one?.name === "sessions_describe") as
        { inputSchema?: { properties?: { work?: { enum?: unknown } } } } | undefined;
      const listed = tool?.inputSchema?.properties?.work?.enum;
      return Array.isArray(listed) ? listed.filter((one): one is string => typeof one === "string") : [];
    });
    kinds.set(url, known);
  }
  return known;
}

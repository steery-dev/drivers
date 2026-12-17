// Whether a model can run a turn: found in the harness's catalog and signed in.

import type { Context, Model } from "./api.ts";
import { HARNESS } from "./config.ts";

/**
 * How long a pick waits for the harness to read its model files again ([`reread`]): with
 * the rest of the pick, under the ten seconds the runtime waits for its answer.
 */
const REREAD_MS = 5000;

/** Why the harness would not take words or a pick: its refusal word, and the line it gives. */
export type Unready = { word: "model-missing" | "signed-out"; error: string };

/** What a `signed-out` line tells its person to do, as the driver's own sign-in says it. */
export function signIn(provider: string): string {
  const how =
    HARNESS === "pi"
      ? "run `pi auth login <provider>` in a terminal, or `pi` and type /login"
      : "run `omp login` in a terminal";
  return `sign ${HARNESS} in to ${provider} on this machine: ${how}`;
}

/**
 * Why the harness would refuse to start a turn from words given now, or nothing where it
 * would start one or cannot be asked. Each asks this itself before it starts one — a
 * model, and credentials its provider can find — and drops the words where either is
 * missing: pi after its `input` event, out of sight of whoever handed them over (pi 1.0.0
 * `AgentSession.prompt`), omp by throwing from the call that handed them, before it takes
 * them (omp 18.4.12 `AgentSession.prompt`). No model is `model-missing`; a model whose
 * provider has no credentials is `signed-out`.
 */
export async function unstartable(ctx: Context): Promise<Unready | undefined> {
  let model: Model | undefined;
  let registry: Context["modelRegistry"];
  try {
    model = ctx.model;
    registry = ctx.modelRegistry;
  } catch {
    return undefined;
  }
  if (!model) return { word: "model-missing", error: `${HARNESS} has no model selected` };
  if (!registry?.hasConfiguredAuth) return undefined;
  const signedOut = (why: string): Unready => ({
    word: "signed-out",
    error: `${HARNESS} has no credentials for ${model.provider}/${model.id}: ${why}; ${signIn(model.provider)}`,
  });
  try {
    if (registry.hasConfiguredAuth(model)) return undefined;
    // pi's getApiKeyAndHeaders returns { ok: true } with no apiKey for unauthenticated
    // built-in providers where compatibility authHeader is false; getProviderAuth matches
    // AgentSession._validateModelAndAuth and returns undefined when credentials are missing.
    if (registry.getProviderAuth) {
      const auth = await registry.getProviderAuth(model.provider);
      return auth ? undefined : signedOut(`No API key found for ${model.provider}`);
    }
    if (!registry.getApiKeyAndHeaders) return undefined;
    const auth = await registry.getApiKeyAndHeaders(model);
    return auth.ok ? undefined : signedOut(auth.error ?? "none found");
  } catch (error) {
    return signedOut(String(error));
  }
}

/**
 * Why the harness threw before it took words handed to it: asked again the way it asks
 * ([`unstartable`]), else `model-missing` with its own line.
 */
export async function unstarted(ctx: Context, error: unknown): Promise<Unready> {
  return (await unstartable(ctx)) ?? { word: "model-missing", error: String(error) };
}

/**
 * Have the harness read its model files again in place, as its own `/model` does when it
 * opens ([`Context`]'s `modelRegistry.refresh`), for [`REREAD_MS`] at most: whether it
 * could be asked. A read that fails, or runs past the bound, leaves the catalog as far as
 * it got, and the lookup after it says what it holds. Never throws.
 */
export async function reread(ctx: Context): Promise<boolean> {
  const registry = ctx.modelRegistry;
  if (!registry?.refresh) return false;
  const { promise: late, resolve } = Promise.withResolvers<void>();
  const timer = setTimeout(resolve, REREAD_MS);
  timer.unref?.();
  try {
    const read = HARNESS === "pi" ? registry.refresh({ signal: AbortSignal.timeout(REREAD_MS) }) : registry.refresh();
    await Promise.race([Promise.resolve(read).catch(() => undefined), late]);
  } catch {
    // It threw as it was asked: the catalog is as it was.
  } finally {
    clearTimeout(timer);
  }
  return true;
}

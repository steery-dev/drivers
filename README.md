# Steery Drivers

[![Protocol](https://img.shields.io/badge/protocol-v20-2563eb?style=flat-square)](https://github.com/steery-dev/sdk)
[![Drivers](https://img.shields.io/badge/drivers-7-0f766e?style=flat-square)](#supported-drivers)
[![Rust](https://img.shields.io/badge/rust-edition%202024-ea580c?style=flat-square)](rust-toolchain.toml)
[![License](https://img.shields.io/badge/license-MIT-64748b?style=flat-square)](LICENSE)

First-party agent harness drivers for [Steery](https://steery.dev). Each driver is a standalone binary (`steery-driver-<id>`) that connects the Steery runtime to one coding agent harness over JSON-RPC 2.0 on stdio (`PROTOCOL.md` in [steery-dev/sdk](https://github.com/steery-dev/sdk)).

> **Design rule:** A driver decides nothing and writes nothing of its own. It reads conversations, plans harness setup, and explains how to start, observe, steer, and stop turns. The Steery runtime names no harness directly.

[Quick Start](#quick-start) · [Supported Drivers](#supported-drivers) · [Architecture](#architecture) · [Session Isolation](#session-isolation-protocol-20) · [Install & Sign-in](#harness-discovery--installation) · [MCP Discovery](#mcp-server-discovery) · [Develop & Release](#development--releasing) · [Driver Reference](#driver-reference)

---

## Quick Start

Install all prebuilt drivers from this repository's latest GitHub release (also run automatically by Steery's installer):

```sh
steery programs add https://github.com/steery-dev/drivers
```

Update installed drivers to the newest release or remove an individual driver:

```sh
steery programs update
steery programs remove <id>
```

---

## Supported Drivers

All seven first-class drivers support **Observe**, **Drive**, and **Live** control.

| Driver | Harness | Crate | Binary | Min Release | Live Door | Bare Turns | Protocol |
|---|---|---|---|---|---|---|---|
| `omp` | omp | [`pi-family`](pi-family/) | `steery-driver-omp` | `19.8.4` | `plugin` | Yes | v20 |
| `pi` | pi | [`pi-family`](pi-family/) | `steery-driver-pi` | `1.0.4` | `plugin` | Yes | v20 |
| `claude-code` | Claude Code | [`claude-code`](claude-code/) | `steery-driver-claude-code` | `2.1.257` | `keeps` | Yes | v20 |
| `codex` | Codex | [`codex`](codex/) | `steery-driver-codex` | `0.179.0` | `picks` | Yes | v20 |
| `gemini` | Gemini CLI | [`acp-family`](acp-family/) | `steery-driver-gemini` | `0.67.0` | `plugin` | No | v20 |
| `antigravity` | Antigravity | [`acp-family`](acp-family/) | `steery-driver-antigravity` | `1.5.5` | `keeps` | No | v20 |
| `canvas` | Canvas | [`canvas`](canvas/) | `steery-driver-canvas` | built-in | `plugin` | No | v19 |

**Live door modes:**
- **`plugin`** — Steery's plugin (`omp`, `pi`) or the driver's kept turn process (`gemini`, `canvas`) dials the runtime's WebSocket plugin door (v1) directly.
- **`keeps`** — The driver speaks to the harness's own live control endpoint (`claude-code` inbox socket, `antigravity` window Connect server); model stays fixed per session.
- **`picks`** — Same as `keeps`, plus live model/thinking selection (`codex` app router IPC and `codex app-server`).

---

## Architecture

Each driver speaks the highest protocol version offered by the runtime that it supports (`common/src/program.rs`), and reports its own label, short code, tint, capabilities, and hooks during `initialize`.

```mermaid
flowchart LR
    RT["Steery Runtime"]

    subgraph Driver["Driver Process (steery-driver-*)"]
        RPC["JSON-RPC 2.0 over stdio<br/>observe · drive · live · setup"]
    end

    subgraph Harness["Agent Harness"]
        TRANS["Transcripts & State<br/>JSONL · SQLite · rollouts"]
        HOOKS["Hooks & Setup<br/>MCP · skill · permissions"]
        PROC["Turn Process or Server<br/>RPC · ACP · app-server · --bg"]
    end

    RT <-->|"Program Protocol (v4–v20)"| RPC
    RPC -->|"sessions/* · mcp/list"| TRANS
    RPC -->|"setup/plan · hook/*"| HOOKS
    RPC -->|"start · turn/read · say · stop"| PROC
    PROC -.->|"Plugin Door WebSocket<br/>omp · pi · gemini · canvas"| RT
```

### Repository & Crate Layout

Every driver crate is an **independent Cargo workspace** with its own `Cargo.lock`, so any crate builds and tests in isolation. Shared primitives live in [`common`](common/) (`steery-driver-common`), referenced by relative path (`../common`).

| Path | Role | Contents |
|---|---|---|
| [`common/`](common/) | Shared library | Executable lookup & protocol negotiation (`program`), bounded transcript readers (`lines`, `follow`, `tree`, `quiet`), receipts (`receipt`), process trees (`kernel`), PTY sign-in (`login`), Claude/Anthropic/gateway helpers (`anthropic`, `claude`, `gateway`, `signed`, `credentials`), JSON MCP parser (`mcp`), wire bounds (`wire`). |
| [`pi-family/`](pi-family/) | `omp`, `pi` | Shared library, two thin binaries, and TypeScript plugin + hot-reloading loader ([`pi-family/plugin/`](pi-family/plugin/)). |
| [`claude-code/`](claude-code/) | `claude-code` | Transcripts, sub-agents, hooks (with Cursor guard), `--bg` turn runner, inbox live control, and gateway/OAuth sign-in. |
| [`codex/`](codex/) | `codex` | Rollout reader, hook trust restoration, `codex app-server` turn runner, app router IPC live control, and ChatGPT/device/API-key sign-in. |
| [`acp-family/`](acp-family/) | `gemini`, `antigravity` | Shared ACP turn runner + WebSocket plugin door (`src/turn/`), ACP model lister (`src/listing.rs`), JSONC parser (`src/jsonc.rs`), and harness modules for Gemini CLI and Antigravity. |
| [`canvas/`](canvas/) | `canvas` | Headless sketch-then-plot drawing harness on Claude or Gemini + JSONL transcript store + direct plugin door client. |
| [`release.sh`](release.sh) | Release script | Cross-compiles all 7 binaries for 4 targets, packs `steery-programs.json`, publishes to GitHub, and records on `drivers-releases`. |

---

## Session Isolation (Protocol 20)

> [!NOTE]
> By default (`track_external: false` on protocol 20), Steery isolates sessions you start manually in a terminal or IDE from Steery's MCP server, skills, and plugins. Only sessions started by Steery receive Steery's staged configuration. Opting in (`track_external: true`, or runtimes below protocol 20) writes global harness entries.

| Driver | Default Isolated Mode (`track_external: false`) | Opt-in External Tracking (`track_external: true`) |
|---|---|---|
| `omp` | Zero files written under `~/.omp/agent`, but the gateway block in `models.yml` where the person gave a company's gateway. Stages `omp-pkg/` (`index.ts` + `.mcp.json`) and `omp-SKILL.md` under Steery's config dir; injects `-e <config>/extension/omp-pkg` per launch (`-e .../index.ts` for bare turns). | Also writes global `extensions/steery.ts` loader and `mcp.json` entry under `~/.omp/agent`. |
| `pi` | Zero files written under `~/.pi/agent`. Stages `pi-loader.ts` and `pi-SKILL.md` under Steery's config dir; injects `-e <config>/extension/pi-loader.ts` per launch. | Also writes global `extensions/steery.ts` loader under `~/.pi/agent` (plugin registers MCP per conversation). |
| `claude-code` | Zero files written under `~/.claude` or `~/.claude.json`. Stages `mcp.json`, `SKILL.md`, and `hooks.json` under `<config>/claude-code/` for per-launch injection. | Also writes `~/.claude.json` MCP server, `~/.claude/skills/steery/SKILL.md`, and `~/.claude/settings.json` hooks. |
| `codex` | Stages per-launch MCP in `<config>/codex/mcp.json`; omits global `mcp_servers.steery` in `config.toml` and `skills/steery/SKILL.md`. Keeps hooks. Default sandboxed managed turns gate on the runtime’s private CLI socket on macOS and Linux. | Also writes `mcp_servers.steery` in `config.toml` and `skills/steery/SKILL.md`. |
| `gemini` | Zero Steery files written under `~/.gemini/`. Stages `settings.json`, `hook`, `door`, and `SKILL.md` under `<config>/gemini/`; injects `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` per launch. | Writes global `~/.gemini/settings.json` (MCP + hooks), `skills/steery/SKILL.md`, `steery/hook`, and `steery/door`. |
| `antigravity` | Stages `SKILL.md` under `<config>/antigravity/` instead of global `~/.gemini/config/skills/steery/SKILL.md`. Keeps `mcp_config.json` and `hooks.json`. | Writes global `~/.gemini/config/skills/steery/SKILL.md`. |
| `canvas` | Standalone Steery harness (`<CANVAS_HOME>/steery.json`). | No external sessions exist. |

---

## Harness Discovery & Installation

Each driver runs the newest copy of its harness executable. It looks for copies:
1. In each folder on `PATH`, in order.
2. In the vendor's default installer directory (covering shells that haven't reloaded their profile).

It asks each copy for `--version` and runs the highest release; a tie goes to the copy found first, and a copy that names no release ranks last. A lone copy is never asked. A copy is asked again only after its file changes, so an update of any copy takes effect at the next lookup.

If a harness is missing, `setup/plan` returns its official `install` command for user confirmation — or a single-line `refused` reason if prerequisites are missing. If copies exist in more than one place, `setup/plan` emits a note naming the copy it runs and the others.

| Driver | Fallback Directory | Official Install Command | Prerequisites |
|---|---|---|---|
| `omp` | `PI_INSTALL_DIR`, else `~/.local/bin` | `sh -c "curl -fsSL https://omp.sh/install \| sh -s -- --binary"` | `sh`, `curl` |
| `pi` | `~/.pi/agent/bin` | `sh -c "curl -fsSL https://pi.dev/install.sh \| sh"` | `sh`, `curl`, `npm`, `node >= 22.19` |
| `claude-code` | `~/.local/bin` | `bash -c "curl -fsSL https://claude.ai/install.sh \| bash"` | `bash`, `curl` |
| `codex` | `CODEX_INSTALL_DIR`, else `~/.local/bin` | `sh -c "curl -fsSL https://chatgpt.com/codex/install.sh \| CODEX_NON_INTERACTIVE=1 sh"` | `sh`, `curl` |
| `gemini` | `npm prefix -g` bin | `npm install -g @google/gemini-cli` | `npm`, `node >= 20` |
| `antigravity` | `~/.local/bin` | `bash -c "curl -fsSL https://antigravity.google/cli/install.sh \| bash"` | `bash`, `curl` |
| `canvas` | *(built into driver binary)* | None (`setup/plan` finds the driver itself) | None |

---

## Authentication & Sign-in

Drivers report authentication status via `models.signed_in` (bounded to a **5 s** probe timeout; transient failures keep the last known state in `setup/plan` so prompts don't flap). When signed out — or when a user explicitly asks to change sign-in (protocol 15 `ask`) — `setup/plan` plans a `sign-in` need with ways ordered from best UX to fallback:

1. **Browser redirect** caught automatically by Steery on loopback (`http://localhost:<port>/...` GETs locally via [`common/src/login.rs`](common/src/login.rs), kept open for 10 min).
2. **Device code** entered on the vendor's web page.
3. **API key / gateway** credentials (secret input; gateways are pre-checked with `GET <url>/v1/models` within 8 s via [`common/src/gateway.rs`](common/src/gateway.rs)).

| Driver | Terminal Hint (`sign_in`) | Status Probe (`signed_in`) | Interactive `needs/give` Ways (in order) | `signed_in_at` (v18) |
|---|---|---|---|---|
| `omp` | `omp login` | Not reported (`setup/plan` checks if `omp models --json` is empty) | OAuth providers via `omp login <provider>`, `api-key` (`ANTHROPIC_API_KEY`), `gateway` (`STEERY_OMP_GATEWAY_*`, see omp & pi below; + protocol 15 `unset`) | No |
| `pi` | `pi` then `/login` | Not reported (`setup/plan` checks if `pi --list-models` is empty) | `api-key` (`ANTHROPIC_API_KEY`) | No |
| `claude-code` | `claude auth login` | `claude auth status --json` (`loggedIn`), or API key / token env | `claude-sign-in`, `api-key`, `gateway` (+ protocol 15 `unset`) | Yes (`.credentials.json` + macOS Keychain) |
| `codex` | `codex login` | `codex login status` (exit 0 vs exit 1 `Not logged in`) | `chatgpt`, `device`, `api-key` | Yes (`auth.json`, `codex_auth.age`, macOS Keychain) |
| `gemini` | `gemini` (choose sign-in) | `security.auth.selectedType` / env vars + `oauth_creds.json` | Terminal sign-in | No |
| `antigravity` | `agy` (Google or `GEMINI_API_KEY`) | `agy models` (exit 0 vs auth stderr) | Terminal sign-in | No |
| `canvas` | `claude auth login` | `GET <base>/v1/models` (8 s) or `claude auth status` | `claude-sign-in` (if `claude` present), `api-key`, `gateway` (+ `unset`), `google-api-key` | Yes (follows the plotter's family: Claude source, or `GET /v1beta/models` with the Google key) |

<details>
<summary><strong>omp OAuth provider classification</strong> (<code>pi-family/src/sign_in.rs</code>)</summary>

Because `omp`'s `get_login_providers` RPC does not declare each provider's auth flow, the driver maintains the verified OAuth provider map:
- **Loopback / app redirect:** `openai-codex`, `google-gemini-cli`, `google-antigravity`, `openrouter`, `devin`, `stencil`, `gitlab-duo`, `gitlab-duo-agent`, `zai-coding-plan` (last two require pasting the return address).
- **Vendor device code:** `openai-codex-device`, `github-copilot` (auto-answers GitHub Enterprise prompt with `Enter`), `cursor`, `kimi-code`, `xai-oauth`, `muse-code`, `factory-droid`, `kilo`.
- **Omitted:** `anthropic` (plan terms forbid third-party sign-in), `perplexity`, and `snowflake` (require interactive email/account entry first).

</details>

---

## MCP Server Discovery

`mcp/list` returns the MCP servers loaded globally (no `cwd`) or for a specific project folder (`cwd`). Only server names — plus scheme, host, port, and path for URL servers — ever leave the machine.

| Driver | Global Sources | Folder Sources (ahead of global) | `complete` |
|---|---|---|---|
| `omp` | Agent dir `mcp.json`, `.mcp.json` (`enabled: false` off unless in `enabledServers`; `disabledServers` off) | `.omp/mcp.json`, `.omp/.mcp.json`, then folder `mcp.json`, `.mcp.json` (skipped if `mcp.enableProjectConfig: false`) | Never (external tools, plugins, extensions) |
| `pi` | Agent dir `mcp.json` | `.pi/mcp.json` (only if `trust.json` trusts that exact folder) | Never (extensions register servers) |
| `claude-code` | `~/.claude.json` `mcpServers` (`disabledMcpServers` off) | Local scope `projects["<folder>"]`, plus `.mcp.json` where trusted and approved | False if managed config, active plugin, or claude.ai sign-in |
| `codex` | `codex mcp list --json` at `/` | `codex mcp list --json` in `cwd` | Never (account connectors) |
| `gemini` | System defaults, `settings.json`, system settings, and extension `gemini-extension.json` (`mcp.allowed`/`excluded` and `mcp-server-enablement.json` applied) | `.gemini/settings.json` (only if `trustedFolders.json` trusts the folder) | Never (admin remote settings) |
| `antigravity` | `~/.gemini/config/mcp_config.json` + enabled plugins in `~/.gemini/config/plugins/<plugin>/` (`<plugin>_<server>`) | `.agents/mcp_config.json` and `.agents/plugins/<plugin>/mcp_config.json` (user entry wins collisions) | Never (`--add-dir`, runtime plugins) |
| `canvas` | *(Refuses `mcp/list` — Canvas loads no MCP servers)* | — | — |

---

## Development & Releasing

### Prerequisites

Every crate pins its Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml) and uses [Kache](https://github.com/kunobi-ninja/kache) (configured in [`.cargo/config.toml`](.cargo/config.toml)) for shared build caching:

```sh
# macOS
brew install kunobi-ninja/kunobi/kache && kache daemon install
# Linux: install the APT package from https://kunobi.ninja/docs/kache/getting-started/installation
```

### Build & Test Locally

```sh
git clone https://github.com/steery-dev/drivers
cd drivers/pi-family
cargo build
cargo test --locked
```

Verify any built driver against the Steery program protocol compliance suite:

```sh
steery programs test target/debug/steery-driver-omp
```

`steery programs test [--setting NAME[=VALUE]]… <command> [args…]` validates `initialize`, read-only methods, duplicate request IDs, unknown methods, and clean shutdown. (`models` requires the harness on `PATH`; `cargo test` in each crate runs standalone without the harness except opt-in integration tests.)

To typecheck the `pi-family` TypeScript plugin:

```sh
cd pi-family/plugin && npm i && npm run check
```

### Release Pipeline (`release.sh`)

```sh
./release.sh <tag> [--publish] [--no-pack]
```

| Step | Action | Requirements |
|---|---|---|
| **1. Cross-compile** | Builds all 7 binaries (`--release --locked`) into `dist/<target>/` for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu.2.30`, and `aarch64-unknown-linux-gnu.2.30`. | `cargo-zigbuild`, `zig`, all 4 `rustup` targets |
| **2. Pack** | Runs `steery programs pack` to generate per-target archives and `steery-programs.json` in `dist/release/`. A `runtime-minimum` file at the root, where present, becomes the manifest's `runtime_minimum`: the oldest Steery runtime that reads what these drivers send. Skipped with `--no-pack`. | `steery` on `PATH` (or `STEERY=...`) |
| **3. Publish** | With `--publish`, creates the non-interactive GitHub release (`gh release create --generate-notes`) and records `build` → `shipped` (or `failed`) on Steery's `drivers-releases` via `steery weaves call --address resource/drivers-releases`. | Pushed commit, `gh`, `steery` signed in to `steery-dev` |

### Writing & Publishing Your Own Driver

Steery installs third-party drivers from any GitHub repo, manifest URL, archive, or local binary:

```sh
steery programs add https://github.com/me/my-harness@v0.1.0 --setting MY_HARNESS_TOKEN
```

> [!TIP]
> The Steery runtime runs as a background service (`launchd` / `systemd`) without your shell environment. Pass credentials via `--setting NAME` (read from env or prompted silently once), and read them from `initialize` — never from the driver's process environment.

Copy [`pi-family/`](pi-family/) as a starting template:

| File | Responsibility |
|---|---|
| `src/bin/<id>.rs` | Entry binary: `serve(Harness::…)`. |
| `src/lib.rs` | `initialize` + `Program::call` dispatch to modules (`Error::Unknown` for unsupported methods). |
| `src/harness.rs` | Single source of truth for ID, `HarnessInfo`, folders, executable lookup, and install command. |
| `src/transcripts.rs` & `src/tree.rs` | `sessions/list`, `locate`, `read`, and cursor tracking (using `steery_driver_common::tree` or `follow`). |
| `src/events.rs` & `src/calls.rs` | Record → protocol events; tool call classification, MCP server, and question extraction. |
| `src/hooks.rs` | `hook/read` (and `hook/answer` for harnesses using command hooks). |
| `src/models.rs` & `src/sign_in.rs` | `models` listing, auth status probe, and `needs/give` flows. |
| `src/drive.rs` | `held`, `idle`, `start`, `turn/read`, `receipt/*`, `reader`, `terminal` (plus `say`/`pick`/`stop` for non-plugin doors). |
| `src/setup.rs` | `setup/plan` entries (respecting protocol 20 `track_external`). |
| `plugin/` | Embedded plugin + hot-reloading loader (only for `plugin`-door harnesses). |

---

## Driver Reference

Expand any driver below for full technical details on transcripts, setup entries, hooks, turn execution, and live control.

<details>
<summary><strong>omp &amp; pi</strong> — <code>pi-family/</code></summary>

One crate, two binaries: `steery-driver-omp` and `steery-driver-pi` (no driver settings). Both harnesses share a tree-structured JSONL transcript format, `PI_*` directory env vars, `--mode rpc` kept turns, and the TypeScript plugin door in [`pi-family/plugin/`](pi-family/plugin/).

- **Transcripts (`sessions/*`):** Read from `sessions/<folder>/<started-at>_<id>.jsonl` under `~/.omp/agent`, `~/.pi/agent`, `PI_CODING_AGENT_DIR` (plus `PI_CONFIG_DIR` / `OMP_PROFILE` for `omp`), `PI_CODING_AGENT_SESSION_DIR`, pi's `sessionDir`, and hook-reported paths. Walks only the active root-to-tip path (`reset` when branching back to an earlier node), while preserving token counts from abandoned branches. Emits turns, words, calls, response tokens, models/thinking, forks, and `omp` sub-agents.
- **Setup (`setup/plan`):**
  - **Isolated (protocol 20 default):** Writes zero files under `~/.omp/agent` or `~/.pi/agent` (but the gateway block in `omp`'s `models.yml`, below, where the person gave a gateway). Stages `extension/<harness>-SKILL.md`, the hot-reloading extension copy, `extension/omp-pkg/` (`index.ts` + `.mcp.json` for `omp`), and `extension/pi-loader.ts` (for `pi`) under Steery's config folder. `start` injects `-e <config>/extension/omp-pkg` (or `index.ts` for bare turns) / `-e <config>/extension/pi-loader.ts`.
  - **External tracking (`track_external: true`):** Also writes global `extensions/steery.ts` (and `mcp.json` for `omp`). In `pi`, the plugin registers Steery's MCP server per conversation (`exposure: direct`) with conversation headers; conflicting `steery` entries in `mcp.json` are noted. If `omp` and `pi` share one folder, setup writes nothing for either.
  - **Skill injection:** Plugin strips frontmatter and appends `<skill name="steery">…</skill>` to the system prompt (omitted for `quiet: true`, `--steery-bare`, and sub-agents).
- **Moments & Turn Ends:** Plugin forwards `session_start`, forks (`forked_from`), compactions, and `settle` over the door. Leaves provider-owned Anthropic compaction summaries first in context so `messages[0]` stays valid.
- **Drive & Live (`plugin` door):**
  - `start` runs kept `--mode rpc` (`--no-ui` for `omp`, `stdin: held`). Managed `omp` turns use the Steery extension and its MCP manifest with personal and project discovery disabled. `omp` resumes via `--resume`; `pi` resumes via `--session <file>` and enforces `--steery-model`. Worktrees are created detached at `HEAD` under `OMP_WORKTREE_DIR` / `~/.omp/wt` (or `~/.pi/wt`).
  - `say`, `pick`, `stop`, `force`, and `compact` run over the plugin door (v1). Steers apply between tool calls; `force` aborts the active turn so held words run next in the same process. `compacting` tracks both auto and manual compactions.
  - `say` hands words to `sendUserMessage` as a string. Words with a Markdown picture of a file under Steery's `blobs/<sha256>/` go as the words (one text part) plus each picture as an image part: PNG, JPEG, GIF or WebP by leading bytes, at most 20, each at most 20 MiB. Any other picture stays a path in the text.
  - `models`: `omp models --json` (filtered by `enabledModels`, default from `config.yml` / `config.yaml`) and `pi --list-models` + RPC `get_available_models`.
  - **Gateway (`omp` only):** The `gateway` way is `claude::gateway_way`, the same shape as canvas and Claude Code. `omp` sends a stored Anthropic login in place of `ANTHROPIC_API_KEY`, so the gateway is never `ANTHROPIC_BASE_URL`. The `done` gives `STEERY_OMP_GATEWAY_URL`, `STEERY_OMP_GATEWAY_KEY` and `STEERY_OMP_GATEWAY_HEADER` (`bearer` or `x-api-key`) and unsets `ANTHROPIC_API_KEY`; the `api-key` way unsets the three. On start and in each plan, before `omp models --json` runs, the driver writes a `claude-gateway` provider (`api: anthropic-messages`, `discovery: openai-models-list`, models named `claude-gateway/<id>`) between two comment lines in `<agent folder>/models.yml`, and removes it where the variables are gone. The key is never written: the provider reads it with `!printenv STEERY_OMP_GATEWAY_KEY`, so an `omp` that Steery did not start sends no key and lists no gateway model. A `bearer` key is the provider's `apiKey`; an `x-api-key` key is `auth: none` with an `X-Api-Key` header, so no `Authorization` goes beside it. A `models.yml` that cannot take the block (flow-style `providers`, a `claude-gateway` of the person's own, only a `models.json`) is left as it is, and the plan says why. `pi` has no gateway way (it reads a gateway from its own `models.json`, and nothing has tried the provider there).

```sh
cd pi-family && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-omp
steery programs test target/debug/steery-driver-pi
```

</details>

<details>
<summary><strong>Claude Code</strong> — <code>claude-code/</code></summary>

One crate, one binary: `steery-driver-claude-code` (no driver settings). Reads configuration under `CLAUDE_CONFIG_DIR` or `~/.claude`.

- **Sign-in & Gateway (`needs/give`):**
  1. `claude-sign-in`: runs unmodified `claude auth login` in a PTY with a `$BROWSER` capture script (`localhost:<port>/callback`, falling back to printed manual URL after 3 s).
  2. `api-key`: validates `sk-ant-api*`, returns `ANTHROPIC_API_KEY` + `CLAUDE_KEY_FROM_STEERY=1` (injected via `--settings '{"apiKeyHelper": ...}'` without disturbing a signed-in Claude plan).
  3. `gateway`: validates `https` (or loopback `http`) URL without `/v1` suffix, probes `GET <url>/v1/models` within 8 s (`curl` stdin so the key stays off `ps`; rejects HTTP `401`/`403`, permits slow/404/503 gateways with a note). Supports `bearer` (`ANTHROPIC_AUTH_TOKEN`) and `x-api-key` (`ANTHROPIC_API_KEY` via `apiKeyHelper`).
  - **Protocol 15 `unset`:** Each way unsets conflicting env vars from superseded auth methods (`claude-sign-in-return` unsets all four; `api-key` unsets base URL and auth token; `gateway` unsets unused key/marker vars).
- **Transcripts (`sessions/*`):** Reads `projects/<folder>/<id>.jsonl` and sub-agents at `<id>/subagents/agent-<agent>.jsonl` (with `.meta.json`). Ignores `entrypoint: sdk-cli` until continued by a person; marks `claude-desktop` as `app`. Emits turns, API retry/limit errors, calls, tokens, models, and `<task-notification>` sub-agent lifecycles.
- **Setup (`setup/plan`):** Always stages per-launch `mcp.json`, `SKILL.md`, and `hooks.json` under `<config>/claude-code/`. Only writes global `.claude.json`, `skills/steery/SKILL.md`, and `settings.json` hooks (including `SubagentStop` and `PreCompact`) when `track_external: true` (or protocol < 20).
- **Hooks (`hook/read`, `hook/answer`):** Declares `room: 10000` on context hooks (protocol 17), reads `forked_from` from forked transcripts, skips internal non-user prompts (`<task-notification>`, `loop_wakeup`, `schedule_wakeup`, `poll_event`) and internal sub-agents. **Cursor guard:** ignores any hook containing `cursor_version` or `CURSOR_VERSION` so Cursor IDE reading `~/.claude/settings.json` never creates Claude Code sessions or permission prompts.
- **Drive & Live (`keeps` door):**
  - `start` runs `steery-driver-claude-code turn …`, launching `claude --bg --dangerously-skip-permissions` with `"crossSessionInbound": "accept"` (so inbox delivery works in bypass mode), per-turn `Stop`/`StopFailure` hooks (`heard` mode), and `STEERY_STARTED` inside `--settings` `env` (never inherited into Claude Code's supervisor); Steery's hooks and policies are the gate. Before launching, `turn` ensures `"skipDangerousModePermissionPrompt": true` in `<root>/settings.json` so `--bg` accepts bypass without an interactive prompt. Resumes existing full-access jobs without extra flags when unchanged; when model, effort, `--reads`, or pre-bypass saved flags differ on a stopped non-worktree job, removes the idle job (`claude rm`) and resumes the same conversation with fresh bypass flags. A resume refuses a conversation a live process holds (`harness-busy`); a job `claude agents` lists running (`working`, or `blocked` + `waiting`) with no `pid` is ended with `claude stop` first, then resumed. A copy Claude Code starts anyway is stopped, removed, and the turn fails `harness-busy`. `stop` runs `claude stop` then SIGTERM → 500 ms → SIGKILL on surviving tool process groups.
  - `say` writes to the registered session inbox socket (`sessions/<pid>.json`, `took: false`, confirmed via transcript receipt). Follows transcript for `retrying`, background `jobs` (`backgroundTaskId` / monitor / async sub-agents), and permission dialog titles. `pick` is unsupported.
  - `models`: documented aliases filtered by `availableModels`, watching `.claude.json` / `.credentials.json` + macOS Keychain `Claude Code-credentials` for `signed_in_at`.
  - `reader`: `claude --print --safe-mode` (no tools, no MCP, no saved session).

```sh
cd claude-code && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-claude-code
```

</details>

<details>
<summary><strong>Codex</strong> — <code>codex/</code></summary>

One crate, one binary: `steery-driver-codex` (no driver settings; `unsafe_code = "forbid"`). Speaks only through Codex's published surfaces under `CODEX_HOME` (default `~/.codex`): rollout files, `hooks.json`, `config.toml`, `codex app-server`, `codex app-server proxy`, `<CODEX_HOME>/ipc/ipc.sock`, `codex exec`, `codex mcp list`, and `codex features list`.

- **Needs (`sign-in` & `hooks`):**
  - `sign-in`: `chatgpt` (`codex login`, loopback `127.0.0.1:1455`), `device` (`codex login --device-auth`), and `api-key` (`codex login --with-api-key` via stdin).
  - `hooks`: if `hooks/list` reports a Steery hook as `untrusted` or `modified`, offers a `trust` need that writes `hooks.state.<key>.trusted_hash` via `config/batchWrite` (never overrides admin-managed hooks). The hook line comes from the last plan of the process; a driver restarted since reads it back from the hooks Codex lists (`<steery> hook codex <event> || true`), so one answer is enough. It refuses only where those hooks run `steery` from more than one place.
- **Transcripts (`sessions/*`):** Reads `sessions/<yyyy>/<mm>/<dd>/rollout-<started-at>-<thread>.jsonl`. Merges multi-rollout threads, nests sub-agent rollouts under their lead, skips `codex exec`, and stitches forked history (`history_base`) ahead of a `fork` event. Emits turns, user attachments, reasoning, calls, per-response tokens (`token_usage_record`), context left, compactions, models/efforts, sub-agents, and rollbacks.
- **Setup (`setup/plan`):** Always writes per-launch MCP config in `<config>/codex/mcp.json` and `hooks.json` entries (restoring positional hook trust if another tool shifted a hook). Only writes global `mcp_servers.steery` in `config.toml` and `skills/steery/SKILL.md` when `track_external: true`.
- **Hooks (`hook/read`, `hook/answer`):** Declares `room: 2500` on context hooks (protocol 17), maps `forked_from` from rollout `forked_from_id`, treats non-primary threads (`/review`, guardian, compaction) as sub-agents, and answers `SessionStart`, `UserPromptSubmit`, `Stop`, `PreToolUse`, and `PermissionRequest`.
- **Drive & Live (`picks` door):**
  - `start` runs `steery-driver-codex turn …` over `codex app-server` (defaulting untrusted folders to `workspace-write`, worktrees in `<CODEX_HOME>/worktrees/<4 hex>/<repo>`, refusing `no-place` if resume folder is gone). On macOS and Linux, default sandboxed managed turns require a live private `cli.sock` and permit only that socket through Codex’s network proxy, refusing launch rather than running with broken CLI transport. Explicit sandbox profiles remain in force. Streams app-server events on stdout and accepts mid-turn `turn/steer` or follow-up `turn/start` on its inbox socket.
  - `say`, `pick`, `stop`, and `session/changed` speak to the owning Codex app window (via router IPC) or running app server (`thread/settings/update`, `thread/queue/list`, `thread/status/changed`, without subscribing so approvals aren't intercepted).
  - `models`: `model/list` from `app-server`, watching `auth.json`, `secrets/codex_auth.age`, and macOS Keychain `Codex Auth` for `signed_in_at`.
  - `reader`: `codex exec --json --ephemeral` in a read-only sandbox with MCP and extra tools disabled.

```sh
cd codex && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-codex
```

</details>

<details>
<summary><strong>Antigravity</strong> — <code>acp-family/src/antigravity/</code></summary>

Binary: `steery-driver-antigravity` in [`acp-family/`](acp-family/) (min release `1.5.5`, no driver settings).

- **Transcripts & State:** Reads JSON step logs (`brain/<id>/.system_generated/logs/transcript_full.jsonl`) and local SQLite step state (bundled `rusqlite`) for turns, thinking, tool calls, sub-agents, tokens, and quota/error details.
- **Setup (`setup/plan`):** Configures `mcp_config.json` (`serverUrl` streamable HTTP), `hooks.json` (`/steery` group), `<root>/steery/hook`, and folder trust entries in `settings.json`. Under protocol 20 (`track_external: false`), stages `SKILL.md` in `<config>/antigravity/` instead of global `~/.gemini/config/skills/steery/SKILL.md`.
- **Models:** Opens a short-lived `agy acp` session via `acp-family/src/listing.rs` to inspect each model's available `thought_level` options (`agy models` only probes auth status). Normalizes suffixed window models (e.g., `gemini-4-neon-high` → model `gemini-4-neon`, thinking `high`).
- **Forks** require native ACP `session/fork` support. Steery sends words only after the new conversation has its own ID.
- **Drive:** Starts turns via `steery-driver-antigravity turn …` speaking ACP to `agy acp --dangerously-skip-permissions` (Steery's `PreToolUse` hook and policies serve as the gate), forwarding `Start.reads` directories via repeatable `--add-dir`. Mid-turn inbox words fold into the running turn (`Told::Prompt`), holds kernel liveness locks (`steery/running/<id>.lock`), and surfaces inline `⚠` quota failures as structured turn errors.
- **Live (`keeps` door):** Connects to the `agy` window's loopback Connect (HTTP/1.1 JSON) language server using `ANTIGRAVITY_SERVER_CSRF_TOKEN` read from the window's environment (`terminal` generates a fresh token per launch; windows started without one return `no-door`). Supports `Heartbeat` (`held`), `SendUserCascadeMessage` (`queue` / `steer` / `immediate`), `CancelCascadeInvocation` (`stop`), and `StreamAgentStateUpdates` (`session/changed`). `pick` returns `selection-unsupported`.

```sh
cd acp-family && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-antigravity
```

</details>

<details>
<summary><strong>Gemini CLI</strong> — <code>acp-family/src/gemini/</code></summary>

Binary: `steery-driver-gemini` in [`acp-family/`](acp-family/) (min release `0.67.0`, no driver settings).

- **Transcripts:** Reads append-only JSONL chats from `<GEMINI_CLI_HOME or ~>/.gemini/tmp/<project>/chats/session-<time>-<id8>.jsonl` (including sub-agent files), plus JSONC configuration (`acp-family/src/jsonc.rs`).
- **Setup & Protocol 20 Isolation:**
  - When `track_external: false` (default), writes **zero** Steery files under `~/.gemini/`. Stages `settings.json` (MCP + hooks), `hook`, `door`, and `SKILL.md` under `<config>/gemini/` and passes `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` per launch (and in `terminal` resume commands).
  - When `track_external: true`, writes global `~/.gemini/settings.json`, `skills/steery/SKILL.md`, `steery/hook`, `steery/door`, and `trustedFolders.json`.
- **Drive & Live (`plugin` door):**
  - Supports `new` and `continue` (no fork, hand-over, or thinking levels). Runs `steery-driver-gemini turn …` speaking ACP to `gemini --acp` (`Opens::Load`).
  - Because Gemini loads no external plugin, the kept turn process (`stdin: held`) acts as the conversation's copy behind Steery's WebSocket plugin door (`acp-family/src/turn/door.rs`).
  - Because a second `session/prompt` aborts Gemini's active turn, mid-turn `steer`/`queue` words are held in the copy (`queued_at`, `pending`) and sent together when the running turn ends (`taken_at`); `idle` words while busy return `harness-busy`. Supports `stop` (`session/cancel`) and `pick` (`session/set_model`).

```sh
cd acp-family && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-gemini
# Live Gemini CLI integration test (requires gemini on PATH):
cargo test --locked --test gemini
```

</details>

<details>
<summary><strong>Canvas</strong> — <code>canvas/</code></summary>

One crate, one binary: `steery-driver-canvas` (no driver settings; `unsafe_code = "forbid"`). Acts as both Steery driver and headless drawing harness.

- **Two-Stage Turn Pipeline (`steery-driver-canvas turn`):**
  1. **Sketcher** (`CANVAS_SKETCH_MODEL`, default `claude-haiku-5-5`, or `gemini-4-hydrogen` by the default order below, [`prompts/SKETCHER.md`](canvas/prompts/SKETCHER.md)) produces initial strokes.
  2. **Plotter** (`CANVAS_PLOTTER_MODEL`, default `claude-sonnet-5-5`, or `gemini-4-neon` by the default order below, [`prompts/PLOTTER.md`](canvas/prompts/PLOTTER.md)) refines the sketch lines verbatim for Steery's stroke parser.
  - A model named `gemini-*` runs on Google, any other on Anthropic; a role whose family has no access fails with the sign-in notice. Default family, in order: an Anthropic gateway or key runs Claude; else a Google key runs Gemini; else `claude` on `PATH` (a plan) runs Claude; else none, and the sign-in notice (`claude` on `PATH` is often only Claude Code, perhaps logged out, so an explicit key outranks it). `CANVAS_SIMPLIFIER_MODEL` follows the plotter's default; each `CANVAS_*_MODEL` overrides and its name picks the family. Gemini runs on the person's own Google API key (`GEMINI_API_KEY`, else `GOOGLE_API_KEY`, sent as `x-goog-api-key` to `generativelanguage.googleapis.com`; `CANVAS_GEMINI_BASE_URL` names another address): one `streamGenerateContent?alt=sse` call per message, thinking `LOW`, 8192 output tokens.
  - Calls Claude via `ANTHROPIC_BASE_URL` + token/key (gateway), `ANTHROPIC_API_KEY` (Messages API via `ureq`), or `claude -p --output-format stream-json` (plan fallback). 20 s per-call timeout; `SIGINT`/`SIGTERM` or door `stop` ends the turn `interrupted`.
- **Sessions & Folding (`sessions/*`):** Stores UUIDv7 JSONL files at `<CANVAS_HOME>/sessions/<id>.jsonl` (default `~/Library/Application Support/steery-canvas` on macOS, `${XDG_DATA_HOME:-~/.local/share}/steery-canvas` elsewhere). Interoperable read (byte-offset) and fold (record-ID) cursors.
- **Setup, Drive & Live (`plugin` door):** Finds itself (nothing to install), writes `<CANVAS_HOME>/steery.json` with `/door`, refuses `mcp/list`, tracks `<id>.pid` for `held`/`idle`/`stop` (`SIGINT`, 2.5 s wait), and connects directly to Steery's plugin door from the turn process (`canvas/src/door.rs`). Sign-in shares Claude Code's three ways (`claude-sign-in`, `api-key`, `gateway`) with protocol 15 `unset`, and adds a fourth, the Google key (`google-api-key`, kept as `GEMINI_API_KEY`).

```sh
cd canvas && cargo build && cargo test --locked
steery programs test target/debug/steery-driver-canvas
```

</details>

---

## License

MIT — see [LICENSE](LICENSE).

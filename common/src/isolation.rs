//! Shared bare-engine isolation primitives across all Steery harness drivers:
//! - Unified `bundle-spec` home shields and ambient customization exclusion globs so every
//!   bundled driver shields `~/.agents` and excludes ambient skills, prompts, rules, extensions,
//!   MCP configs, and context files consistently.
//! - Per-turn projected `HOME` (`project_home_without_agents`) for unbundled turns on hosts that
//!   have `~/.agents/`, preventing ambient user rules and skills from leaking into managed turns.
//! - Idempotent unix symlink helper (`symlink_replace`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Home-relative paths shielded across every harness driver's `bundle-spec`.
pub const SHARED_SHIELD_HOME_PATHS: &[&str] = &[".agents"];

/// Ambient user customization paths excluded from bundle capture across every harness driver.
/// Kept as simple `dir/` and filename globs (no `**`) to match `steery-bundles` overlay rules.
pub const AMBIENT_EXCLUDE_GLOBS: &[&str] = &[
    "skills/",
    "prompts/",
    "rules/",
    "extensions/",
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    "APPEND_SYSTEM.md",
    "SYSTEM.md",
    "mcp.json",
    ".mcp.json",
    "mcp-auth.json",
    "mcp-cache.json",
];

/// Host Anthropic / Claude Code API keys, OAuth tokens, base-URL, Bedrock/Vertex/Foundry,
/// custom-header, and client-certificate overrides scrubbed on isolated bundle turns.
///
/// Omits general developer/cloud CLI variables (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
/// `AWS_PROFILE`, `AWS_REGION`, `AWS_DEFAULT_REGION`) so non-AI AWS tools keep working.
pub const ANTHROPIC_SCRUB_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "AWS_BEARER_TOKEN_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLOUD_ML_REGION",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "FOUNDRY_BASE_URL",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
];

/// Host OpenAI / Codex / Azure OpenAI API keys, organization/project routing, and endpoint
/// overrides scrubbed on isolated bundle turns.
pub const OPENAI_SCRUB_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_ORG_ID",
    "OPENAI_PROJECT",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_BASE_URL",
    "AZURE_OPENAI_ENDPOINT",
    "AZURE_OPENAI_API_VERSION",
];

/// Host Google / Gemini / Vertex AI keys, tokens, ADC credential paths, base-URL, and cloud
/// project/location routing overrides scrubbed on isolated bundle turns.
pub const GOOGLE_SCRUB_ENV: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_USE_GCA",
    "GOOGLE_CLOUD_API_KEY",
    "GOOGLE_CLOUD_ACCESS_TOKEN",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_PROJECT_ID",
    "GOOGLE_CLOUD_LOCATION",
    "CODE_ASSIST_ENDPOINT",
    "GEMINI_CLI_USE_COMPUTE_ADC",
];

/// Host Steery company-gateway credentials and endpoint overrides scrubbed on every isolated
/// bundle turn across all harness drivers, while keeping non-secret runtime markers
/// (`STEERY_STARTED`, `STEERY_CONFIG_DIR`, etc.) intact.
pub const SHARED_SCRUB_ENV: &[&str] = &[
    "STEERY_OMP_GATEWAY_KEY",
    "STEERY_OMP_GATEWAY_URL",
    "STEERY_OMP_GATEWAY_HEADER",
    "STEERY_PI_GATEWAY_KEY",
    "STEERY_PI_GATEWAY_URL",
    "STEERY_PI_GATEWAY_HEADER",
];

/// Additional host AI-provider API keys, base-URL overrides, and built-in search/tool provider
/// keys scrubbed on bundled turns for multi-provider harnesses (`omp`, `pi`) alongside
/// [`ANTHROPIC_SCRUB_ENV`], [`OPENAI_SCRUB_ENV`], [`GOOGLE_SCRUB_ENV`], and [`SHARED_SCRUB_ENV`].
///
/// Omits general developer/cloud CLI variables (`PATH`, `HOME`, `AWS_ACCESS_KEY_ID`,
/// `AWS_SECRET_ACCESS_KEY`, `AWS_PROFILE`, `GH_TOKEN`, `GITHUB_TOKEN`) and non-credential
/// `STEERY_*` runtime markers so other tools and non-AI bundles continue to work normally.
pub const MULTI_PROVIDER_SCRUB_ENV: &[&str] = &[
    // OpenRouter / xAI / Copilot / HuggingFace / major native multi-provider LLM keys & base URLs
    "OPENROUTER_API_KEY",
    "OPENROUTER_BASE_URL",
    "XAI_API_KEY",
    "XAI_BASE_URL",
    "COPILOT_GITHUB_TOKEN",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "MISTRAL_API_KEY",
    "DEEPSEEK_API_KEY",
    "FIREWORKS_API_KEY",
    "TOGETHER_API_KEY",
    "COHERE_API_KEY",
    "HF_TOKEN",
    "HUGGINGFACE_HUB_TOKEN",
    "NVIDIA_API_KEY",
    "VENICE_API_KEY",
    "AI_GATEWAY_API_KEY",
    "VERCEL_AI_GATEWAY_API_KEY",
    "CLOUDFLARE_AI_GATEWAY_API_KEY",
    "CLOUDFLARE_AI_GATEWAY_BASE_URL",
    "CLOUDFLARE_AI_GATEWAY_ANTHROPIC_BASE_URL",
    "CLOUDFLARE_AI_GATEWAY_OPENAI_BASE_URL",
    "CLOUDFLARE_AI_GATEWAY_COMPAT_BASE_URL",
    // Additional native omp/pi LLM provider keys and base URLs
    "MINIMAX_API_KEY",
    "MOONSHOT_API_KEY",
    "MOONSHOT_BASE_URL",
    "KIMI_API_KEY",
    "ZAI_API_KEY",
    "ZHIPU_API_KEY",
    "OPENCODE_API_KEY",
    "SYNTHETIC_API_KEY",
    "CHUTES_API_KEY",
    "OLLAMA_API_KEY",
    "OLLAMA_CLOUD_API_KEY",
    "OLLAMA_BASE_URL",
    "LITELLM_API_KEY",
    "LITELLM_BASE_URL",
    "LM_STUDIO_BASE_URL",
    "LLAMA_CPP_BASE_URL",
    "QIANFAN_API_KEY",
    "NOVITA_API_KEY",
    "SAMBANOVA_API_KEY",
    "KILO_API_KEY",
    "CURSOR_ACCESS_TOKEN",
    "CLINE_API_KEY",
    "COMMAND_CODE_API_KEY",
    "CHARM_HYPER_API_KEY",
    "CHARM_HYPER_API_BASE_URL",
    "STEPFUN_API_KEY",
    "HELMCODE_API_KEY",
    "WAFER_SERVERLESS_API_KEY",
    "YOLO_AUTO_API_KEY",
    "SINGULARITYAPI_DEV_API_KEY",
    "SINGULARITYAPI_DEV_API_BASE_URL",
    "SINGULARITYAPI_TECH_API_KEY",
    "SINGULARITYAPI_TECH_API_BASE_URL",
    "ARKANECLOUD_API_KEY",
    "SCW_SECRET_KEY",
    "OTARI_API_KEY",
    "OTARI_BASE_URL",
    "VERDA_INFERENCE_API_KEY",
    "SARVAM_API_KEY",
    "UMANS_AI_CODING_PLAN_API_KEY",
    "ABLITERATION_API_KEY",
    "KIRO_API_KEY",
    "NEURALWATT_API_KEY",
    "STENCIL_API_KEY",
    "TYPESAFE_API_KEY",
    "TYPESAFE_BASE_URL",
    "MODAL_BASE_URL",
    "BIFROST_BASE_URL",
    "FUGU_BASE_URL",
    "AIAND_BASE_URL",
    "SAKANA_BASE_URL",
    // Native omp search & tool provider keys and base URLs
    "EXA_API_KEY",
    "BRAVE_API_KEY",
    "PERPLEXITY_API_KEY",
    "PERPLEXITY_COOKIES",
    "TAVILY_API_KEY",
    "TINYFISH_API_KEY",
    "KEENABLE_API_KEY",
    "SOFYA_API_KEY",
    "FIRECRAWL_API_KEY",
    "FIRECRAWL_BASE_URL",
    "JINA_API_KEY",
    "KAGI_API_KEY",
    "ANTHROPIC_SEARCH_API_KEY",
    "KIMI_SEARCH_API_KEY",
    "KIMI_SEARCH_BASE_URL",
    "MOONSHOT_SEARCH_API_KEY",
    "MOONSHOT_SEARCH_BASE_URL",
    "PARALLEL_API_KEY",
];

/// Combine [`SHARED_SCRUB_ENV`] and a per-provider `scrub_env` slice (such as
/// [`ANTHROPIC_SCRUB_ENV`], [`OPENAI_SCRUB_ENV`], or [`GOOGLE_SCRUB_ENV`]) with
/// harness-specific env vars to scrub on bundled turns, preserving order and removing
/// duplicates.
pub fn scrub_env(provider_vars: &[&str], driver_vars: &[&str]) -> Vec<String> {
    dedup_strings(
        SHARED_SCRUB_ENV
            .iter()
            .chain(provider_vars.iter())
            .chain(driver_vars.iter())
            .copied(),
    )
}

/// Combine [`SHARED_SCRUB_ENV`], [`ANTHROPIC_SCRUB_ENV`], [`OPENAI_SCRUB_ENV`],
/// [`GOOGLE_SCRUB_ENV`], and [`MULTI_PROVIDER_SCRUB_ENV`] with harness-specific env vars to
/// scrub on bundled turns, preserving order and removing duplicates.
pub fn multi_provider_scrub_env(driver_vars: &[&str]) -> Vec<String> {
    dedup_strings(
        SHARED_SCRUB_ENV
            .iter()
            .chain(ANTHROPIC_SCRUB_ENV.iter())
            .chain(OPENAI_SCRUB_ENV.iter())
            .chain(GOOGLE_SCRUB_ENV.iter())
            .chain(MULTI_PROVIDER_SCRUB_ENV.iter())
            .chain(driver_vars.iter())
            .copied(),
    )
}

/// Combine a driver's harness-specific `shield_home_paths` with [`SHARED_SHIELD_HOME_PATHS`],
/// preserving order and removing duplicates.
pub fn shield_home_paths(driver_paths: &[&str]) -> Vec<String> {
    dedup_strings(
        driver_paths
            .iter()
            .chain(SHARED_SHIELD_HOME_PATHS.iter())
            .copied(),
    )
}

/// Combine a driver's harness-specific `exclude_globs` with [`AMBIENT_EXCLUDE_GLOBS`],
/// preserving order and removing duplicates.
pub fn exclude_globs(driver_globs: &[&str]) -> Vec<String> {
    dedup_strings(
        driver_globs
            .iter()
            .chain(AMBIENT_EXCLUDE_GLOBS.iter())
            .copied(),
    )
}

fn dedup_strings<'a>(items: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item) {
            out.push(item.to_owned());
        }
    }
    out
}

/// Home-relative ambient agent customization directories omitted when projecting an unbundled
/// turn's `HOME` directory.
const UNBUNDLED_SHIELDED_HOME_ENTRIES: &[&str] = &[".agents"];

/// Create or refresh an isolated per-turn `HOME` at `target_home` that symlinks every top-level
/// entry from `real_home` except `.agents`, so unbundled managed turns on hosts with `~/.agents/`
/// never inherit ambient user rules or skills.
///
/// Returns `Ok(None)` when `real_home` contains none of the shielded entries (for example on a
/// bundled turn whose projected `HOME` already shields `.agents`, or a clean host).
pub fn project_home_without_agents(
    real_home: &Path,
    target_home: &Path,
) -> Result<Option<PathBuf>, String> {
    let has_shielded = UNBUNDLED_SHIELDED_HOME_ENTRIES
        .iter()
        .any(|name| real_home.join(name).symlink_metadata().is_ok());
    if !has_shielded {
        return Ok(None);
    }
    project_home_always_without_agents(real_home, target_home)
}

/// Create or refresh an isolated per-turn `HOME` at `target_home` that symlinks every top-level
/// entry from `real_home` except `.agents`, even when `real_home` has no `.agents` directory.
///
/// Used by harnesses whose session directory naming depends on `$HOME` (such as `omp`), so
/// managed turns never flip between relative (`-Projects`) and absolute (`--Users-...-Projects--`)
/// session folder encodings across hosts or when `.agents` appears or disappears.
///
/// Returns `Ok(None)` only when `real_home` already resolves to `target_home`.
pub fn project_home_always_without_agents(
    real_home: &Path,
    target_home: &Path,
) -> Result<Option<PathBuf>, String> {
    if real_home == target_home
        || real_home
            .canonicalize()
            .ok()
            .zip(target_home.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
    {
        return Ok(None);
    }
    std::fs::create_dir_all(target_home)
        .map_err(|e| format!("cannot create isolated home {}: {e}", target_home.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(target_home, std::fs::Permissions::from_mode(0o700));
    }
    // Remove any stale shielded entry if retrying into an existing turn folder.
    for shielded in UNBUNDLED_SHIELDED_HOME_ENTRIES {
        let path = target_home.join(shielded);
        if path.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir_all(&path));
        }
    }
    let entries = std::fs::read_dir(real_home)
        .map_err(|e| format!("cannot read home {}: {e}", real_home.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(name_str) = name.to_str()
            && UNBUNDLED_SHIELDED_HOME_ENTRIES.contains(&name_str)
        {
            continue;
        }
        let src = entry.path();
        if src == target_home {
            continue;
        }
        let dst = target_home.join(&name);
        // Never self-nest if target_home lives inside real_home and already shares this top-level dir:
        // symlinking e.g. `.config -> /Users/aram/.config` is safe and mirrors steery-bundles.
        symlink_replace(&src, &dst)?;
    }
    Ok(Some(target_home.to_path_buf()))
}

/// Idempotently create a symlink at `dst` pointing to `src`, replacing any existing file,
/// symlink, or directory at `dst`.
pub fn symlink_replace(src: &Path, dst: &Path) -> Result<(), String> {
    if dst.symlink_metadata().is_ok() {
        std::fs::remove_file(dst)
            .or_else(|_| std::fs::remove_dir_all(dst))
            .map_err(|e| format!("cannot replace {}: {e}", dst.display()))?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst)
        .map_err(|e| format!("cannot link {} -> {}: {e}", dst.display(), src.display()))?;
    #[cfg(not(unix))]
    let _ = (src, dst);
    Ok(())
}

/// Return whether `name` is a canonical 36-char hyphenated UUID (`8-4-4-4-12` hex digits).
fn is_uuid_dir_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

/// Discover every per-workspace managed session-state directory `<config>/session-state/<uuid>/<rel>`
/// whose workspace folder is a valid UUID and whose path segments below `<config>/session-state`
/// are real directories (never symlinks). Returns `(canonical_dirs, complete)`.
pub fn workspace_state_dirs(config: &Path, rel: &str) -> (Vec<PathBuf>, bool) {
    let base = config.join("session-state");
    let mut dirs = Vec::new();
    let mut complete = true;
    match std::fs::read_dir(&base) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    complete = false;
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    complete = false;
                    continue;
                };
                if !kind.is_dir() {
                    continue;
                }
                let workspace = entry.path();
                if !workspace
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_uuid_dir_name)
                {
                    continue;
                }
                let target = workspace.join(rel);
                if target
                    .ancestors()
                    .take_while(|dir| *dir != workspace)
                    .all(|dir| dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
                    && let Ok(canon) = target.canonicalize()
                {
                    dirs.push(canon);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => complete = false,
    }
    dirs.sort();
    dirs.dedup();
    (dirs, complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_bundle_spec_helpers_always_include_agents_and_ambient_excludes() {
        let shields = shield_home_paths(&[".codex"]);
        assert_eq!(shields, vec![".codex", ".agents"]);

        let dedup = shield_home_paths(&[".omp", ".agents"]);
        assert_eq!(dedup, vec![".omp", ".agents"]);

        let excludes = exclude_globs(&["sessions/", "skills/", "*.log"]);
        assert!(excludes.contains(&"sessions/".to_owned()));
        assert!(excludes.contains(&"skills/".to_owned()));
        assert!(excludes.contains(&"AGENTS.md".to_owned()));
        assert!(excludes.contains(&"mcp.json".to_owned()));
        assert!(excludes.contains(&".mcp.json".to_owned()));
        assert_eq!(
            excludes.iter().filter(|g| g.as_str() == "skills/").count(),
            1,
            "duplicate excludes are collapsed"
        );
        assert!(
            excludes.iter().all(|g| !g.contains("**")),
            "exclude globs must stay simple dir/ or filename globs"
        );

        let scrubbed = multi_provider_scrub_env(&["ANTHROPIC_API_KEY", "PI_CONFIG_DIR"]);
        for required in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_OAUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_VERTEX_BASE_URL",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_FOUNDRY_BASE_URL",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_ORG_ID",
            "OPENAI_PROJECT",
            "AZURE_OPENAI_API_KEY",
            "AZURE_OPENAI_BASE_URL",
            "AZURE_OPENAI_ENDPOINT",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_GEMINI_BASE_URL",
            "GOOGLE_VERTEX_BASE_URL",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_CLOUD_ACCESS_TOKEN",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_OMP_GATEWAY_HEADER",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_URL",
            "STEERY_PI_GATEWAY_HEADER",
            "XAI_API_KEY",
            "GROQ_API_KEY",
            "MISTRAL_API_KEY",
            "CEREBRAS_API_KEY",
            "PI_CONFIG_DIR",
        ] {
            assert!(
                scrubbed.iter().any(|v| v == required),
                "missing {required} from multi_provider_scrub_env"
            );
        }
        assert_eq!(
            scrubbed
                .iter()
                .filter(|v| v.as_str() == "ANTHROPIC_API_KEY")
                .count(),
            1,
            "duplicate scrub_env entries are collapsed"
        );
        for slice in [
            scrub_env(ANTHROPIC_SCRUB_ENV, &["CLAUDE_SECURESTORAGE_CONFIG_DIR"]),
            scrub_env(OPENAI_SCRUB_ENV, &["CODEX_API_KEY"]),
            scrub_env(GOOGLE_SCRUB_ENV, &[]),
            scrubbed.clone(),
        ] {
            assert!(
                slice.iter().all(|v| {
                    !v.is_empty()
                        && v.bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                }),
                "every scrub_env name must be a valid uppercase env var"
            );
            for shared in SHARED_SCRUB_ENV {
                assert!(
                    slice.iter().any(|v| v == shared),
                    "every bundle scrub_env must include {shared}"
                );
            }
            for preserved in [
                "PI_CODING_AGENT_DIR",
                "HOME",
                "PATH",
                "GITHUB_TOKEN",
                "AWS_ACCESS_KEY_ID",
                "AWS_PROFILE",
                "STEERY_STARTED",
                "STEERY_CONFIG_DIR",
            ] {
                assert!(
                    !slice.iter().any(|v| v == preserved),
                    "must not scrub {preserved}"
                );
            }
        }
    }

    #[test]
    fn project_home_without_agents_strips_dot_agents_and_is_noop_when_absent() {
        let base = std::env::temp_dir().join(format!("steery-iso-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        let projected = base.join("turn/home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join(".gitconfig"), "[user]\n").unwrap();

        // Without `.agents`, returns None (e.g. bundled projected home).
        assert_eq!(project_home_without_agents(&real, &projected).unwrap(), None);
        assert!(!projected.exists());

        // With `.agents`, projects every other entry and omits `.agents`.
        std::fs::create_dir_all(real.join(".agents/skills/foo")).unwrap();
        std::fs::write(real.join(".agents/AGENTS.md"), "rules").unwrap();
        let out = project_home_without_agents(&real, &projected)
            .unwrap()
            .expect("projected home created");
        assert_eq!(out, projected);
        assert!(out.join(".gitconfig").symlink_metadata().is_ok());
        assert!(out.join(".agents").symlink_metadata().is_err());

        // Idempotent across retries.
        let again = project_home_without_agents(&real, &projected)
            .unwrap()
            .expect("projected home reused");
        assert_eq!(again, projected);
        assert!(again.join(".agents").symlink_metadata().is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn project_home_always_without_agents_projects_even_when_dot_agents_absent() {
        let base = std::env::temp_dir().join(format!(
            "steery-iso-home-always-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        let projected = base.join("turn/home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join(".gitconfig"), "[user]\n").unwrap();

        let out = project_home_always_without_agents(&real, &projected)
            .unwrap()
            .expect("projected home created even without .agents");
        assert_eq!(out, projected);
        assert!(out.join(".gitconfig").symlink_metadata().is_ok());

        // No-op when real_home is already target_home.
        assert_eq!(
            project_home_always_without_agents(&projected, &projected).unwrap(),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

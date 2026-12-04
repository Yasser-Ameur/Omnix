//! Builds the provider map the router dispatches against:
//! `anthropic`, `openai` and `deepseek` register only when a key resolves, `local`
//! always registers since it needs none.

use std::collections::BTreeMap;
use std::path::PathBuf;

use omnix::process::Stall;
use omnix::providers::Provider;
use omnix::providers::anthropic::AnthropicProvider;
use omnix::providers::claude_code::ClaudeCodeProvider;
use omnix::providers::codex::CodexProvider;
use omnix::providers::deepseek::DeepSeekProvider;
use omnix::providers::local::LocalProvider;
use omnix::providers::openai::OpenAiProvider;

use crate::config::Config;
use crate::keys;

/// A credential store read failing outright (no secret service on this
/// machine, not merely "no entry") is not this provider's key existing; it
/// is treated the same as no key, with a note on stderr, so a run that
/// never needed the missing provider is not blocked by it.
fn resolve_or_warn(provider: &str) -> Option<String> {
    match keys::resolve(provider) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("warning: {provider} key lookup failed, treating as no key: {e:#}");
            None
        }
    }
}

/// Every provider key this process has read or stored, never shrinking: a
/// failed credential store read later (the status probe's) must not unmask a
/// key an earlier one found.
static KEYS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Adds `value` to the secrets a command's output is masked of
/// (`omnix::process::secret_values`): `build_with` for the keys it resolves,
/// `desk::setup_key` for one stored while the server runs.
pub fn remember_secret(value: &str) {
    KEYS.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(value.to_string());
}

/// Hands the library the app's secrets, asked on every command: the keys
/// above and the live claude environment's secret-named values (a token
/// pasted through `POST /login/claude_code/token` or a hand edit
/// `reseed_claude_env` picked up), not a copy taken at boot. Other names in
/// `[providers.claude_code.env]` (a base URL, a config path) are not secrets.
/// The secret-named values of `[providers.codex.env]` are remembered
/// (`remember_secret`) rather than followed: the running codex provider keeps
/// spawning children with the value it was built with, so a value a later
/// build no longer sees must stay masked.
pub(crate) fn install_masking(cfg: &Config) {
    let env = crate::account::claude_env(cfg);
    for (_, value) in
        (cfg.providers.codex.env.iter()).filter(|(name, _)| omnix::process::is_secret_name(name))
    {
        remember_secret(value);
    }
    omnix::process::set_secret_source(std::sync::Arc::new(move || {
        let mut values: Vec<String> = KEYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect();
        values.extend(
            env.read()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter(|(name, _)| omnix::process::is_secret_name(name))
                .map(|(_, value)| value.clone()),
        );
        values
    }));
}

pub fn build(cfg: &Config) -> anyhow::Result<BTreeMap<String, Box<dyn Provider>>> {
    build_with(cfg, None)
}

/// [`build`], with the two CLI transports' runs watched by `stall`
/// (`omnix serve`'s silence watchdog).
pub fn build_with(
    cfg: &Config,
    stall: Option<Stall>,
) -> anyhow::Result<BTreeMap<String, Box<dyn Provider>>> {
    let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    install_masking(cfg);
    if let Some(key) = resolve_or_warn("anthropic") {
        remember_secret(&key);
        providers.insert(
            "anthropic".into(),
            Box::new(AnthropicProvider::new(
                cfg.providers.anthropic.base_url.clone(),
                key,
            )),
        );
    }
    if let Some(key) = resolve_or_warn("openai") {
        remember_secret(&key);
        providers.insert(
            "openai".into(),
            Box::new(OpenAiProvider::new(
                cfg.providers.openai.base_url.clone(),
                key,
            )),
        );
    }
    if let Some(key) = resolve_or_warn("deepseek") {
        remember_secret(&key);
        providers.insert(
            "deepseek".into(),
            Box::new(DeepSeekProvider::new(
                cfg.providers.deepseek.base_url.clone(),
                key,
            )),
        );
    }
    let mut local = LocalProvider::new(cfg.providers.local.base_url.clone());
    local.keep_alive = cfg.providers.local.keep_alive.clone();
    local.bearer = resolve_or_warn("local");
    if let Some(bearer) = &local.bearer {
        remember_secret(bearer);
    }
    providers.insert("local".into(), Box::new(local));

    // The two subscription transports (`docs/omnix.md` 4.3, ADR-46): only
    // registered once `omnix setup claude_code`/`omnix setup codex` has
    // found and recorded a binary. Each starts with this process's own
    // current directory as its default `cwd` and the `default` permission
    // mode; a server session narrows both per turn through
    // `ClaudeCodeProvider::configure_session` (`apps/omnix/src/turn.rs`),
    // as `omnix run` does with its own cwd and the settings' `defaultMode`
    // (`commands.rs`'s `workspace_turn`).
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Some(binary) = &cfg.providers.claude_code.binary {
        providers.insert(
            "claude_code".into(),
            Box::new({
                let p = ClaudeCodeProvider::new(binary.clone(), cwd.clone())
                    .with_env(crate::account::claude_env(cfg));
                match &stall {
                    Some(stall) => p.with_stall(stall.clone()),
                    None => p,
                }
            }),
        );
    }
    if let Some(binary) = &cfg.providers.codex.binary {
        providers.insert(
            "codex".into(),
            Box::new({
                // `[providers.codex.env]`: what every `codex` child gets, and
                // where its `CODEX_HOME` points the rollout reader too.
                let env = std::sync::Arc::new(std::sync::RwLock::new(
                    cfg.providers.codex.env.clone().into_iter().collect(),
                ));
                let p = CodexProvider::new(binary.clone(), cwd.clone()).with_env(env);
                match stall {
                    Some(stall) => p.with_stall(stall),
                    None => p,
                }
            }),
        );
    }
    Ok(providers)
}

/// Held by a test that reads or changes the process-wide secret list.
#[cfg(test)]
pub(crate) static TEST_SECRETS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// The live claude environment feeds the masking, secret
    /// named values only, and a token that arrives while the server runs
    /// (a reseed, as `POST /login/claude_code/token` and a hand edit do) is
    /// masked at once.
    #[test]
    fn the_masking_follows_the_live_claude_environment_by_secret_name() {
        let _one = TEST_SECRETS.lock().unwrap_or_else(|p| p.into_inner());
        // The live claude environment is process wide: the login tests'
        // lane keeps a logout test's token from being reseeded away here.
        let _env = crate::account::CLAUDE_ENV_LANE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cfg = Config::default();
        cfg.providers.claude_code.env.insert(
            "ANTHROPIC_BASE_URL".into(),
            "https://gateway.example.com/v1".into(),
        );
        cfg.providers.claude_code.env.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-first".into(),
        );
        crate::account::reseed_claude_env(&cfg);
        install_masking(&cfg);
        let seen = omnix::process::secret_values();
        assert!(seen.contains(&"sk-ant-oat01-first".to_string()));
        assert!(!seen.iter().any(|v| v.contains("gateway.example.com")));
        cfg.providers.claude_code.env.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-pasted".into(),
        );
        crate::account::reseed_claude_env(&cfg);
        let seen = omnix::process::secret_values();
        assert!(seen.contains(&"sk-ant-oat01-pasted".to_string()));
        assert!(!seen.contains(&"sk-ant-oat01-first".to_string()));
        cfg.providers.claude_code.env.clear();
        crate::account::reseed_claude_env(&cfg);
    }

    /// `[providers.codex.env]` feeds the masking as the claude table does:
    /// secret named values only.
    #[test]
    fn the_masking_includes_the_codex_env_by_secret_name() {
        let _one = TEST_SECRETS.lock().unwrap_or_else(|p| p.into_inner());
        let mut cfg = Config::default();
        cfg.providers
            .codex
            .env
            .insert("CODEX_HOME".into(), "/scratch/codex-home".into());
        cfg.providers
            .codex
            .env
            .insert("OPENAI_API_KEY".into(), "sk-codex-env-secret".into());
        install_masking(&cfg);
        let seen = omnix::process::secret_values();
        assert!(seen.contains(&"sk-codex-env-secret".to_string()));
        assert!(!seen.iter().any(|v| v.contains("codex-home")));
        install_masking(&Config::default());
    }

    /// A codex env secret a sign in or sign out hands its CLI is masked
    /// even when no build has seen it (a config edited while serving).
    #[test]
    fn a_codex_env_secret_a_sign_in_reads_is_masked() {
        let _one = TEST_SECRETS.lock().unwrap_or_else(|p| p.into_inner());
        install_masking(&Config::default());
        let mut cfg = Config::default();
        cfg.providers
            .codex
            .env
            .insert("OPENAI_API_KEY".into(), "sk-codex-signin-secret".into());
        crate::account::env_of(&cfg, "codex");
        assert!(omnix::process::secret_values().contains(&"sk-codex-signin-secret".to_string()));
    }

    /// A codex env secret a running provider still spawns children with
    /// stays masked after a rebuild from an edited config, as a remembered
    /// key does.
    #[test]
    fn an_old_codex_env_secret_stays_masked_after_a_rebuild() {
        let _one = TEST_SECRETS.lock().unwrap_or_else(|p| p.into_inner());
        let with = |secret: &str| {
            let mut cfg = Config::default();
            cfg.providers
                .codex
                .env
                .insert("OPENAI_API_KEY".into(), secret.into());
            cfg
        };
        install_masking(&with("sk-old-codex-secret"));
        install_masking(&with("sk-new-codex-secret"));
        let seen = omnix::process::secret_values();
        assert!(
            seen.contains(&"sk-old-codex-secret".to_string()),
            "old secret dropped from masking after a rebuild: {seen:?}"
        );
        assert!(seen.contains(&"sk-new-codex-secret".to_string()));
    }

    /// A key remembered stays masked: a later build that finds no key (a
    /// credential store read failing) shrinks nothing.
    #[test]
    fn a_remembered_key_is_never_forgotten() {
        let _one = TEST_SECRETS.lock().unwrap_or_else(|p| p.into_inner());
        install_masking(&Config::default());
        remember_secret("sk-remembered-0001");
        let _ = build(&Config::default());
        assert!(omnix::process::secret_values().contains(&"sk-remembered-0001".to_string()));
    }

    /// A config naming both subscription binaries constructs both
    /// providers, keyed by the same ids a route's `provider` field names
    /// (`docs/omnix.md` 4.3); leaving either `binary` unset (the default)
    /// leaves that provider out entirely, same as an unconfigured API key.
    #[test]
    fn a_sample_config_registers_both_subscription_providers_when_a_binary_is_named() {
        let mut cfg = Config::default();
        cfg.providers.claude_code.binary = Some("claude".into());
        cfg.providers.codex.binary = Some("codex".into());
        let providers = build(&cfg).unwrap();
        assert!(providers.contains_key("claude_code"));
        assert!(providers.contains_key("codex"));
        assert_eq!(providers.get("claude_code").unwrap().id(), "claude_code");
        assert_eq!(providers.get("codex").unwrap().id(), "codex");
    }

    /// `[providers.codex.env]` reaches the provider
    /// `build` registers, so a `CODEX_HOME` set there is where the rollout
    /// reader looks (the scratch home's rollout is read; the platform home
    /// holds no such thread). The fake CLI is named by its absolute path,
    /// never found through PATH.
    #[test]
    fn the_codex_env_table_reaches_the_provider_and_its_rollout_reader() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-11-05T22-19-57-thread-env.jsonl"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":25.0,\"window_minutes\":300}}}}\n",
        )
        .unwrap();
        let bin = if cfg!(windows) {
            let bin = dir.path().join("fake_codex.bat");
            std::fs::write(
                &bin,
                "@echo off\r\nfindstr \"^\" >nul\r\necho {\"type\":\"thread.started\",\"thread_id\":\"thread-env\"}\r\necho {\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\r\n",
            )
            .unwrap();
            bin
        } else {
            let bin = dir.path().join("fake_codex.sh");
            std::fs::write(
                &bin,
                "#!/bin/sh\ncat > /dev/null\necho '{\"type\":\"thread.started\",\"thread_id\":\"thread-env\"}'\necho '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            // A script just written can still be busy for the fork of a
            // parallel test (ETXTBSY): give it a moment, as `turn.rs` does.
            std::thread::sleep(std::time::Duration::from_millis(200));
            bin
        };
        let mut cfg = Config::default();
        cfg.providers.codex.binary = Some(bin.display().to_string());
        cfg.providers
            .codex
            .env
            .insert("CODEX_HOME".into(), home.display().to_string());
        let providers = build(&cfg).unwrap();
        let mut seen = Vec::new();
        providers["codex"]
            .stream(
                &omnix::model::Request {
                    messages: vec![omnix::model::Message {
                        role: omnix::model::Role::User,
                        content: vec![omnix::model::Block::Text { text: "go".into() }],
                    }],
                    cache_key: Some("registry-env".into()),
                    ..Default::default()
                },
                &mut |ev| {
                    if let omnix::model::StreamEvent::RateLimit(v) = ev {
                        seen.push(v);
                    }
                },
            )
            .unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0]["utilization"], 0.25);
    }

    #[test]
    fn neither_subscription_provider_registers_with_no_binary_configured() {
        let cfg = Config::default();
        let providers = build(&cfg).unwrap();
        assert!(!providers.contains_key("claude_code"));
        assert!(!providers.contains_key("codex"));
        // `local` always registers (it needs no key); the other two need a
        // credential store lookup this sandbox may or may not answer, so
        // this test names only what a bare default config always yields.
        assert!(providers.contains_key("local"));
    }
}

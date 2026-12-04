//! `~/.omnix/config.toml`. A missing file reads as `Config::default()`: one
//! `default` route on `anthropic`/`claude-sonnet-5` at effort medium, the
//! vendors' published base URLs, and Ollama's default port for `local`.
//! Candidates and prices reuse `omnix::router::{Route, Candidate}` and
//! `omnix::prices::Price` directly rather than shadowing them with app-only
//! copies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use omnix::prices::Price;
use omnix::router::{Candidate, Route};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub providers: Providers,
    #[serde(default = "default_routes")]
    pub routes: BTreeMap<String, Route>,
    pub prices: BTreeMap<String, Price>,
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub dictation: DictationConfig,
    #[serde(default, skip_serializing_if = "BrainConfig::is_unset")]
    pub brain: BrainConfig,
    #[serde(default)]
    pub computer: ComputerConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// `[presets.<name>]`: a saved model and effort that
    /// `POST /sessions/{id}/turns` names by `preset`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub presets: BTreeMap<String, Preset>,
    #[serde(default, skip_serializing_if = "CompactConfig::is_unset")]
    pub compact: CompactConfig,
    /// `[packs.omnix.compact]`, the name older configs gave `[compact]`:
    /// read so they still load, moved to `[compact]` by `load`, never
    /// written.
    #[serde(default, skip_serializing)]
    pub(crate) packs: LegacyPacks,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LegacyPacks {
    omnix: LegacyOmnix,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LegacyOmnix {
    compact: CompactConfig,
}

/// `[compact]`: when the loop clears old tool results
/// (`clear_percent`, 60 by default) and when a resume asks for a summary
/// (`compact_percent`, 70) as a percent of the picked candidate's window.
/// The two keys here apply to every candidate;
/// `[compact.candidates."<provider>/<model>"]` overrides them
/// for one. Each pair, once a missing half is filled from
/// the level above, lies in 30 to 95 with clear below compact
/// (`omnix::compact::validate`), or the config does not load.
/// `compact_percent` moves when a resume or overflow asks for a summary on
/// every provider. `clear_percent` moves Anthropic's server side
/// `context_management` trigger only (`providers::anthropic`); no other
/// provider clears tool results by a window percent, so it does nothing for
/// them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_percent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_percent: Option<u64>,
    /// Compact an own-loop session once after a turn
    /// ends past `compact_percent`, so the next turn never starts with the
    /// pause (Claude Code's "Idle compaction"). Absent reads as true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
    pub candidates: BTreeMap<String, CompactEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_percent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_percent: Option<u64>,
}

/// The `compact` key of `config.toml` (or an older config's `packs`,
/// `packs.omnix` or `packs.omnix.compact`) holds a value that is not a
/// table, so the switch cannot be written there without losing it.
#[derive(Debug)]
pub struct NotATable(pub String);

impl std::fmt::Display for NotATable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "config.toml's `{}` is not a table", self.0)
    }
}

impl std::error::Error for NotATable {}

/// Writes `[compact] idle` into `<home>/config.toml`, every other key kept
/// (comments and layout are not, as the token write's), through a
/// temporary file renamed over it. An older config's `[packs.omnix.compact]`
/// moves to `[compact]` first, so its other keys stay in force. The caller
/// holds `account::config_lock`.
pub fn write_idle_compact(home: &Path, on: bool) -> Result<()> {
    let path = home.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    if !table.contains_key("compact")
        && let Some(packs) = table.get_mut("packs")
    {
        let packs = packs
            .as_table_mut()
            .ok_or_else(|| NotATable("packs".into()))?;
        if let Some(omnix) = packs.get_mut("omnix") {
            let omnix = omnix
                .as_table_mut()
                .ok_or_else(|| NotATable("packs.omnix".into()))?;
            if let Some(old) = omnix.get("compact") {
                if !old.is_table() {
                    return Err(NotATable("packs.omnix.compact".into()).into());
                }
                let old = omnix.remove("compact").expect("checked above");
                if omnix.is_empty() {
                    packs.remove("omnix");
                }
                if packs.is_empty() {
                    table.remove("packs");
                }
                table.insert("compact".into(), old);
            }
        }
    }
    let at = table
        .entry("compact")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| NotATable("compact".into()))?;
    at.insert("idle".into(), toml::Value::Boolean(on));
    let out = toml::to_string_pretty(&table).context("serialise config.toml")?;
    std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    let tmp = home.join(format!("config.toml.{}.idle.tmp", std::process::id()));
    std::fs::write(&tmp, out).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("replace {}", path.display()))
}

impl CompactConfig {
    /// No key is written: the table is left out of a saved config.
    pub fn is_unset(&self) -> bool {
        self.clear_percent.is_none()
            && self.compact_percent.is_none()
            && self.idle.is_none()
            && self.candidates.is_empty()
    }

    /// Whether idle compaction is on: `idle`, true when unset.
    pub fn idle_on(&self) -> bool {
        self.idle.unwrap_or(true)
    }

    /// The pairs this table sets: `None` for the shared one when neither
    /// shared key is written, and one per named candidate.
    pub fn resolve(
        &self,
    ) -> Result<(
        Option<omnix::compact::Thresholds>,
        BTreeMap<String, omnix::compact::Thresholds>,
    )> {
        let base = omnix::compact::Thresholds::default();
        let pair = |what: &str,
                    parent: omnix::compact::Thresholds,
                    clear: Option<u64>,
                    compact: Option<u64>| {
            let t = omnix::compact::Thresholds {
                clear_percent: clear.unwrap_or(parent.clear_percent),
                compact_percent: compact.unwrap_or(parent.compact_percent),
            };
            let unset = match (clear, compact) {
                (None, _) => format!(
                    "; clear_percent was not set, so the level above's {} applies",
                    parent.clear_percent
                ),
                (_, None) => format!(
                    "; compact_percent was not set, so the level above's {} applies",
                    parent.compact_percent
                ),
                _ => String::new(),
            };
            omnix::compact::validate(t.clear_percent, t.compact_percent)
                .map_err(|e| anyhow::anyhow!("[compact{what}] {e}{unset}"))?;
            Ok::<_, anyhow::Error>(t)
        };
        let shared = (self.clear_percent.is_some() || self.compact_percent.is_some())
            .then(|| pair("", base, self.clear_percent, self.compact_percent))
            .transpose()?;
        let parent = shared.unwrap_or(base);
        let mut each = BTreeMap::new();
        for (key, e) in &self.candidates {
            each.insert(
                key.clone(),
                pair(
                    &format!(".candidates.\"{key}\""),
                    parent,
                    e.clear_percent,
                    e.compact_percent,
                )?,
            );
        }
        Ok((shared, each))
    }

    /// Hands the resolved pairs to the library for this process.
    pub fn install(&self) -> Result<()> {
        let (all, each) = self.resolve()?;
        omnix::compact::install(all, each);
        Ok(())
    }
}

/// One `[presets.<name>]`: the model a turn runs on, its effort, and the
/// capability whose sessions may name it (any, when unset).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub capability: Option<String>,
}

/// `[permissions]` (`docs/omnix.md` 4.8): what auto mode's
/// classifier may spend per turn, `auto_budget_usd_per_turn` dollars and
/// `auto_max_calls_per_turn` model calls; past either a call asks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionsConfig {
    pub auto_budget_usd_per_turn: f64,
    pub auto_max_calls_per_turn: u32,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        let limits = omnix::conventions::auto::Limits::default();
        PermissionsConfig {
            auto_budget_usd_per_turn: limits.budget_usd,
            auto_max_calls_per_turn: limits.max_calls,
        }
    }
}

/// `[tools]` (`docs/omnix.md` 4.5): `env_allow` names
/// the variables a command or hook child keeps although they look like a
/// secret (`omnix::process::is_secret_name`: `*_API_KEY`, `*_TOKEN`,
/// `*_SECRET`, `*_PASSWORD` and the like), which every other child loses
/// (`omnix::process::scrub_env`). Empty by default.
/// `job_timeout_secs` is how long a `run_command {background: true}` job
/// may run before its tree is killed, 1800 (Claude Code's background
/// shell) by default; a call's own `timeout_secs` overrides it.
/// `mcp_env_allow` names the variables a project or
/// local MCP server's remote url and headers may expand; empty by default,
/// apart from `env_allow` (`omnix::conventions::mcp::set_remote_env_allow`).
/// `profiles` names a route's tool profile, `full` (the
/// default) or `minimal` (`run_command` and `apply_patch` alone,
/// `omnix::tools::Profile`), keyed by the route's capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub env_allow: Vec<String>,
    pub mcp_env_allow: Vec<String>,
    pub job_timeout_secs: u64,
    pub profiles: BTreeMap<String, String>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        ToolsConfig {
            env_allow: Vec::new(),
            mcp_env_allow: Vec::new(),
            job_timeout_secs: 1800,
            profiles: BTreeMap::new(),
        }
    }
}

impl ToolsConfig {
    /// The tool profile `capability`'s route runs with: its own entry,
    /// else `full`. A word no profile names is an error, never read as
    /// `full`, so a typo cannot hand a benchmark the whole tool set.
    pub fn profile(&self, capability: &str) -> Result<omnix::tools::Profile> {
        match self.profiles.get(capability) {
            None => Ok(omnix::tools::Profile::Full),
            Some(word) => omnix::tools::Profile::parse(word).with_context(|| {
                format!(
                    "[tools.profiles] {capability} = \"{word}\" is not a profile (full, minimal)"
                )
            }),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            providers: Providers::default(),
            routes: default_routes(),
            prices: BTreeMap::new(),
            cooldown_secs: default_cooldown_secs(),
            server: ServerConfig::default(),
            dictation: DictationConfig::default(),
            brain: BrainConfig::default(),
            computer: ComputerConfig::default(),
            browser: BrowserConfig::default(),
            agents: AgentsConfig::default(),
            tools: ToolsConfig::default(),
            permissions: PermissionsConfig::default(),
            presets: BTreeMap::new(),
            compact: CompactConfig::default(),
            packs: LegacyPacks::default(),
        }
    }
}

/// `[computer]` (`docs/omnix.md` 4.16): off until the user turns it on
/// (`omnix setup computer --enable`), then one tier per app the session may
/// act in, keyed by a substring of that app's window title (`omnix setup
/// computer --app "<title>=<tier>"`), tier one of `view`, `click`, `full`.
/// A window matching no key here gets no tier at all: every action on it
/// parks (`omnix::tools::computer::ComputerTools`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ComputerConfig {
    pub enabled: bool,
    pub apps: BTreeMap<String, String>,
}

/// `[agents]` (`docs/omnix.md` 4.16): how many child agents
/// may run at once, `max_children` under one session and `max_total` on
/// the whole server, counting only children whose turn runs or waits on a
/// decision. Read at each spawn, so an edit holds from the next one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    pub max_children: usize,
    pub max_total: usize,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        AgentsConfig {
            max_children: 4,
            max_total: 16,
        }
    }
}

/// `[browser]` (`docs/omnix.md` 4.16, ADR-47): whether the browser tool set
/// is offered on a session at all, and the origins allowed to navigate to
/// without asking, once per origin per session otherwise. `enabled` defaults
/// to false until `setup browser` has installed the sidecar; `setup` then
/// flips it to true itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    pub enabled: bool,
    pub allow_origins: Vec<String>,
    /// Minutes the sidecar may sit idle before `omnix serve` drops it; the
    /// next browser tool call starts a fresh one.
    #[serde(default = "default_browser_idle_minutes")]
    pub idle_minutes: u64,
    /// The `node` binary `setup browser` resolved and installed the sidecar
    /// with (`browser_sidecar::find_node`'s rule): a path once resolved, so
    /// a live session never re-searches PATH or fnm on every turn.
    #[serde(default = "default_browser_node")]
    pub node: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        BrowserConfig {
            enabled: false,
            allow_origins: Vec::new(),
            idle_minutes: default_browser_idle_minutes(),
            node: default_browser_node(),
        }
    }
}

fn default_browser_node() -> String {
    "node".into()
}

fn default_browser_idle_minutes() -> u64 {
    10
}

/// `[brain]`, an optional connector to a notes folder: `workspace` names a
/// folder holding `_second_brain/recall.py` and `_second_brain/remember.py`,
/// and a session then offers the `recall` and `remember` tools that run
/// them (`omnix::tools::brain`) with the interpreter `python` names. Unset
/// (the default) offers neither, and a saved config leaves the table out.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BrainConfig {
    pub workspace: Option<PathBuf>,
    /// The interpreter the scripts run with, a name on PATH or a path;
    /// `python` when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
}

impl BrainConfig {
    pub const DEFAULT_PYTHON: &'static str = "python";

    fn is_unset(&self) -> bool {
        self.workspace.is_none() && self.python.is_none()
    }

    /// The interpreter the notes scripts run with.
    pub fn python(&self) -> &str {
        self.python.as_deref().unwrap_or(Self::DEFAULT_PYTHON)
    }
}

/// `[dictation]` (`docs/omnix.md` 4.13): which engine `omnix setup dictation`
/// wrote, the endpoint it reaches (the local `whisper-server`'s URL; unused
/// for `openai`, whose key lives in the credential store like every other
/// provider), and the terminal key that arms and holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub engine: String,
    pub url: Option<String>,
    pub key: String,
}

impl Default for DictationConfig {
    fn default() -> Self {
        DictationConfig {
            engine: "none".into(),
            url: None,
            key: "F5".into(),
        }
    }
}

/// `omnix serve`'s own settings: loopback only, so there is no host to
/// configure, only the port (31339) and the origins a browser-based client
/// is allowed to call from (`docs/omnix.md` 4.10). The one listener off
/// loopback is
/// `[server.remote]`'s, off unless asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub port: u16,
    pub origins: Vec<String>,
    /// The phone listener (`remote.rs`, `docs/omnix.md` 4.10 "Remote").
    pub remote: RemoteConfig,
    /// Seconds a `claude_code` or `codex` turn's CLI may write no stdout
    /// line before the session log gets a `turn.stalled` item; 0 never.
    pub stall_warn_secs: u64,
    /// Seconds of such silence after which the CLI's tree is killed and
    /// the turn fails; 0 never, the default, since one long command inside
    /// the CLI prints nothing until it ends.
    pub stall_kill_secs: u64,
    /// How many parallel safe tool calls of one batch the own loop runs at
    /// once (`omnix::run::set_max_parallel_tools`); 4 by default.
    pub max_parallel_tools: usize,
    /// A turn whose every candidate is held by a usage or
    /// rate limit waits for the soonest reset and goes on (`turn.waiting`),
    /// rather than failing; off by default, since a plan window can be
    /// hours.
    pub wait_for_limits: bool,
    /// Minutes a `claude_code` or `codex` session may
    /// sit idle before a client asks to resume it (the row's
    /// `resume_warn_at`); 0 never. 60 by default.
    pub resume_warn_mins: u64,
    /// The last turn's input and cache read tokens
    /// above which an idle session is worth the warning; 50000 by default.
    pub resume_warn_tokens: u64,
    /// At boot, archived and unpinned run folders idle for more
    /// than this many days are deleted, oldest first; 0 never. 90 by default.
    /// `keep_bytes` below also acts on families younger than this.
    pub keep_days: u64,
    /// At boot, once `<home>/runs` is over this many bytes, the
    /// same kind of folder goes oldest first until it is not; 0 no cap. It
    /// is joined to `keep_days` with "or": a family younger than
    /// `keep_days` may go to fit the cap, but never one touched within the
    /// last day or since the server started.
    pub keep_bytes: u64,
    /// `usage_guard = { jump_percent = 25, window_secs = 120 }`.
    /// Absent (the default), nothing is watched, logged or parked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_guard: Option<UsageGuardConfig>,
}

/// `[server] usage_guard`, on plan windows only (`five_hour`, `seven_day*`):
/// a turn parks on an approval when one window rises more than
/// `jump_percent` points inside `window_secs` while the turn's weighted
/// tokens (input, output and both cache kinds) are under `max_tokens` or
/// unknown; a new turn asks first once a window is at `hold_percent` and asks
/// harder at `refuse_percent` (a yes starts that one turn).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageGuardConfig {
    pub jump_percent: f64,
    pub window_secs: i64,
    pub max_tokens: u64,
    pub hold_percent: f64,
    pub refuse_percent: f64,
}

impl UsageGuardConfig {
    /// `0 <= hold_percent <= refuse_percent <= 100`, `jump_percent` and
    /// `window_secs` above zero: an inverted pair would silently kill the
    /// hold, and a negative one would stop every turn.
    pub fn validate(&self) -> Result<(), String> {
        let ok = self.jump_percent > 0.0
            && self.jump_percent <= 100.0
            && self.window_secs > 0
            && 0.0 <= self.hold_percent
            && self.hold_percent <= self.refuse_percent
            && self.refuse_percent <= 100.0;
        if ok {
            Ok(())
        } else {
            Err(format!(
                "usage_guard needs 0 < jump_percent <= 100, window_secs > 0 and 0 <= hold_percent <= refuse_percent <= 100 (got jump_percent {}, window_secs {}, hold_percent {}, refuse_percent {})",
                self.jump_percent, self.window_secs, self.hold_percent, self.refuse_percent
            ))
        }
    }
}

impl Default for UsageGuardConfig {
    fn default() -> Self {
        UsageGuardConfig {
            jump_percent: 25.0,
            window_secs: 120,
            max_tokens: 100_000,
            hold_percent: 80.0,
            refuse_percent: 95.0,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            port: 31339,
            origins: Vec::new(),
            remote: RemoteConfig::default(),
            stall_warn_secs: 3600,
            stall_kill_secs: 0,
            max_parallel_tools: omnix::run::DEFAULT_MAX_PARALLEL_TOOLS,
            wait_for_limits: false,
            resume_warn_mins: 60,
            resume_warn_tokens: 50_000,
            keep_days: 90,
            keep_bytes: 0,
            usage_guard: None,
        }
    }
}

/// `[server.remote]`: the opt in listener a phone
/// reaches. `enabled` turns it on at every start, as `omnix serve
/// --Remote` does for one; `bind` is the address it listens on (empty:
/// this machine's LAN address); `port` 31340 unless set (0: any free one);
/// `plain` serves HTTP with no TLS, refused unless `bind` is loopback (an
/// `ssh -L` tunnel's end), a Tailscale address (`100.64.0.0/10`) or one of
/// `tunnels`, the addresses of WireGuard interfaces the user names.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub bind: String,
    pub port: u16,
    pub plain: bool,
    pub tunnels: Vec<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        RemoteConfig {
            enabled: false,
            bind: String::new(),
            port: 31340,
            plain: false,
            tunnels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Providers {
    #[serde(default = "default_anthropic")]
    pub anthropic: ProviderConfig,
    #[serde(default = "default_openai")]
    pub openai: ProviderConfig,
    #[serde(default = "default_local")]
    pub local: LocalConfig,
    #[serde(default = "default_deepseek")]
    pub deepseek: ProviderConfig,
    #[serde(default)]
    pub claude_code: ClaudeCodeConfig,
    #[serde(default)]
    pub codex: CodexConfig,
}

impl Default for Providers {
    fn default() -> Self {
        Providers {
            anthropic: default_anthropic(),
            openai: default_openai(),
            local: default_local(),
            deepseek: default_deepseek(),
            claude_code: ClaudeCodeConfig::default(),
            codex: CodexConfig::default(),
        }
    }
}

/// `[providers.claude_code]` (`docs/omnix.md` 4.3, ADR-46): the unmodified
/// `claude` binary `omnix setup claude_code` found, spending a Claude
/// subscription rather than an Anthropic API key. `None` (the default)
/// means `registry::build` never registers this provider, so a route that
/// names `claude_code` with no setup run fails the same way a route
/// naming an unconfigured `anthropic` does.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeCodeConfig {
    pub binary: Option<String>,
    /// `[providers.claude_code.env]`: variables every
    /// `claude` child gets, where `POST /login/claude_code/token` writes
    /// `CLAUDE_CODE_OAUTH_TOKEN`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// `[providers.codex]` (`docs/omnix.md` 4.3, ADR-46): the unmodified `codex`
/// binary `omnix setup codex` found, spending a ChatGPT subscription rather
/// than an OpenAI API key. Same "`None` means not registered" rule as
/// `ClaudeCodeConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexConfig {
    pub binary: Option<String>,
    /// `[providers.codex.env]`: variables every `codex`
    /// child gets, `CODEX_HOME` being the one that matters (a scratch or
    /// second account's home). The usage guard's rollout reader looks for
    /// the session files under the same home. Read when the providers are
    /// built, so a change needs a restart.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

// Field-level `#[serde(default)]`, not a struct-level one: the same
// `ProviderConfig` type backs both `anthropic` and `openai`, whose defaults
// differ, so the whole-section default lives on `Providers`'s fields
// (`default_anthropic`, `default_openai`) below, not on this type's own
// `Default` impl.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default)]
    pub base_url: String,
    /// `[providers.anthropic] server_fallbacks = true` asks the Messages
    /// API to rerun a refused request on its recommended fallback model
    /// (`fallbacks: "default"`, beta `server-side-fallback-2026-07-01`) on
    /// the models that take it. Off by default: no live server has checked
    /// it yet. Read by `omnix serve` only; ignored on any other provider.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_fallbacks: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub keep_alive: Option<String>,
}

fn default_anthropic() -> ProviderConfig {
    ProviderConfig {
        base_url: "https://api.anthropic.com".into(),
        server_fallbacks: false,
    }
}

fn default_openai() -> ProviderConfig {
    ProviderConfig {
        base_url: "https://api.openai.com".into(),
        server_fallbacks: false,
    }
}

/// DeepSeek's OpenAI format base URL; its Anthropic
/// format one, `https://api.deepseek.com/anthropic`, is not used.
fn default_deepseek() -> ProviderConfig {
    ProviderConfig {
        base_url: "https://api.deepseek.com".into(),
        server_fallbacks: false,
    }
}

fn default_local() -> LocalConfig {
    LocalConfig {
        base_url: "http://127.0.0.1:11434".into(),
        keep_alive: None,
    }
}

fn default_cooldown_secs() -> u64 {
    300
}

fn default_routes() -> BTreeMap<String, Route> {
    let mut routes = BTreeMap::new();
    routes.insert(
        "default".into(),
        Route {
            candidates: default_candidates("anthropic"),
            ..Default::default()
        },
    );
    routes
}

/// The one candidate a route nobody wrote gets: Sonnet 5.5
/// at effort medium, Claude Code's default for it. A candidate list is a
/// failover chain, so the other catalog models are offered for picking
/// through `GET /routes`' `models`, never written here as fallbacks a 429
/// would walk onto dearer models.
pub fn default_candidates(provider: &str) -> Vec<Candidate> {
    vec![Candidate {
        provider: provider.into(),
        model: omnix::providers::catalog::PLAN_MODELS[0].into(),
        effort: Some("medium".into()),
    }]
}

/// Whether `<home>/config.toml` itself names `[routes.default]`, rather than
/// `Config::load` filling in `default_routes`' built in one.
pub fn writes_default_route(home: &Path) -> Result<bool> {
    let path = home.join("config.toml");
    if !path.exists() {
        return Ok(false);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let value: toml::Table =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(value.get("routes").and_then(|r| r.get("default")).is_some())
}

impl Config {
    /// `Config::default()` when `<home>/config.toml` does not exist.
    pub fn load(home: &Path) -> Result<Config> {
        let path = home.join("config.toml");
        if !path.exists() {
            return Ok(Config::default());
        }
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        if cfg.compact.is_unset() {
            cfg.compact = std::mem::take(&mut cfg.packs.omnix.compact);
        }
        for route in cfg.tools.profiles.keys() {
            cfg.tools
                .profile(route)
                .with_context(|| format!("parse {}", path.display()))?;
        }
        cfg.compact
            .resolve()
            .with_context(|| format!("parse {}", path.display()))?;
        if let Some(guard) = &cfg.server.usage_guard {
            guard
                .validate()
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("parse {}", path.display()))?;
        }
        Ok(cfg)
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
        let text = toml::to_string_pretty(self).context("serialise config.toml")?;
        std::fs::write(home.join("config.toml"), text).context("write config.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_config_file_reads_as_the_documented_default() {
        let dir = std::env::temp_dir().join(format!("omnix-cfg-missing-{}", std::process::id()));
        let cfg = Config::load(&dir).unwrap();
        assert_eq!(
            cfg.providers.anthropic.base_url,
            "https://api.anthropic.com"
        );
        assert_eq!(cfg.providers.local.base_url, "http://127.0.0.1:11434");
        assert_eq!(cfg.cooldown_secs, 300);
        let default_route = &cfg.routes["default"];
        let candidates: Vec<(&str, &str, Option<&str>)> = default_route
            .candidates
            .iter()
            .map(|c| (c.provider.as_str(), c.model.as_str(), c.effort.as_deref()))
            .collect();
        assert_eq!(
            candidates,
            [("anthropic", "claude-sonnet-5-5", Some("medium"))],
            "the default route is one candidate, never a failover onto dearer models"
        );
        assert_eq!(
            default_route.budget_usd, 1.0,
            "a route nobody set a budget_usd on defaults to 1.00"
        );
    }

    /// Server side fallbacks are off unless `[providers.anthropic]` turns
    /// them on, and a config that leaves them off never writes the key.
    #[test]
    fn server_fallbacks_are_off_unless_the_anthropic_section_turns_them_on() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(!cfg.providers.anthropic.server_fallbacks);
        let cfg: Config = toml::from_str(
            r#"
            [providers.anthropic]
            base_url = "https://api.anthropic.com"
            server_fallbacks = true
            "#,
        )
        .unwrap();
        assert!(cfg.providers.anthropic.server_fallbacks);
        let text = toml::to_string(&ProviderConfig {
            base_url: "x".into(),
            server_fallbacks: false,
        })
        .unwrap();
        assert!(!text.contains("server_fallbacks"), "{text}");
    }

    #[test]
    fn a_config_string_overrides_only_what_it_names() {
        let toml_text = r#"
            [providers.local]
            base_url = "http://127.0.0.1:9999"
            keep_alive = "5m"

            [routes.extraction]
            candidates = [{ provider = "local", model = "gpt-oss:20b" }]
            floor = 0.9
        "#;
        let cfg: Config = toml::from_str(toml_text).unwrap();
        assert_eq!(
            cfg.providers.anthropic.base_url,
            "https://api.anthropic.com"
        );
        assert_eq!(cfg.providers.local.base_url, "http://127.0.0.1:9999");
        assert_eq!(cfg.providers.local.keep_alive.as_deref(), Some("5m"));
        assert_eq!(cfg.routes["extraction"].floor, Some(0.9));
        assert_eq!(
            cfg.cooldown_secs, 300,
            "cooldown_secs keeps its default when unset"
        );
    }

    #[test]
    fn a_missing_dictation_section_reads_as_no_engine_configured_on_f5() {
        let cfg = Config::default();
        assert_eq!(cfg.dictation.engine, "none");
        assert_eq!(cfg.dictation.key, "F5");
        assert_eq!(cfg.dictation.url, None);
    }

    #[test]
    fn a_dictation_section_overrides_only_what_it_names() {
        let toml_text = r#"
            [dictation]
            engine = "whisper_server"
            url = "http://127.0.0.1:8178"
        "#;
        let cfg: Config = toml::from_str(toml_text).unwrap();
        assert_eq!(cfg.dictation.engine, "whisper_server");
        assert_eq!(cfg.dictation.url.as_deref(), Some("http://127.0.0.1:8178"));
        assert_eq!(cfg.dictation.key, "F5", "key keeps its default when unset");
    }

    #[test]
    fn computer_is_disabled_with_no_apps_by_default() {
        let cfg = Config::default();
        assert!(!cfg.computer.enabled);
        assert!(cfg.computer.apps.is_empty());
    }

    #[test]
    fn a_computer_section_overrides_only_what_it_names() {
        let toml_text = r#"
            [computer]
            enabled = true
            apps = { "Notepad" = "view", "Visual Studio Code" = "full" }
        "#;
        let cfg: Config = toml::from_str(toml_text).unwrap();
        assert!(cfg.computer.enabled);
        assert_eq!(
            cfg.computer.apps.get("Notepad").map(String::as_str),
            Some("view")
        );
        assert_eq!(
            cfg.computer
                .apps
                .get("Visual Studio Code")
                .map(String::as_str),
            Some("full")
        );
        assert_eq!(
            cfg.cooldown_secs, 300,
            "cooldown_secs keeps its default when unset"
        );
    }

    #[test]
    fn claude_code_and_codex_provider_sections_default_to_no_binary() {
        let cfg = Config::default();
        assert_eq!(cfg.providers.claude_code.binary, None);
        assert_eq!(cfg.providers.codex.binary, None);
    }

    #[test]
    fn a_claude_code_and_codex_binary_section_overrides_only_what_it_names() {
        let toml_text = r#"
            [providers.claude_code]
            binary = "C:/Users/someone/.local/bin/claude.exe"

            [providers.codex]
            binary = "C:/codex/codex.exe"
        "#;
        let cfg: Config = toml::from_str(toml_text).unwrap();
        assert_eq!(
            cfg.providers.claude_code.binary.as_deref(),
            Some("C:/Users/someone/.local/bin/claude.exe")
        );
        assert_eq!(
            cfg.providers.codex.binary.as_deref(),
            Some("C:/codex/codex.exe")
        );
        assert_eq!(
            cfg.providers.anthropic.base_url, "https://api.anthropic.com",
            "an unrelated provider section keeps its default"
        );
    }

    #[test]
    fn deepseek_defaults_to_its_api_base_url_and_a_section_overrides_it() {
        let cfg = Config::default();
        assert_eq!(cfg.providers.deepseek.base_url, "https://api.deepseek.com");
        let cfg: Config = toml::from_str(
            r#"
            [providers.deepseek]
            base_url = "http://127.0.0.1:9"
        "#,
        )
        .unwrap();
        assert_eq!(cfg.providers.deepseek.base_url, "http://127.0.0.1:9");
        assert_eq!(cfg.providers.local.base_url, "http://127.0.0.1:11434");
    }

    #[test]
    fn a_routes_tool_profile_is_read_from_tools_profiles_and_full_by_default() {
        use omnix::tools::Profile;
        let cfg: Config = toml::from_str(
            r#"
            [tools.profiles]
            bench = "minimal"
            typo = "tiny"
        "#,
        )
        .unwrap();
        assert_eq!(cfg.tools.profile("bench").unwrap(), Profile::Minimal);
        assert_eq!(cfg.tools.profile("default").unwrap(), Profile::Full);
        assert!(cfg.tools.profile("typo").is_err());
        assert_eq!(cfg.tools.job_timeout_secs, 1800);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[tools.profiles]\ndefault = \"tiny\"\n",
        )
        .unwrap();
        let e = Config::load(dir.path()).unwrap_err();
        assert!(format!("{e:#}").contains("is not a profile"), "{e:#}");
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = std::env::temp_dir().join(format!("omnix-cfg-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.providers.openai.base_url = "https://my-proxy.example".into();
        cfg.save(&dir).unwrap();
        let back = Config::load(&dir).unwrap();
        assert_eq!(back.providers.openai.base_url, "https://my-proxy.example");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A save keeps `[providers.claude_code.env]`.
    #[test]
    fn the_claude_code_env_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.providers
            .claude_code
            .env
            .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "t".into());
        cfg.save(dir.path()).unwrap();
        let back = Config::load(dir.path()).unwrap();
        assert_eq!(
            back.providers.claude_code.env["CLAUDE_CODE_OAUTH_TOKEN"],
            "t"
        );
    }

    /// `[providers.codex.env]` is read, and a save keeps it
    /// (codex keys only; the claude table is its own).
    #[test]
    fn the_codex_env_table_is_read_and_survives_a_save() {
        let cfg: Config = toml::from_str(
            r#"
            [providers.codex]
            binary = "codex"
            [providers.codex.env]
            CODEX_HOME = "/scratch/codex"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.providers.codex.env["CODEX_HOME"], "/scratch/codex");
        assert!(cfg.providers.claude_code.env.is_empty());
        let dir = tempfile::tempdir().unwrap();
        cfg.save(dir.path()).unwrap();
        let back = Config::load(dir.path()).unwrap();
        assert_eq!(back.providers.codex.env["CODEX_HOME"], "/scratch/codex");
        assert!(Config::default().providers.codex.env.is_empty());
    }

    fn compact_cfg(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        Config::load(dir.path())
    }

    /// The shared keys fill a candidate's missing half, and the
    /// candidate's own keys win.
    #[test]
    fn compact_percents_resolve_per_candidate_over_the_shared_pair() {
        let cfg = compact_cfg(
            r#"
            [compact]
            compact_percent = 90
            [compact.candidates."anthropic/claude-sonnet-5"]
            clear_percent = 50
            [compact.candidates."local/qwen"]
            clear_percent = 40
            compact_percent = 80
            "#,
        )
        .unwrap();
        let (all, each) = cfg.compact.resolve().unwrap();
        let pair = |t: omnix::compact::Thresholds| (t.clear_percent, t.compact_percent);
        assert_eq!(pair(all.unwrap()), (60, 90));
        assert_eq!(pair(each["anthropic/claude-sonnet-5"]), (50, 90));
        assert_eq!(pair(each["local/qwen"]), (40, 80));
        assert_eq!(cfg.server.keep_days, 90);
        assert_eq!(cfg.server.keep_bytes, 0);
    }

    /// A value outside 30 to 95, or a clear at or above its
    /// compact, stops the load and names the table.
    #[test]
    fn compact_percents_outside_the_range_or_out_of_order_refuse_to_load() {
        for (body, want) in [
            ("clear_percent = 20", "outside 30 to 95"),
            ("compact_percent = 99", "outside 30 to 95"),
            ("clear_percent = 80", "must be below"),
            ("clear_percent = 70 compact_percent = 70", "must be below"),
        ] {
            // TOML wants one key per line.
            let text = format!("[compact]\n{}\n", body.replace(" compact", "\ncompact"));
            let chain = format!("{:#}", compact_cfg(&text).unwrap_err());
            assert!(chain.contains(want), "{chain}");
        }
        let err = compact_cfg(
            r#"
            [compact.candidates."x/y"]
            clear_percent = 96
            compact_percent = 97
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(r#"candidates."x/y""#),
            "{err:#}"
        );
    }

    #[test]
    fn a_config_saved_with_no_compact_table_writes_none() {
        let dir = tempfile::tempdir().unwrap();
        Config::default().save(dir.path()).unwrap();
        let back = Config::load(dir.path()).unwrap();
        assert!(back.compact.resolve().unwrap().0.is_none());
    }

    /// `[brain] python` names the notes scripts' interpreter; unset, it is
    /// `python`, and a saved config keeps the key only when it is set.
    #[test]
    fn the_notes_connector_runs_python_unless_brain_python_names_another() {
        let cfg: Config = toml::from_str("[brain]\nworkspace = \"notes\"\n").unwrap();
        assert_eq!(cfg.brain.python(), "python");
        let cfg: Config =
            toml::from_str("[brain]\nworkspace = \"notes\"\npython = \"py\"\n").unwrap();
        assert_eq!(cfg.brain.python(), "py");
        let dir = tempfile::tempdir().unwrap();
        cfg.save(dir.path()).unwrap();
        let back = Config::load(dir.path()).unwrap();
        assert_eq!(back.brain.python(), "py");
    }

    /// A saved default config carries neither the notes connector nor any
    /// `[packs.*]` key, and no empty `[compact]` either.
    #[test]
    fn a_default_config_saves_no_brain_no_packs_and_no_compact_table() {
        let dir = tempfile::tempdir().unwrap();
        Config::default().save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("[brain"), "{text}");
        assert!(!text.contains("[packs"), "{text}");
        assert!(!text.contains("[compact"), "{text}");
    }

    /// An older config's `[packs.omnix.compact]` still loads as `[compact]`,
    /// is saved under the new name, and the idle switch moves it there with
    /// its other keys.
    #[test]
    fn the_old_packs_omnix_compact_table_still_loads_and_moves_to_compact() {
        let old = "[packs.omnix.compact]\ncompact_percent = 80\n[packs.omnix.compact.candidates.\"x/y\"]\nclear_percent = 40\n";
        let cfg = compact_cfg(old).unwrap();
        assert_eq!(cfg.compact.compact_percent, Some(80));
        assert_eq!(cfg.compact.candidates["x/y"].clear_percent, Some(40));
        let saved = tempfile::tempdir().unwrap();
        cfg.save(saved.path()).unwrap();
        let text = std::fs::read_to_string(saved.path().join("config.toml")).unwrap();
        assert!(
            text.contains("[compact]") && !text.contains("packs"),
            "{text}"
        );
        assert_eq!(
            Config::load(saved.path()).unwrap().compact.compact_percent,
            Some(80)
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), old).unwrap();
        write_idle_compact(dir.path(), false).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("packs"), "{text}");
        let back = Config::load(dir.path()).unwrap();
        assert!(!back.compact.idle_on());
        assert_eq!(back.compact.compact_percent, Some(80));
        assert_eq!(back.compact.candidates["x/y"].clear_percent, Some(40));
    }

    /// A `compact` value, or an older config's `packs`,
    /// `omnix` or `compact` value, that is no table is refused, never
    /// replaced, and the file stays as it was.
    #[test]
    fn writing_the_idle_switch_refuses_a_key_that_is_not_a_table() {
        for text in [
            "compact = 1\n",
            "packs = 1\n",
            "[packs]\nomnix = \"x\"\n",
            "[packs.omnix]\ncompact = true\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
            let err = write_idle_compact(dir.path(), false).unwrap_err();
            assert!(err.downcast_ref::<NotATable>().is_some(), "{text}: {err:#}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
                text,
                "the file is left as it was"
            );
        }
    }

    /// `idle` reads true with no key, false when written so, and the writer
    /// keeps every other key.
    #[test]
    fn idle_compaction_defaults_on_parses_off_and_writes_over_other_keys() {
        assert!(compact_cfg("").unwrap().compact.idle_on());
        let off = compact_cfg("[compact]\nidle = false\ncompact_percent = 80\n").unwrap();
        assert!(!off.compact.idle_on());
        assert_eq!(off.compact.compact_percent, Some(80));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[server]\nkeep_days = 7\n[compact]\ncompact_percent = 80\n",
        )
        .unwrap();
        write_idle_compact(dir.path(), false).unwrap();
        let back = Config::load(dir.path()).unwrap();
        assert!(!back.compact.idle_on());
        assert_eq!(back.compact.compact_percent, Some(80));
        assert_eq!(back.server.keep_days, 7);
        write_idle_compact(dir.path(), true).unwrap();
        assert!(Config::load(dir.path()).unwrap().compact.idle_on());
        let fresh = tempfile::tempdir().unwrap();
        write_idle_compact(fresh.path(), false).unwrap();
        assert!(!Config::load(fresh.path()).unwrap().compact.idle_on());
    }

    /// The message names what was written: with only `compact_percent` set
    /// below the default clear, it says the clear came from the level above.
    #[test]
    fn a_candidate_compact_percent_below_the_default_clear_names_the_unset_key() {
        let err = compact_cfg(
            r#"
            [compact.candidates."x/y"]
            compact_percent = 50
            "#,
        )
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("clear_percent was not set"), "{chain}");
        assert!(chain.contains("candidates.\"x/y\""), "{chain}");
    }

    #[test]
    fn a_usage_guard_with_inverted_or_negative_numbers_is_refused() {
        let ok = UsageGuardConfig::default();
        assert!(ok.validate().is_ok());
        for bad in [
            UsageGuardConfig {
                hold_percent: 99.0,
                refuse_percent: 90.0,
                ..ok
            },
            UsageGuardConfig {
                hold_percent: -1.0,
                ..ok
            },
            UsageGuardConfig {
                refuse_percent: -5.0,
                hold_percent: -10.0,
                ..ok
            },
            UsageGuardConfig {
                refuse_percent: 101.0,
                ..ok
            },
            UsageGuardConfig {
                jump_percent: 0.0,
                ..ok
            },
            UsageGuardConfig {
                jump_percent: -3.0,
                ..ok
            },
            UsageGuardConfig {
                jump_percent: 150.0,
                ..ok
            },
            UsageGuardConfig {
                window_secs: 0,
                ..ok
            },
            UsageGuardConfig {
                window_secs: -1,
                ..ok
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[server]\nusage_guard = { hold_percent = 99, refuse_percent = 90 }\n",
        )
        .unwrap();
        let error = format!("{:#}", Config::load(dir.path()).unwrap_err());
        assert!(error.contains("usage_guard"), "{error}");
        std::fs::write(
            dir.path().join("config.toml"),
            "[server]\nusage_guard = { hold_percent = 70 }\n",
        )
        .unwrap();
        assert!(Config::load(dir.path()).is_ok());
    }
}

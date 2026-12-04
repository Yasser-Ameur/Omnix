//! Claude Code as an Omnix `Provider`: spawns the unmodified `claude` binary
//! per turn so a subscription (not an API key) pays for the turn, and maps
//! its own `--output-format stream-json` lines onto Omnix `StreamEvent`s,
//! so the desktop and terminal transcripts show the same streamed text and
//! tool rows they would from `AnthropicProvider` (docs/omnix.md 4.3;
//! ADR-46). A step the CLI takes on its own (Read, Edit, Bash) is never
//! executed here: it is only reported, as `StreamEvent::Delegated`
//! (`crate::model`, `docs/omnix.md` 4.6 lists the item kinds).
//!
//! Flags verified against `claude --help` of Claude Code 2.1.274: `-p` with the prompt on stdin (`claude -p` reads stdin when no
//! prompt argument is given; a live run confirmed it), never in argv: a
//! flattened transcript easily passes Windows' 32767-character command line
//! (os error 206) or Linux's 128 KiB per argument (E2BIG), `--output-format
//! stream-json`, `--verbose` (`stream-json` prints nothing without it),
//! `--include-partial-messages` (text arrives by delta rather than as one
//! whole block per turn), `--resume <session-id>`, `--model`, `--effort`,
//! `--append-system-prompt` (for a server session whose system prompt opens
//! with the workspace instructions it configured, their AGENTS.md sections
//! in their place: the CLI loads the CLAUDE.md files and auto memory itself),
//! `--allowedTools`/`--disallowedTools`, `--agent <name>` (a typed child
//! agent: the CLI runs the main thread as that agent), with
//! `--agents <json>` defining it inline when the file is not one the CLI
//! reads itself (`agents::cli_reads`). The prompt goes over as one `--input-format stream-json` user line and
//! stdin stays open while the CLI runs, so a steer
//! (`crate::model::Steers`) is written in as another user line: a live run
//! of 2.1.274 took a line written during a tool call into the same run,
//! answered right after that tool's result, and one written after its
//! `result` line as a further run in the same process, and with
//! `--replay-user-messages` echoes each back (`isReplay: true`) the moment
//! it takes it. This
//! version's `--help` still lists `--permission-mode`'s choices as
//! `acceptEdits`, `auto`, `bypassPermissions`, `manual`, `dontAsk`, `plan`
//! with no literal `default`, but a live `claude -p ... --permission-mode
//! default` run of that version parses it and reports back
//! `"permissionMode":"default"` in its own `system`/`init` line, so the SDK's
//! own `default` mode (`docs.claude.com/en/docs/agent-sdk/permissions`'s mode
//! table) is accepted even where `--help`'s enumeration has not caught up.
//! `PermissionMode::Default` maps to that literal `"default"` (`docs/omnix.md`
//! 4.16): the CLI's own `canUseTool` step, reached
//! there through `--permission-prompt-tool`, is only consulted in this
//! mode, never in `auto`, which the CLI's own docs describe as "a model
//! classifier approves or denies" with nobody else asked. `--mcp-config` and
//! `--permission-prompt-tool` are documented at
//! `code.claude.com/docs/en/cli-reference` (`--permission-prompt-tool
//! mcp_auth_tool "query"`) even though neither is printed as its own line by
//! this build's `--help` (only referenced in prose under
//! `--permission-prompts`); a live run confirms both parse.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::conventions::agents::{self, Agent};
use crate::model::Request;
use crate::model::{Block, Message, Response, Role, Steer, Steers, Stop, StreamEvent, Usage};

use super::Provider;
use crate::process::{LiveRuns, Refused, Stall};

/// Omnix's own session permission modes (`docs/omnix.md` 4.15), mapped onto
/// the CLI's own `--permission-mode` values by `map_permission_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    #[default]
    Default,
    AcceptEdits,
    Plan,
    BypassPermissions,
    /// Omnix's own "don't interrupt me" mode; the closest of the CLI's own
    /// choices is its own `dontAsk` (an unlisted tool is a silent denial,
    /// not a parked prompt).
    DontAsk,
    /// The CLI's own classifier mode: `--permission-mode
    /// auto` exists (`code.claude.com/docs/en/permission-modes`), so it is
    /// passed through unchanged; a refused settings file still caps the
    /// turn to `dontAsk` (`turn.rs`'s `configure_claude_code`).
    Auto,
}

pub fn map_permission_mode(mode: PermissionMode) -> &'static str {
    match mode {
        // Not `"auto"`: `auto` lets a model classifier decide with nobody
        // else asked, which never reaches `--permission-prompt-tool`. The
        // mcp bridge needs `"default"` here specifically so a call
        // this session's own rules do not resolve reaches the bridge's
        // `approve` tool instead (`docs/omnix.md` 4.16). Only a session
        // or turn that chose `auto` gets the CLI's classifier.
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "acceptEdits",
        PermissionMode::Plan => "plan",
        PermissionMode::BypassPermissions => "bypassPermissions",
        PermissionMode::DontAsk => "dontAsk",
        PermissionMode::Auto => "auto",
    }
}

/// The session row's own mode string (`docs/omnix.md` 4.15,
/// `omnix::conventions::permissions::Rules::mode`): `"default"`, `"plan"`,
/// `"acceptEdits"`, `"dontAsk"`, `"bypassPermissions"`, `"auto"`. Anything else
/// (a future mode this build does not know) reads as `Default`, the same
/// "nothing pre-allowed still asks" fallback the CLI itself has no literal
/// for either.
pub fn parse_omnix_mode(mode: &str) -> PermissionMode {
    match mode {
        "plan" => PermissionMode::Plan,
        "acceptEdits" => PermissionMode::AcceptEdits,
        "bypassPermissions" => PermissionMode::BypassPermissions,
        "dontAsk" => PermissionMode::DontAsk,
        "auto" => PermissionMode::Auto,
        _ => PermissionMode::Default,
    }
}

/// A session's own cwd and permission mode, learned from `configure_session`
/// before its turn runs.
#[derive(Debug, Clone)]
struct SessionConfig {
    cwd: PathBuf,
    permission_mode: PermissionMode,
    /// The session's workspace instructions (`conventions::instructions::
    /// load`'s `text`): a request with exactly this system text appends
    /// only `agents_md`, since the CLI loads the rest itself from `cwd`.
    instructions: String,
    /// The AGENTS.md sections of `instructions`, which the CLI never loads.
    agents_md: String,
    /// A typed child agent's definition: its CLI runs as that
    /// agent with `--agent`, and the prompt is no longer appended. A file
    /// the CLI reads itself (`cli_reads_agent`, from `~/.claude/agents` or
    /// a `.claude/agents` between the cwd and the git root) applies every
    /// field it sets; any other goes inline with `--agents`, carrying its
    /// description, prompt, tools, effort and the `claude_fields` Omnix
    /// could read (every one but `hooks` and server object `mcpServers`).
    /// The model stays `--model`, the candidate the route answered on.
    agent: Option<Agent>,
    cli_reads_agent: bool,
    /// Whether the session may start another agent: false for a child
    /// whose agent names no `Agent` or `Task` tool (`Agent::allows`), whose
    /// CLI then runs with its own Agent and Task and the bridge's
    /// `spawn_agent` disallowed, as a Claude Code subagent spawns none.
    spawns: bool,
    /// A capped session's cut as the CLI's own restrictions: an agent file
    /// the CLI reads itself is cut by its own `tools` line and by these, so
    /// a cap Omnix holds (`tool_scope`) reaches the CLI without an inline
    /// definition.
    cut: CliCut,
}

/// The bridge's spawn tool and the child ops beside it, as
/// the CLI names them: offered together, and refused together where the
/// session may not spawn.
pub const BRIDGED_SPAWN_TOOLS: [&str; 4] = [
    "mcp__omnix__spawn_agent",
    "mcp__omnix__agent_wait",
    "mcp__omnix__agent_send",
    "mcp__omnix__agent_stop",
];

/// What a capped session's cut hands the `claude` CLI as its own
/// restrictions (`apps/omnix`'s `configure_claude_code`); the default
/// restricts nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliCut {
    /// `--tools`: the built-in tools the session may use
    /// (`Agent::cli_tools`), `None` leaving the built-in set alone. It
    /// covers built-in tools only.
    pub tools: Option<Vec<String>>,
    /// More `--disallowedTools` entries: each MCP server the agent file
    /// names and the cap names no tool of, as `mcp__<server>`.
    pub disallowed: Vec<String>,
    /// `--strict-mcp-config`: the cap keeps no MCP server, so the CLI loads
    /// only the servers `--mcp-config` names, the Omnix bridge.
    pub strict_mcp: bool,
}

/// Where one session's MCP bridge config is written for `--mcp-config`:
/// the user's temp folder, one file per session, rewritten every turn.
fn mcp_config_path(session_id: &str) -> PathBuf {
    let safe: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    std::env::temp_dir()
        .join("omnix-mcp")
        .join(format!("{safe}.json"))
}

/// Variables a CLI run gets on top of the inherited environment, shared
/// with whoever may change them while the provider lives.
pub type SharedEnv = Arc<RwLock<Vec<(String, String)>>>;

pub struct ClaudeCodeProvider {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub permission_mode: PermissionMode,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    /// The CLI's own session id per Omnix session (`Request::cache_key`),
    /// learned from the `system`/`init` line on that session's first turn,
    /// so a later turn on the same `cache_key` resumes it with `--resume`
    /// and a bare prompt instead of re-sending the whole flattened
    /// transcript every time. A forked Omnix session has a
    /// key of its own, so its first turn starts a fresh CLI session seeded
    /// with the flattened copy and never touches the source's. The CLI's own
    /// `--fork-session` is not used: the source's CLI session keeps growing
    /// with every later source turn, so resuming it at the fork's first turn
    /// could carry turns past the fork point.
    sessions: Mutex<HashMap<String, String>>,
    /// Per-session (`Request::cache_key`) cwd and mode, learned from
    /// `configure_session`: the shared provider map (`registry::build`) is
    /// built once at server start, but each session may run in its own
    /// directory under its own mode, so this is looked up per request
    /// instead of being fixed at construction the way `cwd`/`permission_mode`
    /// above still are for a caller (the standalone `omnix run --tools` CLI)
    /// that never calls `configure_session` at all.
    session_configs: Mutex<HashMap<String, SessionConfig>>,
    /// Learned once, at server start (`serve::run`, after the loopback port
    /// and bearer token are known, `docs/omnix.md` 4.16):
    /// this process's own path, the port and the token an `omnix mcp
    /// --session <id> --serve <port>` child spawns to reach this same server
    /// back over HTTP (the token itself travels through that child's own
    /// `OMNIX_MCP_TOKEN` environment variable, never this command line). `None` for a caller that never calls
    /// `configure_bridge` (the standalone `omnix run --tools` CLI, which has
    /// no server to bridge back to): that session's `claude` child then gets
    /// no `--mcp-config`/`--permission-prompt-tool` at all, unchanged from
    /// a session with no bridge.
    bridge: Mutex<Option<BridgeInfo>>,
    /// The CLI a session's turn is running right now, keyed like
    /// `sessions`, and the sessions forgotten for good: `forget_session`
    /// kills the one and marks the other, and a run so marked neither
    /// spawns, nor keeps its CLI, nor remembers a resume id.
    live: LiveRuns,
    /// Each session's steer queue (`configure_steers`), keyed like
    /// `sessions`.
    steers: Mutex<HashMap<String, Arc<dyn Steers>>>,
    /// Variables every CLI run gets on top of the inherited environment
    /// (`with_env`), read at each spawn: `omnix serve` shares the one it
    /// keeps from `[providers.claude_code.env]`, where a pasted
    /// `CLAUDE_CODE_OAUTH_TOKEN` lives, so a token stored
    /// or cleared while it runs applies to the next turn.
    env: SharedEnv,
}

#[derive(Debug, Clone)]
struct BridgeInfo {
    exe: PathBuf,
    port: u16,
    token: String,
}

impl ClaudeCodeProvider {
    pub fn new(command: impl Into<String>, cwd: PathBuf) -> Self {
        ClaudeCodeProvider {
            id: "claude_code".into(),
            command: command.into(),
            cwd,
            permission_mode: PermissionMode::default(),
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            sessions: Mutex::new(HashMap::new()),
            session_configs: Mutex::new(HashMap::new()),
            bridge: Mutex::new(None),
            live: LiveRuns::default(),
            steers: Mutex::new(HashMap::new()),
            env: SharedEnv::default(),
        }
    }

    /// Sets `env` on every CLI run this provider starts, as it reads then.
    pub fn with_env(mut self, env: SharedEnv) -> Self {
        self.env = env;
        self
    }

    /// Watches every CLI run this provider starts for silence (`Stall`,
    /// `omnix serve`'s `[server] stall_warn_secs` and `stall_kill_secs`).
    pub fn with_stall(mut self, stall: Stall) -> Self {
        self.live = LiveRuns::with_stall(stall);
        self
    }

    /// Where a session's steers wait while its turn runs: each
    /// is written into the running CLI's stdin, and one it never took goes
    /// back (`Steers::put_back`) for the caller to run as the next turn.
    pub fn configure_steers(&self, cache_key: &str, steers: Arc<dyn Steers>) {
        self.steers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(cache_key.to_string(), steers);
    }

    /// Wires this provider to the bridge (`docs/omnix.md`
    /// 4.16): every session driven from then on gets `--mcp-config` (an
    /// `omnix mcp --session <id> --serve <port>` server, its token passed
    /// through `OMNIX_MCP_TOKEN` rather than a flag) and
    /// `--permission-prompt-tool mcp__omnix__approve` in `build_command`,
    /// so the CLI's own tool calls and permission prompts route back through
    /// this same server instead of running invisibly to Omnix's own
    /// approval cards.
    pub fn configure_bridge(&self, exe: PathBuf, port: u16, token: String) {
        *self.bridge.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(BridgeInfo { exe, port, token });
    }

    /// Threads a session's own resolved cwd and permission mode in before
    /// its turn runs (`apps/omnix/src/turn.rs`'s `configure_claude_code`),
    /// so the CLI acts in that session's directory under that session's mode
    /// instead of whatever this provider was constructed with.
    /// `instructions` is the session's workspace instructions and
    /// `agents_md` their AGENTS.md sections: a request whose `system` opens
    /// with `instructions` appends `agents_md` in their place, then the
    /// rest of its system text, since the CLI loads every CLAUDE.md file
    /// and auto memory on its own from `cwd`; any other system text is
    /// appended whole. `agent` is a typed child's (`SessionConfig::agent`),
    /// `None` for any other session, and `cli_reads_agent` whether the CLI
    /// reads its file itself (`agents::cli_reads`). `spawns` is
    /// `SessionConfig::spawns`.
    #[allow(clippy::too_many_arguments)]
    pub fn configure_session(
        &self,
        cache_key: &str,
        cwd: PathBuf,
        permission_mode: PermissionMode,
        instructions: String,
        agents_md: String,
        agent: Option<Agent>,
        cli_reads_agent: bool,
        spawns: bool,
        cut: CliCut,
    ) {
        self.session_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                cache_key.to_string(),
                SessionConfig {
                    cwd,
                    permission_mode,
                    instructions,
                    agents_md,
                    agent,
                    cli_reads_agent,
                    spawns,
                    cut,
                },
            );
    }

    /// Public so a caller outside this crate (`apps/omnix/src/turn.rs`'s
    /// own test module) can assert `configure_session` actually took, with no
    /// duplicate lookup logic of its own.
    pub fn resolved_cwd(&self, req: &Request) -> PathBuf {
        req.cache_key
            .as_ref()
            .and_then(|k| {
                self.session_configs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(k)
                    .map(|c| c.cwd.clone())
            })
            .unwrap_or_else(|| self.cwd.clone())
    }

    pub fn resolved_permission_mode(&self, req: &Request) -> PermissionMode {
        req.cache_key
            .as_ref()
            .and_then(|k| {
                self.session_configs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(k)
                    .map(|c| c.permission_mode)
            })
            .unwrap_or(self.permission_mode)
    }

    fn resume_id(&self, req: &Request) -> Option<String> {
        let key = req.cache_key.as_ref()?;
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    /// Drops the stored resume id, for a CLI that no longer holds it.
    fn forget_resume(&self, req: &Request) {
        if let Some(key) = &req.cache_key {
            self.sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(key);
        }
    }

    fn remember_session(&self, req: &Request, session_id: &str) {
        if let Some(key) = &req.cache_key {
            self.sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), session_id.to_string());
        }
    }

    /// The command and the prompt its stdin gets (see the module doc for
    /// why the prompt never rides in argv).
    fn build_command(&self, req: &Request, resume: Option<&str>) -> (Command, String) {
        let mut cmd = crate::process::command(&self.command);
        let env = self.env.read().unwrap_or_else(|p| p.into_inner()).clone();
        cmd.envs(env);
        let prompt = match resume {
            Some(sid) => {
                cmd.arg("--resume").arg(sid);
                resume_prompt(&req.messages)
            }
            None => flatten(&req.messages),
        };
        cmd.arg("-p")
            .arg("--input-format")
            .arg("stream-json")
            .arg("--replay-user-messages")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose")
            .arg("--include-partial-messages")
            .arg("--permission-mode")
            .arg(map_permission_mode(self.resolved_permission_mode(req)));
        // The `--settings` file Omnix was started with is the
        // CLI's too, so its rules bind the route that runs the CLI.
        if let Some(path) = crate::conventions::settings::flag_file() {
            cmd.arg("--settings").arg(path);
        }
        for dir in image_dirs(&req.messages) {
            cmd.arg("--add-dir").arg(dir);
        }
        if !self.allowed_tools.is_empty() {
            cmd.arg("--allowedTools").arg(self.allowed_tools.join(","));
        }
        let (agent, cli_reads_agent, spawns, cut) = req
            .cache_key
            .as_ref()
            .and_then(|k| {
                self.session_configs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(k)
                    .map(|c| (c.agent.clone(), c.cli_reads_agent, c.spawns, c.cut.clone()))
            })
            .unwrap_or((None, false, true, CliCut::default()));
        if let Some(tools) = &cut.tools {
            cmd.arg("--tools").arg(tools.join(","));
        }
        if cut.strict_mcp {
            cmd.arg("--strict-mcp-config");
        }
        let mut disallowed = self.disallowed_tools.clone();
        disallowed.extend(cut.disallowed.iter().cloned());
        if !spawns {
            disallowed.extend(
                ["Agent", "Task"]
                    .into_iter()
                    .chain(BRIDGED_SPAWN_TOOLS)
                    .map(String::from),
            );
        }
        let mut once: Vec<String> = Vec::new();
        for name in disallowed {
            if !once.contains(&name) {
                once.push(name);
            }
        }
        if !once.is_empty() {
            cmd.arg("--disallowedTools").arg(once.join(","));
        }
        if !req.model.is_empty() {
            cmd.arg("--model").arg(&req.model);
        }
        if let Some(effort) = &req.effort {
            cmd.arg("--effort").arg(effort);
        }
        // A server session's system prompt opens with the workspace's
        // CLAUDE.md files and auto memory, which the CLI loads itself from
        // the same cwd: appending them again sent every file twice. That
        // part is replaced by its AGENTS.md sections, the one part the CLI
        // never reads, and whatever system text follows it is still
        // appended; a system prompt that does not open with it goes whole.
        let workspace_extra = req.cache_key.as_ref().and_then(|k| {
            let configs = self
                .session_configs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let c = configs.get(k).filter(|c| !c.instructions.is_empty())?;
            let rest = req
                .system
                .strip_prefix(c.instructions.as_str())?
                .trim_start();
            Some(
                [c.agents_md.as_str(), rest]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        });
        let mut append = workspace_extra.as_deref().unwrap_or(&req.system);
        if let Some(a) = &agent {
            // The system text ends with the agent's prompt (`turn.rs`'s
            // `agent_system`, whose test pins that order); `--agent`
            // carries it instead.
            append = append
                .strip_suffix(a.prompt.as_str())
                .map_or(append, str::trim_end);
            if !cli_reads_agent {
                let mut def = a.claude_fields.clone();
                // Omnix applies `isolation` itself on every route: the child already runs in its
                // worktree, so the CLI never gets it to apply twice.
                def.remove("isolation");
                def.insert("description".into(), json!(a.description));
                def.insert("prompt".into(), json!(a.prompt));
                // The CLI's own names: an Omnix spelling it does not know
                // would cut the tool it means.
                let cli = |list: &[String]| -> Vec<String> {
                    list.iter().map(|t| agents::cli_entry(t)).collect()
                };
                if let Some(tools) = &a.tools {
                    def.insert("tools".into(), json!(cli(tools)));
                }
                if !a.disallowed_tools.is_empty() {
                    let refused: Vec<String> = a
                        .disallowed_tools
                        .iter()
                        .flat_map(|t| agents::cli_disallowed_entries(t))
                        .collect();
                    def.insert("disallowedTools".into(), json!(refused));
                }
                if let Some(effort) = &a.effort {
                    def.insert("effort".into(), json!(effort));
                }
                let mut defs = serde_json::Map::new();
                defs.insert(a.name.clone(), Value::Object(def));
                cmd.arg("--agents").arg(Value::Object(defs).to_string());
            }
            cmd.arg("--agent").arg(&a.name);
        }
        if !append.is_empty() {
            cmd.arg("--append-system-prompt").arg(append);
        }
        if let Some(bridge) = self
            .bridge
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            && let Some(session_id) = &req.cache_key
        {
            // The boot token rides in the config's `env` map, and the config
            // itself goes to a file whose path is the only thing on the
            // command line: a command line is readable by any process lister
            // on the machine, and the JSON once carried the token there.
            let mcp_config = json!({
                "mcpServers": {
                    "omnix": {
                        "command": bridge.exe.display().to_string(),
                        "args": [
                            "mcp",
                            "--session", session_id,
                            "--serve", bridge.port.to_string(),
                        ],
                        "env": {
                            "OMNIX_MCP_TOKEN": bridge.token,
                        },
                    }
                }
            })
            .to_string();
            let config_path = mcp_config_path(session_id);
            let config_arg =
                match std::fs::create_dir_all(config_path.parent().unwrap_or(&config_path))
                    .and_then(|()| std::fs::write(&config_path, &mcp_config))
                {
                    Ok(()) => config_path.display().to_string(),
                    // A folder we cannot write to is no reason to lose the bridge;
                    // fall back to the inline JSON rather than drop approvals.
                    Err(_) => mcp_config,
                };
            cmd.arg("--mcp-config")
                .arg(config_arg)
                .arg("--permission-prompt-tool")
                .arg("mcp__omnix__approve");
        }
        cmd.current_dir(self.resolved_cwd(req))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        (cmd, prompt)
    }

    fn run(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        let key = req.cache_key.as_deref();
        if key.is_some_and(|k| self.live.is_forgotten(k)) {
            bail!("{}", Refused::Forgotten);
        }
        let resume = self.resume_id(req);
        let (mut cmd, prompt) = self.build_command(req, resume.as_deref());
        let (mut child, tree) = crate::process::Tree::spawn_cli(&mut cmd)
            .with_context(|| format!("spawn `{}`", self.command))?;
        let stdin = child.stdin.take().context("no stdin on claude child")?;
        let inbox = key.and_then(|k| {
            self.steers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(k)
                .cloned()
        });
        let feed = Arc::new(Mutex::new(Feed::default()));
        // Written from its own thread, so a CLI that exits before reading
        // (a bad flag) reports through stdout and stderr rather than as a
        // broken pipe here, and a prompt larger than the pipe buffer never
        // waits on a stdout nobody reads yet.
        let writer = {
            let feed = feed.clone();
            let inbox = inbox.clone();
            std::thread::spawn(move || feed_stdin(stdin, &prompt, inbox.as_deref(), &feed))
        };
        let stdout = child.stdout.take().context("no stdout on claude child")?;
        // Tracked keyed or not, so a shutdown ends a bench or summariser
        // run too. Refused when omnix is shutting down, or when the session
        // was forgotten between the check above and the spawn; in that case
        // the bridge config `build_command` just wrote goes too.
        let run = match self.live.start(key, tree, super::cancel_flag()) {
            Ok(run) => run,
            Err(refused) => {
                let _ = child.wait();
                if let (Refused::Forgotten, Some(k)) = (refused, key) {
                    let _ = std::fs::remove_file(mcp_config_path(k));
                }
                bail!("{refused}");
            }
        };
        let reader = BufReader::new(stdout);

        let mut blocks: Vec<Block> = Vec::new();
        let mut usage = Usage::default();
        let mut stop = Stop::EndTurn;
        let mut saw_partial_text = false;
        let mut final_raw = Value::Null;
        let mut session_id: Option<String> = None;
        // The CLI's own failure from its first error `result` line, as its text and what its kind is read from: an
        // error result is never the model's reply.
        let mut failure: Option<(String, String)> = None;
        // That failure read as one of the CLI's plan limit
        // texts (`limits::claude_limit_text`), with the reset it names, and
        // the reset of the last `rejected` `rate_limit_event` of the run,
        // which a newer CLI's text (a local time) leaves unread.
        let mut limit_hit: Option<Option<i64>> = None;
        let mut rejected_reset: Option<i64> = None;
        // Delegated calls whose tool_use went out with no tool_result yet,
        // in call order, so each can be closed if the CLI never sends it.
        let mut open: Vec<Value> = Vec::new();
        // Whether the run did work a retry elsewhere
        // would lose or take again, before any failure: a tool step, a
        // steer the CLI took (logged as the person's message at once), or
        // a finished reply (a clean `result` before the failing one, the
        // run a steer then continued). Text alone is
        // not work: it has no side effect, the CLI writes its own limit
        // message as a reply line before the failing result, and the
        // router's `reset` drops a partial reply on fail over.
        let worked = std::cell::Cell::new(false);
        let outer = sink;
        let sink = &mut |event: StreamEvent| {
            if let StreamEvent::Delegated { item, data } = &event {
                match item.as_str() {
                    "call" => {
                        worked.set(true);
                        open.push(data.clone());
                    }
                    "steer" => worked.set(true),
                    "result" => open.retain(|call| call["id"] != data["id"]),
                    _ => {}
                }
            }
            outer(event);
        };

        let read = (|| -> Result<()> {
            for line in reader.lines() {
                let line = line.context("read claude stdout")?;
                run.touch();
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let data: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue, // a non-JSON line (a warning banner) is not this format's business
                };
                match data.get("type").and_then(Value::as_str) {
                    Some("system") => {
                        if let Some(sid) = data.get("session_id").and_then(Value::as_str) {
                            session_id = Some(sid.to_string());
                        }
                    }
                    Some("stream_event") => {
                        if let Some(event) = data.get("event") {
                            handle_stream_event(event, sink, &mut saw_partial_text);
                        }
                    }
                    Some("assistant") => {
                        handle_assistant_line(&data, sink, &mut blocks, saw_partial_text);
                    }
                    Some("user") if data["isReplay"] == true => {
                        let echo = replay_key(&user_text(&data["message"]["content"]));
                        let mut feed = feed.lock().unwrap_or_else(|p| p.into_inner());
                        feed.idle = false;
                        // Matched against every steer written, not only the
                        // oldest: the CLI takes them in order, so the ones
                        // before the match were taken too, under an echo
                        // this did not recognise. An echo with nothing
                        // written matches nothing: the prompt's own.
                        if let Some(at) = feed.sent.iter().position(|s| replay_key(&s.text) == echo)
                        {
                            for steer in feed.sent.drain(..=at) {
                                sink(StreamEvent::Delegated {
                                    item: "steer".into(),
                                    data: steer.item(),
                                });
                            }
                        }
                    }
                    Some("user") => {
                        handle_user_line(&data, sink);
                    }
                    // The plan's usage window, as Claude Code 2.1 reports
                    // it on every run (`limits`).
                    Some("rate_limit_event") => {
                        if let Some(limit) =
                            super::limits::from_claude_info(&data["rate_limit_info"])
                        {
                            if limit["status"] == "rejected" {
                                rejected_reset = limit["resets_at"].as_i64().or(rejected_reset);
                            }
                            sink(StreamEvent::RateLimit(limit));
                        }
                    }
                    Some("result") => {
                        feed.lock().unwrap_or_else(|p| p.into_inner()).idle = true;
                        final_raw = data.clone();
                        if let Some(sid) = data.get("session_id").and_then(Value::as_str) {
                            session_id = Some(sid.to_string());
                        }
                        let is_error = data
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        // A policy refusal exits 0 with `is_error: false`
                        // so it is read first: the subtype,
                        // or a `stop_reason` of `refusal`.
                        let subtype = data["subtype"].as_str().unwrap_or("").trim();
                        let refused = subtype.eq_ignore_ascii_case("refusal")
                            || subtype.eq_ignore_ascii_case("model_refusal")
                            || ["stop_reason", "stopReason"]
                                .iter()
                                .any(|k| data[k].as_str() == Some("refusal"));
                        // Sticky: a steer the CLI already held runs on
                        // after it and ends in a `result` of its own, which
                        // never turns the refusal back into an end turn;
                        // and no further steer is written.
                        let refusal = Stop::Other("refusal".into());
                        if refused {
                            feed.lock().unwrap_or_else(|p| p.into_inner()).refused = true;
                        }
                        // An expired login says `is_error: true` under a
                        // `success` subtype; `error_max_turns` and
                        // `error_during_execution` name theirs.
                        let failed = is_error || subtype.to_ascii_lowercase().starts_with("error");
                        let refused = refused || stop == refusal;
                        stop = if refused { refusal } else { Stop::EndTurn };
                        // Sticky as the refusal is: a steer's clean result
                        // later in this process never clears it.
                        // A clean result before any failure is a finished
                        // reply, which a fail over would drop.
                        if !failed && failure.is_none() {
                            worked.set(true);
                        }
                        if failed && !refused && failure.is_none() {
                            let first = data["result"].as_str().unwrap_or("").lines().next();
                            let said = format!("{} {subtype}", first.unwrap_or(""));
                            // Read on an error result alone, since a
                            // normal result is the model's own text.
                            limit_hit = super::limits::claude_limit_text(first.unwrap_or(""));
                            failure = Some((failure_text(&data), said));
                        }
                        // A steer taken as a further run in this process
                        // ends in a `result` line of its own, carrying that
                        // run's usage alone: the turn's usage is their sum.
                        if let Some(u) = data.get("usage") {
                            usage.add(&Usage {
                                input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                                output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                                cache_read: u
                                    .get("cache_read_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                cache_write: u
                                    .get("cache_creation_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                reasoning: 0,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })();

        // Stdout is done, so stdin is too; a steer written that the CLI
        // never echoed goes back to run as the next turn.
        feed.lock().unwrap_or_else(|p| p.into_inner()).ended = true;
        let _ = writer.join();
        let unread: Vec<Steer> = feed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sent
            .drain(..)
            .collect();
        if let Some(inbox) = &inbox
            && !unread.is_empty()
        {
            inbox.put_back(unread);
        }
        // The pid leaves the kill table as it is reaped, so a stale pid is
        // never killed later.
        let status = self.live.reap(&run, &mut child);
        // Taken back whatever happened; the resume id is kept under the
        // same lock, so a forget either lands after it (and drops it) or
        // refuses it.
        let killed = run.killed();
        let stalled = run.stalled();
        let kept = self.live.finish(run, || {
            if let Some(sid) = &session_id {
                self.remember_session(req, sid);
            }
        });
        // As in `codex.rs`: a call the CLI streamed closes on every exit
        // path, a crash between its tool_use and tool_result included, or
        // its card reads as running on every replay; one Omnix killed the
        // CLI under closes as `aborted`, and `closed` names the exit.
        let (closed, why) =
            super::close_reason(&status, killed, "Claude Code", "this call returned");
        for call in std::mem::take(&mut open) {
            let mut data =
                json!({"id": call["id"], "is_error": true, "content": why, "closed": closed});
            if let Some(agent) = call.get("agent") {
                data["agent"] = agent.clone();
            }
            outer(StreamEvent::Delegated {
                item: "result".into(),
                data,
            });
        }
        if let Some(secs) = stalled {
            bail!("the CLI went silent for {secs}s and was stopped");
        }
        read?;
        let status = status.context("wait on claude child")?;
        if !kept {
            bail!("{}", Refused::Forgotten);
        }
        if final_raw.is_null() && !status.success() {
            let mut stderr_text = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut stderr_text);
            }
            let stderr_text = stderr_text.trim();
            // A CLI that says its plan limit on stderr
            // and exits with no result line is read as one that said it in
            // a result line.
            limit_hit = super::limits::claude_limit_text(stderr_text);
            let text = if stderr_text.is_empty() {
                format!("claude exited {status} with no result line")
            } else {
                format!("claude exited {status} with no result line: {stderr_text}")
            };
            failure = Some((text.clone(), text));
        }
        // What ran before the failure still counts: its usage, sent on as
        // a finished run's is, and its blocks, which the loop logs as the
        // turn's `assistant` item before the error.
        if let Some((text, said)) = failure {
            // A resume the CLI no longer holds fails the same way every turn
            // while its id is kept: drop it and run once as a fresh session,
            // which the loop's own transcript replay seeds (`flatten`). A
            // run that did work is never repeated.
            if resume.is_some()
                && !worked.get()
                && text.contains("No conversation found with session ID")
            {
                self.forget_resume(req);
                outer(StreamEvent::Delegated {
                    item: "notice".into(),
                    data: json!({"message": "The Claude Code CLI session was lost, so this turn restarted it as a fresh session from the transcript"}),
                });
                return self.run(req, outer);
            }
            outer(StreamEvent::Usage(usage));
            // The CLI's plan limit hit before the run did any
            // work is a usage limit, so the router parks `claude_code`
            // until its reset and tries the next candidate, logging the
            // `rejected` `rate_limit` item, as it does for an API's spent
            // quota. One hit after a tool step would
            // have the next candidate run that step again, so it
            // ends the turn as the CLI's own error, what it spent and
            // replied kept, the provider parked all the same. Any other
            // failure, a limit in words no spelling matches included, is
            // the CLI's own error.
            let limit = limit_hit.map(|at| at.or(rejected_reset));
            if let Some(resets_at) = limit.filter(|_| !worked.get()) {
                return Err(super::ProviderError::UsageLimit {
                    resets_at,
                    message: text,
                }
                .into());
            }
            let error = super::cli_error("claude", &text, &said).spent(usage, blocks);
            return Err(match limit {
                Some(resets_at) => error.plan_limited(resets_at),
                None => error,
            }
            .into());
        }

        outer(StreamEvent::Usage(usage));
        outer(StreamEvent::Stop(stop.clone()));

        Ok(Response {
            message: Message {
                role: Role::Assistant,
                content: blocks,
            },
            stop,
            usage,
            raw: final_raw,
            rate_limits: None,
        })
    }
}

/// What the stdin writer and the stdout reader of one CLI run share.
#[derive(Default)]
struct Feed {
    /// Steers written that the CLI has not echoed back yet, oldest first.
    sent: VecDeque<Steer>,
    /// A `result` line came and no user line since: the CLI is waiting on
    /// stdin, which closes unless a steer is still on its way in.
    idle: bool,
    /// Stdout ended: nothing more will be read.
    ended: bool,
    /// A `result` line read as a refusal: the turn failed, so stdin closes
    /// and no steer is written after it.
    refused: bool,
}

/// How often the writer looks for a steer, and how long, once the CLI is
/// idle, a steer written just before its `result` gets to show up as a
/// further run before stdin closes on it.
const STEER_POLL: Duration = Duration::from_millis(50);
const STEER_GRACE: Duration = Duration::from_secs(2);

/// One `--input-format stream-json` user line.
fn user_line(text: &str) -> String {
    let mut line =
        json!({"type": "user", "message": {"role": "user", "content": text}}).to_string();
    line.push('\n');
    line
}

/// Writes the prompt, then each steer while the CLI runs; closes stdin
/// (by returning) once the CLI is idle with nothing on its way in, after
/// `STEER_GRACE` at most when a steer it has not echoed is, or when stdout
/// ended. A run with no inbox (bench, compaction) closes it after the
/// prompt. Steers are written with the `Feed`
/// lock released: a CLI that stops reading stdin blocks only this thread,
/// never the stdout reader that takes the same lock.
fn feed_stdin(mut stdin: ChildStdin, prompt: &str, inbox: Option<&dyn Steers>, feed: &Mutex<Feed>) {
    if stdin.write_all(user_line(prompt).as_bytes()).is_err() {
        return;
    }
    let _ = stdin.flush();
    let Some(inbox) = inbox else {
        return;
    };
    let mut idle_since: Option<Instant> = None;
    loop {
        std::thread::sleep(STEER_POLL);
        let taken = {
            let mut state = feed.lock().unwrap_or_else(|p| p.into_inner());
            if state.ended || state.refused {
                return;
            }
            if state.idle {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if state.sent.is_empty() || since.elapsed() >= STEER_GRACE {
                    return;
                }
                continue;
            }
            idle_since = None;
            let taken = inbox.take();
            // Queued before the write, and even when it fails: a steer the
            // CLI never echoes goes back once stdout ends.
            state.sent.extend(taken.iter().cloned());
            taken
        };
        for steer in taken {
            let _ = stdin
                .write_all(user_line(&steer.text).as_bytes())
                .and_then(|()| stdin.flush());
        }
    }
}

/// What a steer and the CLI's echo of it are matched on: trimmed, with
/// CRLF read as LF. The match still relies on the CLI echoing each steer's
/// content as written (seen on 2.1.274). A steer whose echo reads
/// otherwise is logged when a later steer's echo matches; when none does,
/// as for two steers the CLI merged into one echo, those steers run again
/// as the next turn, so the model reads them twice.
fn replay_key(text: &str) -> String {
    text.trim().replace("\r\n", "\n")
}

/// A user line's text: a plain string, or its text blocks joined.
fn user_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn handle_stream_event(
    event: &Value,
    sink: &mut dyn FnMut(StreamEvent),
    saw_partial_text: &mut bool,
) {
    if event.get("type").and_then(Value::as_str) != Some("content_block_delta") {
        return;
    }
    let Some(delta) = event.get("delta") else {
        return;
    };
    if delta.get("type").and_then(Value::as_str) == Some("text_delta")
        && let Some(text) = delta.get("text").and_then(Value::as_str)
    {
        *saw_partial_text = true;
        sink(StreamEvent::TextDelta(text.to_string()));
    }
}

/// A whole `assistant` line: its `tool_use` blocks are always the CLI's own
/// delegated step (partial-message deltas never cover tool call arguments in
/// a way worth re-assembling here); its `text` blocks are only emitted
/// whole when no `stream_event` delta already streamed this turn's text,
/// so a CLI new enough for `--include-partial-messages` never gets its text
/// doubled.
fn handle_assistant_line(
    data: &Value,
    sink: &mut dyn FnMut(StreamEvent),
    blocks: &mut Vec<Block>,
    saw_partial_text: bool,
) {
    // The CLI's own failure (an expired login) dressed as a reply: its
    // `result` line says it again with `is_error`, read there instead.
    if data["is_api_error_message"] == true || data.get("error").is_some_and(|e| !e.is_null()) {
        return;
    }
    let Some(content) = data
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !saw_partial_text {
                    sink(StreamEvent::TextDelta(text.to_string()));
                }
                blocks.push(Block::Text {
                    text: text.to_string(),
                });
            }
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let mut item_data = json!({"id": id, "name": name, "input": input});
                if let Some(agent) = parent_tool_use_id(data) {
                    item_data["agent"] = json!(agent);
                }
                sink(StreamEvent::Delegated {
                    item: "call".into(),
                    data: item_data,
                });
            }
            _ => {}
        }
    }
}

/// What an error `result` line says: its `result` text, else its
/// `errors` joined, else its subtype.
fn failure_text(data: &Value) -> String {
    if let Some(text) = data["result"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return text.to_string();
    }
    let errors: Vec<&str> = data["errors"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !errors.is_empty() {
        return errors.join("; ");
    }
    match data["subtype"].as_str().filter(|s| !s.is_empty()) {
        Some(subtype) => format!("the claude CLI failed ({subtype})"),
        None => "the claude CLI failed".to_string(),
    }
}

/// A whole `user` line carrying the CLI's own tool results back (never an
/// Omnix tool result, since this transport takes no Omnix tools).
fn handle_user_line(data: &Value, sink: &mut dyn FnMut(StreamEvent)) {
    let Some(content) = data
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let content = block.get("content").cloned().unwrap_or(Value::Null);
        let mut item_data = json!({"id": id, "is_error": is_error, "content": content});
        if let Some(agent) = parent_tool_use_id(data) {
            item_data["agent"] = json!(agent);
        }
        sink(StreamEvent::Delegated {
            item: "result".into(),
            data: item_data,
        });
    }
}

/// The stream-json line's own `parent_tool_use_id` (`code.claude.com/docs/
/// en/headless`'s "Follow subagent messages": the id of the `Task`/`Agent`
/// tool call that spawned this subagent, present on every `assistant`/`user`
/// message a subagent emits, `null` for the main conversation): carried onto
/// a `Delegated` item as `agent` so the client can group a subagent's own
/// rows under the call that started it, the same way it already groups a
/// `spawn_agent` child (`docs/omnix.md` 4.16).
fn parent_tool_use_id(data: &Value) -> Option<&str> {
    data.get("parent_tool_use_id").and_then(Value::as_str)
}

/// What a resumed call is sent, `super::resume_prompt`'s rule, with the
/// person's text rendered without Omnix's own reminders (`render_prompt`).
fn resume_prompt(messages: &[Message]) -> String {
    super::resume_prompt(messages, render_prompt)
}

/// Re-exported so `turn.rs`'s `claude_code::GUARD_CONTINUE` still resolves.
pub use super::GUARD_CONTINUE;

/// The prompt itself, without the `<system-reminder>` blocks Omnix's loop
/// adds after it (SessionStart and UserPromptSubmit context): the CLI runs
/// those hooks itself and adds its own.
fn render_prompt(blocks: &[Block]) -> String {
    let own: Vec<Block> = blocks
        .iter()
        .filter(|b| !matches!(b, Block::Text { text } if text.starts_with("<system-reminder>")))
        .cloned()
        .collect();
    render_content(&own)
}

/// The whole conversation as one prompt, for a first turn with no CLI
/// session to resume yet: every earlier turn rendered as a plain transcript
/// line above the last user turn.
fn flatten(messages: &[Message]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let last_user = messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(messages.len() - 1);
    let transcript: Vec<String> = messages[..last_user]
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            format!("{role}: {}", render_content(&m.content))
        })
        .collect();
    let prompt = render_prompt(&messages[last_user].content);
    if transcript.is_empty() {
        prompt
    } else {
        format!("{}\n\n{}", transcript.join("\n"), prompt)
    }
}

/// Every folder an attached image was stored in, once each, so the CLI's
/// own Read may open the `Attached image: <path>` lines `render_content`
/// writes (`--add-dir`, "Additional directories to allow tool access to").
fn image_dirs(messages: &[Message]) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    for block in messages.iter().flat_map(|m| &m.content) {
        if let Block::Image { path: Some(p), .. } = block
            && let Some(dir) = std::path::Path::new(p).parent()
        {
            let dir = dir.display().to_string();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

fn render_content(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } => text.clone(),
            Block::ToolUse { id, name, input } => format!("tool_use {name} ({id}): {input}"),
            Block::ToolResult {
                id,
                content,
                is_error,
            } => format!(
                "tool_result ({id}{}): {content}",
                if *is_error { ", error" } else { "" }
            ),
            Block::Reasoning { .. } => "[reasoning omitted]".into(),
            // `claude --help` (2.1.274) documents `--input-format
            // stream-json` only as "realtime streaming input" and names no
            // image content block, so an image goes over as its stored path
            // and the CLI reads the file itself, `--add-dir` below letting
            // it past the session's own cwd.
            Block::Image { path, .. } => match path {
                Some(p) => format!("Attached image: {p}"),
                None => "[image omitted]".into(),
            },
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Provider for ClaudeCodeProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        self.run(req, &mut |_| {})
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        self.run(req, sink)
    }

    /// Forgets a deleted session (`DELETE /sessions/{id}`): kills the CLI
    /// its turn is running, if any, since a whole CLI run is one step of the
    /// loop and an abort flag would only be read once it ends; then drops
    /// its CLI resume id, its cwd and mode, and the bridge config file
    /// written for it. A turn not yet at its spawn never spawns.
    fn forget_session(&self, cache_key: &str) {
        self.live.forget(cache_key);
        self.steers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(cache_key);
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(cache_key);
        self.session_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(cache_key);
        let _ = std::fs::remove_file(mcp_config_path(cache_key));
    }

    fn shutdown(&self) {
        self.live.kill_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Request;

    #[test]
    fn an_attached_image_goes_over_as_its_path_with_its_folder_added() {
        let p = ClaudeCodeProvider::new("claude", std::env::temp_dir());
        let stored = std::env::temp_dir().join("att").join("t-1-square.png");
        let req = Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![
                    Block::Text {
                        text: "What colour is this square?".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "iVBO".into(),
                        path: Some(stored.display().to_string()),
                    },
                ],
            }],
            ..Default::default()
        };
        let (cmd, prompt) = p.build_command(&req, None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(prompt.contains("What colour is this square?"), "{prompt}");
        assert!(
            prompt.contains(&format!("Attached image: {}", stored.display())),
            "{prompt}"
        );
        assert!(!prompt.contains("iVBO"));
        let dir = stored.parent().unwrap().display().to_string();
        assert!(args.windows(2).any(|w| w[0] == "--add-dir" && w[1] == dir));
    }

    /// A batch file (Windows) or shell script (elsewhere) standing in for
    /// `claude`: it prints a canned `stream-json` transcript and ignores its
    /// argv, except that it records the argv it was called with to a file
    /// next to it, so a test can assert on the flags actually sent (the
    /// `--resume` flag on a second turn, in particular), and the prompt its
    /// stdin carried to `stdin.log`, each call's closed by an `---END---`
    /// line (`prompts`). It reads that first stream-json line only, as the
    /// real CLI does not wait for stdin to close before it answers.
    fn fake_claude(dir: &std::path::Path, transcript: &str) -> PathBuf {
        let out = dir.join("out.ndjson");
        std::fs::write(&out, transcript).unwrap();
        let argv_log = dir.join("argv.log");
        let stdin_log = dir.join("stdin.log");
        if cfg!(windows) {
            let script = dir.join("fake_claude.bat");
            // `set /p` stops at 1024 characters; PowerShell reads a whole
            // line of any length.
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\necho %* >> \"{argv}\"\r\npowershell -NoProfile -Command \"Add-Content -LiteralPath '{stdin}' -Value ([Console]::In.ReadLine())\"\r\necho ---END--->> \"{stdin}\"\r\ntype \"{out}\"\r\n",
                    argv = argv_log.display(),
                    stdin = stdin_log.display(),
                    out = out.display()
                ),
            )
            .unwrap();
            script
        } else {
            let script = dir.join("fake_claude.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\necho \"$@\" >> \"{argv}\"\nhead -n 1 >> \"{stdin}\"\necho ---END--- >> \"{stdin}\"\ncat \"{out}\"\n",
                    argv = argv_log.display(),
                    stdin = stdin_log.display(),
                    out = out.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                wait_out_text_busy(&script);
            }
            script
        }
    }

    /// Another test thread that forked while `script` was
    /// open for writing holds it until its child execs, and a spawn
    /// meanwhile fails with ETXTBSY (os error 26): run the script with
    /// `DRY_RUN` set, which every fake here exits on at once, until a
    /// spawn is no longer refused, bounded, before the provider spawns it.
    /// Every fake that writes its script calls this after its last write.
    #[cfg(unix)]
    fn wait_out_text_busy(script: &std::path::Path) {
        for _ in 0..250 {
            match crate::process::command(script)
                .env("DRY_RUN", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
            {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                _ => return,
            }
        }
    }

    /// The prompt each `fake_claude` call read from its stdin, in order:
    /// the text of its stream-json user line.
    fn prompts(dir: &std::path::Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join("stdin.log")).unwrap_or_default();
        text.lines()
            .filter(|l| !l.trim().is_empty() && l.trim() != "---END---")
            .map(|l| {
                let line: Value = serde_json::from_str(l).expect("a stream-json user line");
                assert_eq!(line["type"], "user", "{l}");
                line["message"]["content"].as_str().unwrap().to_string()
            })
            .collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omnix-cc-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn user_req(text: &str, cache_key: &str) -> Request {
        Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: text.into() }],
            }],
            cache_key: Some(cache_key.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_call_the_cli_never_returns_is_closed_as_failed_when_it_exits() {
        // The CLI streams two tool_use blocks, returns only the first, then
        // exits with no result line: the second call must still close.
        let dir = scratch("open-call");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-open\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}]}}\n",
            "{\"type\":\"assistant\",\"parent_tool_use_id\":\"a1\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"Bash\",\"input\":{\"command\":\"make\"}}]}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let mut delegated = Vec::new();
        let _ = p.stream(&user_req("build", "s-open"), &mut |ev| {
            if let StreamEvent::Delegated { item, data } = ev {
                delegated.push((item, data));
            }
        });
        let results: Vec<_> = delegated
            .iter()
            .filter(|(item, _)| item == "result")
            .collect();
        assert_eq!(results.len(), 2, "{delegated:?}");
        let (_, closed) = results[1];
        assert_eq!(closed["id"], "t2");
        assert_eq!(closed["is_error"], true);
        assert_eq!(closed["agent"], "a1", "stays under its subagent");
        assert_eq!(
            closed["content"],
            "Claude Code ended the turn before this call returned"
        );
        assert_eq!(closed["closed"], "exited", "the close says so in a field");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_deltas_a_delegated_tool_row_usage_and_stop_are_all_mapped() {
        let dir = scratch("stream");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-1\"}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{\"file_path\":\"f.txt\"}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"file contents\",\"is_error\":false}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-1\",\"total_cost_usd\":0.002,\"result\":\"hello\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"cache_read_input_tokens\":1,\"cache_creation_input_tokens\":0}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());

        let mut deltas = Vec::new();
        let mut delegated = Vec::new();
        let mut usage = None;
        let mut stop = None;
        let resp = p
            .stream(&user_req("say hello", "s1"), &mut |ev| match ev {
                StreamEvent::TextDelta(t) => deltas.push(t),
                StreamEvent::Delegated { item, data } => delegated.push((item, data)),
                StreamEvent::Usage(u) => usage = Some(u),
                StreamEvent::Stop(s) => stop = Some(s),
                _ => {}
            })
            .unwrap();

        assert_eq!(deltas, vec!["hel".to_string(), "lo".to_string()]);
        assert_eq!(delegated.len(), 2, "{delegated:?}");
        assert_eq!(delegated[0].0, "call");
        assert_eq!(delegated[0].1["name"], "Read");
        assert_eq!(delegated[1].0, "result");
        assert_eq!(delegated[1].1["content"], "file contents");
        let usage = usage.expect("usage event seen");
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 2);
        assert_eq!(usage.cache_read, 1);
        assert_eq!(stop, Some(Stop::EndTurn));
        assert_eq!(resp.stop, Stop::EndTurn);
        assert_eq!(resp.raw["total_cost_usd"], 0.002);
    }

    /// The stop a run reports when the CLI's last line is `result`.
    fn stop_of_result(tag: &str, result: &str) -> Stop {
        let dir = scratch(tag);
        let transcript = format!(
            "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}}\n{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"no\"}}]}}}}\n{result}\n"
        );
        let bin = fake_claude(&dir, &transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir);
        p.stream(&user_req("hi", tag), &mut |_| {}).unwrap().stop
    }

    /// `fake_claude`, then an exit with `code`.
    fn exiting_claude(dir: &std::path::Path, transcript: &str, code: i32) -> PathBuf {
        let script = fake_claude(dir, transcript);
        let mut body = std::fs::read_to_string(&script).unwrap();
        body.push_str(&if cfg!(windows) {
            format!("exit /b {code}\r\n")
        } else {
            format!("exit {code}\n")
        });
        std::fs::write(&script, body).unwrap();
        // Written again: the earlier wait no longer holds.
        #[cfg(unix)]
        wait_out_text_busy(&script);
        script
    }

    /// The `(kind, message)` of the `ProviderError::Cli` a run failed
    /// with, and every text delta it streamed first.
    fn cli_error_of(tag: &str, transcript: &str, code: i32) -> (&'static str, String, Vec<String>) {
        let dir = scratch(tag);
        let bin = exiting_claude(&dir, transcript, code);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir);
        let mut deltas = Vec::new();
        let e = p
            .stream(&user_req("hi", tag), &mut |ev| {
                if let StreamEvent::TextDelta(t) = ev {
                    deltas.push(t);
                }
            })
            .unwrap_err();
        match e.downcast_ref::<super::super::ProviderError>() {
            Some(super::super::ProviderError::Cli { kind, message, .. }) => {
                (kind, message.clone(), deltas)
            }
            other => panic!("expected a CLI error, got {other:?}: {e}"),
        }
    }

    /// The installed CLI's lines with its OAuth session
    /// expired, an `assistant` line holding the message and an `is_error`
    /// result under a `success` subtype, exit 1.
    #[test]
    fn an_is_error_result_is_an_auth_error_never_a_reply() {
        let (kind, message, deltas) = cli_error_of(
            "auth-expired",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
                "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Failed to authenticate: OAuth session expired and could not be refreshed\"}]},\"error\":\"authentication_failed\",\"is_api_error_message\":true}\n",
                "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"session_id\":\"s\",\"result\":\"Failed to authenticate: OAuth session expired and could not be refreshed\",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}\n",
            ),
            1,
        );
        assert_eq!(kind, "auth");
        assert_eq!(
            message,
            "Failed to authenticate: OAuth session expired and could not be refreshed\nrun claude login in a terminal, then send again"
        );
        assert!(
            deltas.is_empty(),
            "the CLI's message is no reply: {deltas:?}"
        );
    }

    #[test]
    fn an_error_subtype_is_a_cli_error_with_its_errors() {
        let (kind, message, _) = cli_error_of(
            "error-subtype",
            "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":false,\"session_id\":\"s\",\"errors\":[\"tool crashed\"],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
            0,
        );
        assert_eq!((kind, message.as_str()), ("cli", "tool crashed"));
    }

    /// What ran before the failure still counts: the error carries the
    /// run's usage and reply, and the usage is sent on as for a finished run.
    #[test]
    fn a_failed_run_keeps_its_usage_and_its_reply() {
        let dir = scratch("failed-spent");
        let bin = exiting_claude(
            &dir,
            concat!(
                "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"halfway there\"}]}}\n",
                "{\"type\":\"result\",\"subtype\":\"error_max_turns\",\"is_error\":true,\"session_id\":\"s\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}\n",
            ),
            1,
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir);
        let mut sent = None;
        let e = p
            .stream(&user_req("hi", "failed-spent"), &mut |ev| {
                if let StreamEvent::Usage(u) = ev {
                    sent = Some(u);
                }
            })
            .unwrap_err();
        assert_eq!(sent.map(|u| (u.input, u.output)), Some((7, 3)));
        match e.downcast_ref::<super::super::ProviderError>() {
            Some(super::super::ProviderError::Cli { usage, reply, .. }) => {
                assert_eq!((usage.input, usage.output), (7, 3));
                assert!(
                    matches!(reply.as_slice(), [Block::Text { text }] if text == "halfway there"),
                    "{reply:?}"
                );
            }
            other => panic!("expected a CLI error, got {other:?}"),
        }
    }

    /// A steer's clean `result` later in the same process never clears an
    /// earlier failure, as it never clears a refusal.
    #[test]
    fn a_later_clean_result_keeps_the_first_failure() {
        let (kind, message, _) = cli_error_of(
            "failure-sticky",
            concat!(
                "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"session_id\":\"s\",\"result\":\"Failed to authenticate\",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}\n",
                "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"ok\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
            ),
            0,
        );
        assert_eq!(kind, "auth");
        assert!(message.starts_with("Failed to authenticate"), "{message}");
    }

    /// The kind reads the result's first line and the subtype, never a
    /// listed error's file path.
    #[test]
    fn a_listed_error_naming_login_ts_is_a_cli_error() {
        let (kind, message, _) = cli_error_of(
            "errors-path",
            "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"session_id\":\"s\",\"errors\":[\"login.ts: unexpected token\"],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
            1,
        );
        assert_eq!(
            (kind, message.as_str()),
            ("cli", "login.ts: unexpected token")
        );
    }

    /// The `(resets_at, message)` of the `ProviderError::UsageLimit` a run
    /// failed with, and every rate limit it streamed first.
    fn usage_limit_of(tag: &str, transcript: &str) -> (Option<i64>, String, Vec<Value>) {
        let dir = scratch(tag);
        let bin = exiting_claude(&dir, transcript, 1);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir);
        let mut limits = Vec::new();
        let e = p
            .stream(&user_req("hi", tag), &mut |ev| {
                if let StreamEvent::RateLimit(limit) = ev {
                    limits.push(limit);
                }
            })
            .unwrap_err();
        match e.downcast_ref::<super::super::ProviderError>() {
            Some(super::super::ProviderError::UsageLimit { resets_at, message }) => {
                (*resets_at, message.clone(), limits)
            }
            other => panic!("expected a usage limit, got {other:?}: {e}"),
        }
    }

    /// An error result reading one of the CLI's plan limit
    /// texts is a usage limit, so the router parks the candidate and fails
    /// over: its reset the older text's own, else the last `rejected`
    /// `rate_limit_event`'s, else none. A limit in other words stays the
    /// CLI's own `rate_limit` error, which ends the turn.
    /// A CLI that says its plan limit on stderr and
    /// exits 1 with no result line is a usage limit too, as one that said
    /// it in a result line is.
    #[cfg(unix)]
    #[test]
    fn a_limit_said_on_stderr_with_no_result_line_is_a_usage_limit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("limit-stderr");
        let script = dir.join("stderr_claude.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\necho \"You've hit your session limit\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_out_text_busy(&script);
        let p = ClaudeCodeProvider::new(script.display().to_string(), dir);
        let e = p
            .stream(&user_req("hi", "limit-stderr"), &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(
                e.downcast_ref::<super::super::ProviderError>(),
                Some(super::super::ProviderError::UsageLimit { .. })
            ),
            "{e}"
        );
    }

    #[test]
    fn an_error_result_reading_a_plan_limit_is_a_usage_limit() {
        let result = |text: &str| {
            format!(
                "{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"session_id\":\"s\",\"result\":\"{text}\",\"usage\":{{\"input_tokens\":0,\"output_tokens\":0}}}}\n"
            )
        };
        let rejected = "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"resetsAt\":1790592000,\"rateLimitType\":\"five_hour\"},\"session_id\":\"s\"}\n";
        let (at, message, limits) = usage_limit_of(
            "limit-session",
            &format!(
                "{rejected}{}",
                result("You've hit your session limit, resets 3pm")
            ),
        );
        assert_eq!(at, Some(1790592000));
        assert!(message.contains("session limit"), "{message}");
        assert_eq!(limits.len(), 1, "only the event's own item: {limits:?}");

        let (at, _, limits) = usage_limit_of(
            "limit-legacy",
            &result("Claude AI usage limit reached|1790599999"),
        );
        assert_eq!(at, Some(1790599999));
        assert!(limits.is_empty(), "the router logs the hit: {limits:?}");

        let (at, _, _) = usage_limit_of("limit-bare", &result("You've hit your weekly limit"));
        assert_eq!(at, None);

        let (kind, _, _) = cli_error_of(
            "limit-other",
            &result("Request rate limit exceeded for this organization"),
            1,
        );
        assert_eq!(kind, "rate_limit");
    }

    #[test]
    fn an_exit_1_with_no_result_line_is_a_cli_error() {
        let (kind, message, _) = cli_error_of("exit-silent", "", 1);
        assert_eq!(kind, "cli");
        assert!(message.contains("with no result line"), "{message}");
    }

    #[test]
    fn a_refusal_with_is_error_stays_a_refusal() {
        let stop = stop_of_result(
            "refusal-is-error",
            r#"{"type":"result","subtype":"refusal","is_error":true,"session_id":"s","usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        assert_eq!(stop, Stop::Other("refusal".into()));
    }

    /// A policy refusal exits 0 with `is_error: false`, so the
    /// refusal is read before `is_error`, from `stop_reason` or the subtype.
    #[test]
    fn a_clean_result_with_stop_reason_refusal_is_a_refusal_stop() {
        let stop = stop_of_result(
            "refusal-stop-reason",
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"refusal","session_id":"s","usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        assert_eq!(stop, Stop::Other("refusal".into()));
    }

    #[test]
    fn a_refusal_or_model_refusal_subtype_is_a_refusal_stop() {
        for subtype in ["refusal", "model_refusal"] {
            let stop = stop_of_result(
                &format!("refusal-{subtype}"),
                &format!(
                    r#"{{"type":"result","subtype":"{subtype}","session_id":"s","usage":{{"input_tokens":1,"output_tokens":1}}}}"#
                ),
            );
            assert_eq!(stop, Stop::Other("refusal".into()), "{subtype}");
        }
    }

    #[test]
    fn a_clean_result_with_no_refusal_field_is_still_an_end_turn() {
        let stop = stop_of_result(
            "refusal-none",
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s","usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        assert_eq!(stop, Stop::EndTurn);
    }

    #[test]
    fn text_streams_whole_when_the_cli_sends_no_partial_deltas() {
        let dir = scratch("nopartial");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-2\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"whole reply\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-2\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let mut deltas = Vec::new();
        p.stream(&user_req("hi", "s2"), &mut |ev| {
            if let StreamEvent::TextDelta(t) = ev {
                deltas.push(t);
            }
        })
        .unwrap();
        assert_eq!(deltas, vec!["whole reply".to_string()]);
    }

    #[test]
    fn a_second_turn_on_the_same_cache_key_resumes_the_learned_session_id() {
        let dir = scratch("resume");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-3\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-3\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());

        p.stream(&user_req("first turn", "same-session"), &mut |_| {})
            .unwrap();
        p.stream(&user_req("second turn", "same-session"), &mut |_| {})
            .unwrap();

        let argv_log = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        let calls: Vec<&str> = argv_log.lines().collect();
        assert_eq!(calls.len(), 2, "{argv_log}");
        assert!(
            !calls[0].contains("--resume"),
            "the first turn has no session to resume yet: {}",
            calls[0]
        );
        assert!(
            calls[1].contains("--resume") && calls[1].contains("sess-3"),
            "the second turn resumes the session id learned from the first: {}",
            calls[1]
        );
        let sent = prompts(&dir);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(
            sent[1].contains("second turn") && !sent[1].contains("first turn"),
            "a resumed turn sends only the newest user text, not the whole transcript: {}",
            sent[1]
        );
    }

    /// A fresh CLI session (a fork's first turn, or the first turn after a
    /// server restart) is seeded with the whole flattened transcript, which
    /// is often past Windows' 32767-character command line (os error 206)
    /// and Linux's 128 KiB per argument (E2BIG): the prompt goes over stdin
    /// and the command line stays short.
    #[test]
    fn a_transcript_past_the_command_line_limits_goes_over_stdin() {
        let dir = scratch("bigprompt");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-big\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-big\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let file = format!("{}tail-marker", "fn main() {}\n".repeat(12_000));
        let text = |t: &str| vec![Block::Text { text: t.into() }];
        let req = Request {
            messages: vec![
                Message {
                    role: Role::User,
                    content: text(&file),
                },
                Message {
                    role: Role::Assistant,
                    content: text("read it"),
                },
                Message {
                    role: Role::User,
                    content: text("and now?"),
                },
            ],
            cache_key: Some("big".into()),
            ..Default::default()
        };
        assert!(file.len() > 140_000);
        let (cmd, _) = p.build_command(&req, None);
        let argv: usize = cmd.get_args().map(|a| a.len() + 1).sum();
        assert!(argv < 8_192, "argv is {argv} bytes");

        p.stream(&req, &mut |_| {}).unwrap();
        let sent = prompts(&dir);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("tail-marker"),
            "the whole transcript arrived"
        );
        assert!(sent[0].contains("and now?"));
    }

    #[test]
    fn a_different_cache_key_starts_a_fresh_session_with_no_resume() {
        let dir = scratch("freshsession");
        let transcript = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-4\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-4\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_claude(&dir, transcript);
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        p.stream(&user_req("a", "session-a"), &mut |_| {}).unwrap();
        p.stream(&user_req("b", "session-b"), &mut |_| {}).unwrap();
        let argv_log = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        let calls: Vec<&str> = argv_log.lines().collect();
        assert!(
            !calls[1].contains("--resume"),
            "an unrelated session must not be resumed: {}",
            calls[1]
        );
    }

    #[test]
    fn permission_mode_maps_onto_the_clis_own_choices() {
        assert_eq!(map_permission_mode(PermissionMode::Default), "default");
        assert_eq!(
            map_permission_mode(PermissionMode::AcceptEdits),
            "acceptEdits"
        );
        assert_eq!(map_permission_mode(PermissionMode::Plan), "plan");
        assert_eq!(
            map_permission_mode(PermissionMode::BypassPermissions),
            "bypassPermissions"
        );
        assert_eq!(map_permission_mode(PermissionMode::DontAsk), "dontAsk");
    }

    /// The CLI has `--permission-mode auto`, so a session
    /// in `auto` passes it through unchanged.
    #[test]
    fn auto_passes_through_to_the_clis_own_auto_mode() {
        assert_eq!(parse_omnix_mode("auto"), PermissionMode::Auto);
        assert_eq!(map_permission_mode(PermissionMode::Auto), "auto");
    }

    #[test]
    fn a_configured_session_never_appends_the_workspace_instructions_the_cli_loads_itself() {
        let dir = scratch("no-append");
        let p = ClaudeCodeProvider::new("claude", dir.clone());
        p.configure_session(
            "s1",
            dir.clone(),
            PermissionMode::default(),
            "Contents of CLAUDE.md".into(),
            String::new(),
            None,
            false,
            true,
            CliCut::default(),
        );
        let req = Request {
            system: "Contents of CLAUDE.md".into(),
            cache_key: Some("s1".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd, _) = p.build_command(&req, None);
        assert!(!cmd.get_args().any(|a| a == "--append-system-prompt"));

        // Text added after the instructions still reaches the CLI, alone.
        let more = Request {
            system: "Contents of CLAUDE.md\n\nAn output style".into(),
            ..req.clone()
        };
        let args: Vec<String> = p
            .build_command(&more, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .expect("the output style was dropped");
        assert_eq!(args[at + 1], "An output style");

        let other = Request {
            system: "An output style".into(),
            ..req
        };
        let (cmd, _) = p.build_command(&other, None);
        assert!(cmd.get_args().any(|a| a == "--append-system-prompt"));
    }

    /// A repository with no CLAUDE.md loads AGENTS.md in Omnix's place; the
    /// CLI never reads it, so those sections alone are still appended.
    #[test]
    fn a_session_whose_instructions_carry_agents_md_still_appends_those_sections() {
        let dir = scratch("agents-append");
        let p = ClaudeCodeProvider::new("claude", dir.clone());
        let agents = "Contents of AGENTS.md (project instructions):\n\nAGENTS-RULES".to_string();
        let full = format!("Contents of ~/.claude/CLAUDE.md\n\n{agents}");
        p.configure_session(
            "s1",
            dir.clone(),
            PermissionMode::default(),
            full.clone(),
            agents.clone(),
            None,
            false,
            true,
            CliCut::default(),
        );
        let req = Request {
            system: full,
            cache_key: Some("s1".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd, _) = p.build_command(&req, None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .expect("AGENTS.md was dropped");
        assert_eq!(args[at + 1], agents);
    }

    #[test]
    fn the_prompt_leaves_out_the_loops_own_reminders() {
        let blocks = vec![
            Block::Text {
                text: "hello".into(),
            },
            Block::Text {
                text: "<system-reminder>\nUserPromptSubmit hook additional context: x\n</system-reminder>".into(),
            },
        ];
        assert_eq!(render_prompt(&blocks), render_content(&blocks[..1]));
    }

    #[test]
    fn build_command_carries_model_effort_system_and_allowed_tools() {
        let dir = scratch("build");
        let mut p = ClaudeCodeProvider::new("claude", dir.clone());
        p.allowed_tools = vec!["Read".into(), "Edit".into()];
        p.disallowed_tools = vec!["Bash".into()];
        let req = Request {
            model: "claude-sonnet-5".into(),
            effort: Some("high".into()),
            system: "be terse".into(),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd, _) = p.build_command(&req, None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--model" && w[1] == "claude-sonnet-5")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--effort" && w[1] == "high")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == "be terse")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--allowedTools" && w[1] == "Read,Edit")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--disallowedTools" && w[1] == "Bash")
        );
        assert!(args.iter().any(|a| a == "--include-partial-messages"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--output-format" && w[1] == "stream-json")
        );
    }

    /// `with_env` reaches every run's command, so a pasted
    /// `CLAUDE_CODE_OAUTH_TOKEN` authenticates the CLI.
    #[test]
    fn with_env_sets_the_variables_on_the_command() {
        let p = ClaudeCodeProvider::new("claude", scratch("env")).with_env(Arc::new(RwLock::new(
            vec![("CLAUDE_CODE_OAUTH_TOKEN".into(), "t0k".into())],
        )));
        let (cmd, _) = p.build_command(&Request::default(), None);
        let set: Vec<_> = cmd.get_envs().collect();
        assert!(
            set.iter()
                .any(|(k, v)| { *k == "CLAUDE_CODE_OAUTH_TOKEN" && v.is_some_and(|v| v == "t0k") })
        );
    }

    /// A typed child agent's session runs the CLI as that agent: defined
    /// inline, selected, and its prompt no longer appended after the rest
    /// of the system text.
    #[test]
    fn a_configured_agent_goes_over_as_agents_and_agent_and_leaves_the_append() {
        let cwd = scratch("agent");
        let p = ClaudeCodeProvider::new("claude", cwd.clone());
        let reviewer = Agent {
            name: "reviewer".into(),
            description: "Reviews diffs".into(),
            tools: Some(vec!["Read".into(), "Grep".into()]),
            disallowed_tools: vec![],
            model: Some("haiku".into()),
            effort: Some("medium".into()),
            prompt: "REVIEW PROMPT".into(),
            // Read inline: `configure` below says the CLI does not read it.
            path: PathBuf::from("/home/u/.claude/agents/reviewer.md"),
            claude_only: vec![],
            claude_fields: Default::default(),
        };
        let configure = |agent: Option<Agent>, cli_reads: bool| {
            p.configure_session(
                "child",
                cwd.clone(),
                PermissionMode::default(),
                String::new(),
                String::new(),
                agent,
                cli_reads,
                false,
                CliCut::default(),
            )
        };
        let mut flat = serde_json::Map::new();
        flat.insert("permissionMode".into(), json!("plan"));
        flat.insert("isolation".into(), json!("worktree"));
        flat.insert("maxTurns".into(), json!(5));
        let reviewer = Agent {
            claude_only: vec![
                "permissionMode".into(),
                "isolation".into(),
                "maxTurns".into(),
                "hooks".into(),
            ],
            claude_fields: flat,
            ..reviewer
        };
        configure(Some(reviewer.clone()), false);
        let req = Request {
            model: "claude-haiku-4".into(),
            system: "extra text\n\nREVIEW PROMPT".into(),
            cache_key: Some("child".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--agents").expect("--agents");
        let defs: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(defs["reviewer"]["prompt"], "REVIEW PROMPT");
        assert_eq!(defs["reviewer"]["tools"], json!(["Read", "Grep"]));
        assert_eq!(defs["reviewer"]["effort"], "medium");
        assert!(defs["reviewer"].get("model").is_none(), "{defs}");
        // The claude only fields it could read go over too, as the CLI's
        // own `--agents` schema takes them.
        assert_eq!(defs["reviewer"]["permissionMode"], "plan");
        // `isolation` is Omnix's own to apply.
        assert!(defs["reviewer"].get("isolation").is_none(), "{defs}");
        assert_eq!(defs["reviewer"]["maxTurns"], 5);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--agent" && w[1] == "reviewer")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == "extra text"),
            "{args:?}"
        );
        // A child that may not spawn gets neither the CLI's Agent tool nor
        // the bridge's spawn_agent, as a Claude Code subagent has none.
        assert!(
            args.windows(2).any(
                |w| w[0] == "--disallowedTools"
                    && w[1] == "Agent,Task,mcp__omnix__spawn_agent,mcp__omnix__agent_wait,mcp__omnix__agent_send,mcp__omnix__agent_stop"
            ),
            "{args:?}"
        );

        // A file the CLI reads itself, every field included: only
        // `--agent` names it.
        let reviewer_inline = reviewer.clone();
        configure(Some(reviewer), true);
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "--agents"), "{args:?}");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--agent" && w[1] == "reviewer")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == "extra text"),
            "{args:?}"
        );

        // An empty tools line is no tool, inline as in the file.
        configure(
            Some(Agent {
                name: "mute".into(),
                tools: Some(vec![]),
                ..reviewer_inline.clone()
            }),
            false,
        );
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--agents").expect("--agents");
        let defs: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(defs["mute"]["tools"], json!([]), "{defs}");

        // Inline names are the CLI's own.
        configure(
            Some(Agent {
                name: "named".into(),
                tools: Some(vec![
                    "read_file".into(),
                    "hello_echo".into(),
                    "mcp__github".into(),
                ]),
                disallowed_tools: vec!["run_command".into()],
                ..reviewer_inline.clone()
            }),
            false,
        );
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--agents").expect("--agents");
        let defs: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(
            defs["named"]["tools"],
            json!(["Read", "mcp__omnix__hello_echo", "mcp__github"]),
            "{defs}"
        );
        assert_eq!(
            defs["named"]["disallowedTools"],
            json!(["Bash", "PowerShell"]),
            "{defs}"
        );

        // A cap goes over as the CLI's own `--tools`, beside the file the
        // CLI reads itself, and an empty one disables every built-in tool.
        for (tools, flag) in [(vec!["Read".to_string()], "Read"), (vec![], "")] {
            p.configure_session(
                "child",
                cwd.clone(),
                PermissionMode::default(),
                String::new(),
                String::new(),
                Some(reviewer_inline.clone()),
                true,
                true,
                CliCut {
                    tools: Some(tools),
                    ..CliCut::default()
                },
            );
            let args: Vec<String> = p
                .build_command(&req, None)
                .0
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(
                args.windows(2).any(|w| w[0] == "--tools" && w[1] == flag),
                "{args:?}"
            );
            assert!(!args.iter().any(|a| a == "--agents"), "{args:?}");
            assert!(!args.iter().any(|a| a == "--disallowedTools"), "{args:?}");
            assert!(!args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
        }
        // A cap that refuses a server and keeps none goes over as its
        // disallow and the strict MCP config.
        p.configure_session(
            "child",
            cwd.clone(),
            PermissionMode::default(),
            String::new(),
            String::new(),
            Some(reviewer_inline.clone()),
            true,
            true,
            CliCut {
                tools: Some(vec!["Read".into()]),
                disallowed: vec!["mcp__github".into()],
                strict_mcp: true,
            },
        );
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--disallowedTools" && w[1] == "mcp__github"),
            "{args:?}"
        );
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");

        configure(None, false);
        let args: Vec<String> = p
            .build_command(&req, None)
            .0
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "--agent"));
    }

    /// `configure_session` (`apps/omnix/src/turn.rs`'s
    /// `configure_claude_code`) overrides the cwd and mode a shared provider
    /// instance was constructed with, for one `cache_key` only; a second,
    /// unconfigured session keeps the constructor's own default.
    #[test]
    fn configure_session_overrides_cwd_and_mode_for_that_cache_key_only() {
        let default_dir = scratch("cfg-default");
        let session_dir = scratch("cfg-session");
        let p = ClaudeCodeProvider::new("claude", default_dir.clone());

        let req = Request {
            cache_key: Some("configured".into()),
            ..Default::default()
        };
        assert_eq!(p.resolved_cwd(&req), default_dir);
        assert_eq!(p.resolved_permission_mode(&req), PermissionMode::Default);

        p.configure_session(
            "configured",
            session_dir.clone(),
            PermissionMode::AcceptEdits,
            String::new(),
            String::new(),
            None,
            false,
            true,
            CliCut::default(),
        );
        assert_eq!(p.resolved_cwd(&req), session_dir);
        assert_eq!(
            p.resolved_permission_mode(&req),
            PermissionMode::AcceptEdits
        );

        let other = Request {
            cache_key: Some("unconfigured".into()),
            ..Default::default()
        };
        assert_eq!(p.resolved_cwd(&other), default_dir);
        assert_eq!(p.resolved_permission_mode(&other), PermissionMode::Default);
    }

    /// A resumed call is sent the person's text only while it is the newest
    /// message; after a cut run (a step or the closing results last) it is
    /// told to carry on, never sent the text again.
    #[test]
    fn a_resumed_prompt_never_repeats_the_text_a_cut_run_already_had() {
        let msg = |role, blocks: Vec<Block>| Message {
            role,
            content: blocks,
        };
        let text = |t: &str| Block::Text { text: t.into() };
        let said = vec![msg(Role::User, vec![text("list it")])];
        assert_eq!(resume_prompt(&said), "list it");
        let cut = vec![
            msg(Role::User, vec![text("list it")]),
            msg(
                Role::Assistant,
                vec![Block::ToolUse {
                    id: "tu1".into(),
                    name: "Bash".into(),
                    input: json!({}),
                }],
            ),
            msg(
                Role::User,
                vec![
                    Block::ToolResult {
                        id: "tu1".into(),
                        content: json!("aborted"),
                        is_error: true,
                    },
                    text("<system-reminder>x</system-reminder>"),
                ],
            ),
        ];
        assert_eq!(resume_prompt(&cut), GUARD_CONTINUE);
        let stepped = vec![
            msg(Role::User, vec![text("list it")]),
            msg(Role::Assistant, vec![text("step one")]),
        ];
        assert_eq!(resume_prompt(&stepped), GUARD_CONTINUE);
        assert_eq!(resume_prompt(&[]), "");
    }

    /// A deleted session (`forget_session`) falls back to the constructor's
    /// own cwd and mode, resumes nothing, and leaves no bridge config file.
    #[test]
    fn forget_session_drops_the_resume_id_the_config_and_the_bridge_file() {
        let default_dir = scratch("forget-default");
        let p = ClaudeCodeProvider::new("claude", default_dir.clone());
        let key = "forget-me-s1";
        let req = Request {
            cache_key: Some(key.into()),
            ..Default::default()
        };
        p.configure_session(
            key,
            scratch("forget-session"),
            PermissionMode::Plan,
            String::new(),
            String::new(),
            None,
            false,
            false,
            CliCut::default(),
        );
        p.remember_session(&req, "cli-session");
        let bridge = mcp_config_path(key);
        std::fs::create_dir_all(bridge.parent().unwrap()).unwrap();
        std::fs::write(&bridge, "{}").unwrap();

        p.forget_session(key);
        assert_eq!(p.resolved_cwd(&req), default_dir);
        assert_eq!(p.resolved_permission_mode(&req), PermissionMode::Default);
        assert_eq!(p.resume_id(&req), None);
        assert!(!bridge.exists());
    }

    /// A session deleted while its CLI runs (`forget_session` mid turn):
    /// the CLI is killed at once with everything it started, rather than
    /// left to finish detached, and its session id is not put back as a
    /// resume id when it exits. On Unix the fake CLI starts a background
    /// `sleep` the way a Bash tool starts a dev server, and that grandchild
    /// must die with it.
    #[test]
    fn forget_session_kills_a_running_cli_and_its_children_and_remembers_no_resume_id() {
        let (p, req) = kill_mid_run("forget-live", Some("forget-live-s1"), |p| {
            p.forget_session("forget-live-s1")
        });
        assert_eq!(p.resume_id(&req), None);
    }

    /// `omnix serve`'s or `omnix run`'s Ctrl+C (`Provider::shutdown`): the
    /// CLI sits in its own process group, out of the terminal's signal, so
    /// shutdown kills it and its children, and no later run may spawn one.
    #[test]
    fn shutdown_kills_a_running_cli_and_its_children_and_spawns_no_more() {
        let (p, _) = kill_mid_run("shutdown-live", Some("shutdown-live-s1"), |p| p.shutdown());
        let err = p
            .stream(&user_req("again", "shutdown-live-s2"), &mut |_| {})
            .unwrap_err();
        assert_eq!(err.to_string(), "omnix is shutting down");
    }

    /// A `Request` built with `..Default::default()` has no `cache_key`:
    /// `omnix bench`, the probe and `compact::own_summarize` run the CLI
    /// that way. Its process group still leaves the terminal's, so a
    /// Ctrl+C never reaches it, and only `shutdown` can end it: every
    /// spawned CLI is tracked, keyed or not.
    #[test]
    fn shutdown_kills_a_running_cli_started_with_no_cache_key() {
        let (p, _) = kill_mid_run("shutdown-keyless", None, |p| p.shutdown());
        let mut req = user_req("again", "unused");
        req.cache_key = None;
        // Refused as a shutdown, never as a deleted session.
        let err = p.stream(&req, &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "omnix is shutting down");
    }

    /// Starts a fake CLI that hangs with a background `sleep`, runs `kill`
    /// once it is up, and asserts the run ends early and, on Linux, that the
    /// grandchild died with it. `key` is the request's `cache_key`. The CLI
    /// streams one `tool_use` first, and the kill closes it with exactly one
    /// `aborted` result, the contract's word for an abort's open calls.
    fn kill_mid_run(
        tag: &str,
        key: Option<&str>,
        kill: impl FnOnce(&ClaudeCodeProvider),
    ) -> (std::sync::Arc<ClaudeCodeProvider>, Request) {
        let (p, req, _) = slow_run(tag, key, None, kill);
        (p, req)
    }

    /// [`kill_mid_run`] on a provider watched by `stall`, also returning
    /// the run's error.
    fn slow_run(
        tag: &str,
        key: Option<&str>,
        stall: Option<Stall>,
        kill: impl FnOnce(&ClaudeCodeProvider),
    ) -> (std::sync::Arc<ClaudeCodeProvider>, Request, anyhow::Error) {
        let dir = scratch(tag);
        let started = dir.join("started");
        let init = "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"late\"}";
        let tool = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\",\"input\":{}}]}}";
        let bin = if cfg!(windows) {
            let script = dir.join("slow_claude.bat");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\necho {init}\r\necho {tool}\r\necho x> \"{}\"\r\nping -n 30 127.0.0.1 >nul\r\n",
                    started.display()
                ),
            )
            .unwrap();
            script
        } else {
            let script = dir.join("slow_claude.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\necho '{init}'\necho '{tool}'\nsleep 30 &\necho $! > '{}'\nwait\n",
                    started.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                // The dry run exits before the background sleep starts.
                wait_out_text_busy(&script);
            }
            script
        };
        let mut p = ClaudeCodeProvider::new(bin.display().to_string(), dir);
        if let Some(stall) = stall {
            p = p.with_stall(stall);
        }
        let p = std::sync::Arc::new(p);
        let mut req = user_req("hang", "unused");
        req.cache_key = key.map(str::to_string);
        // Killed only once the call is open: under load the reader can lag
        // the script's `started` file, and a kill before it read the
        // tool_use leaves no call to close.
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = {
            let (p, req, opened) = (p.clone(), req.clone(), opened.clone());
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let out = p.stream(&req, &mut |ev| {
                    if let StreamEvent::Delegated { item, data } = ev {
                        if item == "call" {
                            opened.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        seen.push((item, data));
                    }
                });
                (out, seen)
            })
        };
        let start = std::time::Instant::now();
        while std::fs::read_to_string(&started).map_or(true, |s| s.trim().is_empty())
            || !opened.load(std::sync::atomic::Ordering::SeqCst)
        {
            if runner.is_finished() {
                match runner.join().unwrap().0 {
                    Err(e) => panic!("the run ended before the CLI started: {e}"),
                    Ok(_) => panic!("the run finished before the CLI started"),
                }
            }
            assert!(start.elapsed().as_secs() < 10, "the CLI never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        kill(&p);
        let (outcome, seen) = runner.join().unwrap();
        let Err(error) = outcome else {
            panic!("a killed run is not a finished turn");
        };
        let results: Vec<_> = seen.iter().filter(|(item, _)| item == "result").collect();
        assert_eq!(results.len(), 1, "one close per open call: {seen:?}");
        assert_eq!(results[0].1["id"], "t1", "{seen:?}");
        assert_eq!(results[0].1["is_error"], true, "{seen:?}");
        assert_eq!(results[0].1["content"], "aborted", "{seen:?}");
        assert_eq!(results[0].1["closed"], "aborted", "{seen:?}");
        assert!(
            start.elapsed().as_secs() < 20,
            "the CLI ran on after the kill"
        );
        #[cfg(target_os = "linux")]
        {
            // Killed means gone or a zombie nobody reaped yet.
            let pid = std::fs::read_to_string(&started).unwrap();
            let stat = format!("/proc/{}/stat", pid.trim());
            let alive = || {
                std::fs::read_to_string(&stat).is_ok_and(|s| {
                    s.rsplit(')')
                        .next()
                        .is_some_and(|rest| rest.trim_start().starts_with(|c| c != 'Z'))
                })
            };
            let start = std::time::Instant::now();
            while alive() {
                assert!(start.elapsed().as_secs() < 5, "the CLI's child outlived it");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        (p, req, error)
    }

    /// A CLI silent past the watchdog's `kill` is
    /// killed with its children, its open call closes as aborted, and the
    /// turn fails saying why, after one warning.
    #[test]
    fn a_cli_silent_past_the_stall_kill_is_stopped_and_says_so() {
        let warned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = warned.clone();
        let stall = Stall {
            warn: std::time::Duration::from_secs(1),
            kill: Some(std::time::Duration::from_secs(2)),
            on_stall: std::sync::Arc::new(move |_, _| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            paused: None,
        };
        let (_, _, error) = slow_run("stall-kill", Some("stall-kill-s1"), Some(stall), |_| {});
        assert_eq!(
            error.to_string(),
            "the CLI went silent for 2s and was stopped"
        );
        assert_eq!(warned.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A session forgotten before its turn reaches the spawn (the delete
    /// landed between the loop's stop check and `cmd.spawn()`): no CLI
    /// starts, nothing is remembered, and no bridge config is left behind.
    #[test]
    fn a_forgotten_session_never_spawns_its_cli() {
        let dir = scratch("forget-before");
        let marker = dir.join("ran");
        let p = ClaudeCodeProvider::new(marker.display().to_string(), dir);
        p.configure_bridge(PathBuf::from("omnix"), 1, "t".into());
        let req = user_req("hi", "forget-before-s1");
        p.forget_session("forget-before-s1");
        let err = p.stream(&req, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("deleted"), "{err}");
        assert_eq!(p.resume_id(&req), None);
        assert!(!mcp_config_path("forget-before-s1").exists());
    }

    /// `configure_bridge` (`docs/omnix.md` 4.16): a
    /// session with a `cache_key` gets `--mcp-config` naming this same
    /// executable and session, plus `--permission-prompt-tool
    /// mcp__omnix__approve`; a caller with no `cache_key` (the standalone
    /// `omnix run --tools` CLI) gets neither, since `build_command` has no
    /// session id to hand the bridge.
    #[test]
    fn configure_bridge_adds_the_mcp_config_and_prompt_tool_flags() {
        let dir = scratch("bridge");
        let p = ClaudeCodeProvider::new("claude", dir.clone());
        p.configure_bridge(PathBuf::from("/path/to/omnix"), 4123, "tok-1".into());

        let req = user_req("hi", "sess-bridge");
        let (cmd, _) = p.build_command(&req, None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let config_arg = args
            .windows(2)
            .find(|w| w[0] == "--mcp-config")
            .map(|w| w[1].clone())
            .expect("--mcp-config present");
        // The argument is a path; the token never appears in `args`.
        assert!(!args.iter().any(|a| a.contains("tok-1")), "{args:?}");
        let mcp_config = std::fs::read_to_string(&config_arg).expect("the config file exists");
        assert!(mcp_config.contains("\"omnix\""));
        assert!(mcp_config.contains("sess-bridge"));
        assert!(mcp_config.contains("4123"));
        // The token rides in the mcp config's own `env` map (`OMNIX_MCP_TOKEN`),
        // never as a bare argument any process lister could read.
        let parsed: serde_json::Value = serde_json::from_str(&mcp_config).unwrap();
        assert_eq!(
            parsed["mcpServers"]["omnix"]["env"]["OMNIX_MCP_TOKEN"],
            "tok-1"
        );
        assert!(
            !parsed["mcpServers"]["omnix"]["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == Some("--token"))
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--permission-prompt-tool" && w[1] == "mcp__omnix__approve")
        );

        let no_session_req = Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd2, _) = p.build_command(&no_session_req, None);
        let args2: Vec<String> = cmd2
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args2.contains(&"--mcp-config".to_string()),
            "no cache_key means no session for the bridge to name: {args2:?}"
        );
    }

    #[test]
    fn parse_omnix_mode_maps_every_session_row_mode_string() {
        assert_eq!(parse_omnix_mode("default"), PermissionMode::Default);
        assert_eq!(parse_omnix_mode("plan"), PermissionMode::Plan);
        assert_eq!(parse_omnix_mode("acceptEdits"), PermissionMode::AcceptEdits);
        assert_eq!(parse_omnix_mode("dontAsk"), PermissionMode::DontAsk);
        assert_eq!(
            parse_omnix_mode("bypassPermissions"),
            PermissionMode::BypassPermissions
        );
        assert_eq!(
            parse_omnix_mode("something-unknown"),
            PermissionMode::Default
        );
    }

    /// A test inbox: hands out `waiting` once, records what comes back.
    /// Unix only, as every test using it (and `Drip`) drives a fake CLI
    /// written as a shell script.
    #[cfg(unix)]
    #[derive(Default)]
    struct Inbox {
        waiting: Mutex<Vec<Steer>>,
        returned: Mutex<Vec<String>>,
    }

    #[cfg(unix)]
    impl Steers for Inbox {
        fn take(&self) -> Vec<Steer> {
            std::mem::take(&mut *self.waiting.lock().unwrap())
        }
        fn put_back(&self, steers: Vec<Steer>) {
            self.returned
                .lock()
                .unwrap()
                .extend(steers.into_iter().map(|s| s.text));
        }
    }

    /// Hands out one steer per take, so a later steer comes only once the
    /// CLI has taken the one before.
    #[cfg(unix)]
    #[derive(Default)]
    struct Drip {
        waiting: Mutex<VecDeque<Steer>>,
        returned: Mutex<Vec<String>>,
    }

    #[cfg(unix)]
    impl Steers for Drip {
        fn take(&self) -> Vec<Steer> {
            self.waiting
                .lock()
                .unwrap()
                .pop_front()
                .into_iter()
                .collect()
        }
        fn put_back(&self, steers: Vec<Steer>) {
            self.returned
                .lock()
                .unwrap()
                .extend(steers.into_iter().map(|s| s.text));
        }
    }

    /// A steer the CLI took before its refusal
    /// runs on and ends in a `result` of its own, which leaves the turn
    /// refused; and no steer is written once the refusal was read.
    #[cfg(unix)]
    #[test]
    fn a_refusal_stays_the_stop_and_no_steer_follows_it() {
        let dir = scratch("refusal-sticky");
        let rest = dir.join("rest.log");
        let bin = scripted_claude(
            &dir,
            &format!(
                concat!(
                    "IFS= read -r one\n",
                    "echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"stop_reason\":\"refusal\",\"session_id\":\"s\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
                    "echo \"$one\" | sed 's/}}$/,\"isReplay\":true}}/'\n",
                    "(cat > '{rest}') 2>/dev/null &\n",
                    "sleep 1\n",
                ),
                rest = rest.display()
            ),
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let drip = Arc::new(Drip::default());
        drip.waiting
            .lock()
            .unwrap()
            .extend([Steer::user("one"), Steer::user("two")]);
        p.configure_steers("k", drip.clone());
        let resp = p.stream(&user_req("go", "k"), &mut |_| {}).unwrap();
        assert_eq!(resp.stop, Stop::Other("refusal".into()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(std::fs::read_to_string(&rest).unwrap_or_default(), "");
        assert_eq!(*drip.waiting.lock().unwrap(), [Steer::user("two")]);
        assert!(drip.returned.lock().unwrap().is_empty());
    }

    /// A shell script standing in for `claude`: it reads the prompt line,
    /// then runs `body`, then answers `result`.
    #[cfg(unix)]
    fn scripted_claude(dir: &std::path::Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("steer_claude.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\nIFS= read -r prompt\necho '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}}'\n{body}\necho '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_out_text_busy(&script);
        script
    }

    /// A steer waiting while the CLI runs goes in as a stream-json user
    /// line, and the CLI's echo of it (`isReplay`) is reported as a
    /// `steer` step where it landed, between the tool result before it and
    /// the text after it, as the `user` item it is logged as: a parent
    /// agent's keeps `from: "parent"` through the echo.
    #[cfg(unix)]
    #[test]
    fn a_steer_is_written_to_the_running_cli_and_reported_when_it_echoes() {
        let dir = scratch("steer-echo");
        let bin = scripted_claude(
            &dir,
            concat!(
                "echo '{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}]}}'\n",
                "IFS= read -r steer\n",
                "echo \"$steer\" | sed 's/}$/,\"isReplay\":true}/'\n",
                "echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}'",
            ),
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let inbox = Arc::new(Inbox::default());
        inbox
            .waiting
            .lock()
            .unwrap()
            .push(Steer::parent("also \"this\""));
        p.configure_steers("k", inbox.clone());
        let mut seen = Vec::new();
        p.stream(&user_req("go", "k"), &mut |ev| match ev {
            StreamEvent::Delegated { item, data } => seen.push(format!("{item}:{data}")),
            StreamEvent::TextDelta(t) => seen.push(format!("text:{t}")),
            _ => {}
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                r#"result:{"content":"ok","id":"t1","is_error":false}"#,
                r#"steer:{"from":"parent","steer":true,"text":"also \"this\""}"#,
                "text:done",
            ]
        );
        assert!(inbox.returned.lock().unwrap().is_empty());
    }

    /// The CLI's echo of the prompt never takes a queued steer with the
    /// same text twice: the steer is reported once, and nothing is handed
    /// back to run a second time.
    #[cfg(unix)]
    #[test]
    fn the_prompts_own_echo_never_takes_a_steer_that_reads_the_same() {
        let dir = scratch("steer-prompt-echo");
        let bin = scripted_claude(
            &dir,
            concat!(
                "echo \"$prompt\" | sed 's/}$/,\"isReplay\":true}/'\n",
                "IFS= read -r steer\n",
                "echo \"$steer\" | sed 's/}$/,\"isReplay\":true}/'\n",
            ),
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let inbox = Arc::new(Inbox::default());
        inbox.waiting.lock().unwrap().push(Steer::user("go"));
        p.configure_steers("k", inbox.clone());
        let mut steers = 0;
        p.stream(&user_req("go", "k"), &mut |ev| {
            if matches!(ev, StreamEvent::Delegated { ref item, .. } if item == "steer") {
                steers += 1;
            }
        })
        .unwrap();
        assert_eq!(steers, 1);
        assert!(inbox.returned.lock().unwrap().is_empty());
    }

    /// A steer the CLI echoed in another shape is logged once the next
    /// steer's echo matches, rather than holding every later steer back to
    /// run a second time as the next turn.
    #[cfg(unix)]
    #[test]
    fn a_reshaped_echo_does_not_hold_back_the_steers_after_it() {
        let dir = scratch("steer-reshaped");
        let bin = scripted_claude(
            &dir,
            concat!(
                "IFS= read -r first\n",
                "IFS= read -r second\n",
                "echo '{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"reshaped\"},\"isReplay\":true}'\n",
                "echo \"$second\" | sed 's/}$/,\"isReplay\":true}/'\n",
            ),
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let inbox = Arc::new(Inbox::default());
        inbox
            .waiting
            .lock()
            .unwrap()
            .extend([Steer::user("one"), Steer::user("two")]);
        p.configure_steers("k", inbox.clone());
        let mut steers = Vec::new();
        p.stream(&user_req("go", "k"), &mut |ev| {
            if let StreamEvent::Delegated { item, data } = ev
                && item == "steer"
            {
                steers.push(data["text"].as_str().unwrap_or_default().to_string());
            }
        })
        .unwrap();
        assert_eq!(steers, ["one", "two"]);
        assert!(inbox.returned.lock().unwrap().is_empty());
    }

    #[test]
    fn a_steer_matches_its_echo_across_crlf_and_edge_whitespace() {
        assert_eq!(replay_key(" a\r\nb\n"), replay_key("a\nb"));
    }

    /// A steer the CLI took as a further run in the same process ends in a
    /// second `result` line; the turn's usage counts both runs.
    #[cfg(unix)]
    #[test]
    fn usage_sums_every_result_line_of_one_cli_run() {
        let dir = scratch("steer-usage");
        let bin = scripted_claude(
            &dir,
            "echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20,\"cache_read_input_tokens\":5}}'",
        );
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let resp = p.stream(&user_req("go", "k"), &mut |_| {}).unwrap();
        assert_eq!(
            (resp.usage.input, resp.usage.output, resp.usage.cache_read),
            (11, 21, 5)
        );
    }

    /// A steer written to a CLI that answers without reading it is handed
    /// back, never lost, and the run still ends.
    #[cfg(unix)]
    #[test]
    fn a_steer_the_cli_never_read_is_put_back() {
        let dir = scratch("steer-back");
        let bin = scripted_claude(&dir, "sleep 0.5");
        let p = ClaudeCodeProvider::new(bin.display().to_string(), dir.clone());
        let inbox = Arc::new(Inbox::default());
        inbox.waiting.lock().unwrap().push(Steer::user("late"));
        p.configure_steers("k", inbox.clone());
        let start = std::time::Instant::now();
        p.stream(&user_req("go", "k"), &mut |_| {}).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(*inbox.returned.lock().unwrap(), ["late"]);
    }
}

//! `hooks` settings: the events Omnix raises (`docs/omnix.md` 4.15),
//! `type: command` run as a child process with the same stdin JSON, exit
//! codes and stdout JSON schema Claude Code uses, so a hook a project wrote
//! for Claude Code behaves the same way under Omnix; `prompt` and `http`
//! here too, and `agent`, `mcp_tool` and `async` command hooks through the
//! server's `HookHost`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::settings::{HookLevel, Settings};

/// The hook events Omnix raises (`docs/omnix.md` 4.15): every one below.
/// `ApprovalRequested` and `ApprovalResolved` are Omnix's own, Hermes's
/// human input observers. Claude Code names more (`Setup`,
/// `UserPromptExpansion`, `Elicitation`, and so on, listed in 4.15 with why
/// each is not raised); an event Omnix does not raise is simply never
/// looked up in `HooksConfig`.
/// The events Claude Code names that Omnix's settings hooks never raise
/// (the hooks doc's lifecycle table, read 2026-11-25); the session's
/// `settings` notice tells a hook on one from a misspelt key, and mods read
/// the same list as `mods::events::CLASSIC_NOT_RAISED`.
pub const NOT_RAISED: &[&str] = &[
    "UserPromptExpansion",
    "PreSkillShellCommand",
    "Setup",
    "TeammateIdle",
    "TaskCreated",
    "TaskCompleted",
    "Elicitation",
    "ElicitationResult",
    "ConfigChange",
    "WorktreeCreate",
    "WorktreeRemove",
    "DirectoryAdded",
    "MessageDisplay",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Event {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    SubagentStart,
    SubagentStop,
    Notification,
    PreCompact,
    PostCompact,
    SessionEnd,
    StopFailure,
    PostToolBatch,
    InstructionsLoaded,
    PermissionDenied,
    CwdChanged,
    FileChanged,
    PreModelSwitch,
    PostModelSwitch,
    ApprovalRequested,
    ApprovalResolved,
}

impl Event {
    /// Every event Omnix raises.
    pub const ALL: [Event; 23] = [
        Event::SessionStart,
        Event::UserPromptSubmit,
        Event::PreToolUse,
        Event::PermissionRequest,
        Event::PostToolUse,
        Event::PostToolUseFailure,
        Event::Stop,
        Event::SubagentStart,
        Event::SubagentStop,
        Event::Notification,
        Event::PreCompact,
        Event::PostCompact,
        Event::SessionEnd,
        Event::StopFailure,
        Event::PostToolBatch,
        Event::InstructionsLoaded,
        Event::PermissionDenied,
        Event::CwdChanged,
        Event::FileChanged,
        Event::PreModelSwitch,
        Event::PostModelSwitch,
        Event::ApprovalRequested,
        Event::ApprovalResolved,
    ];

    /// The event a settings key names, when Omnix raises it.
    pub fn from_key(key: &str) -> Option<Event> {
        Event::ALL.into_iter().find(|e| e.key() == key)
    }

    pub fn key(self) -> &'static str {
        match self {
            Event::SessionStart => "SessionStart",
            Event::UserPromptSubmit => "UserPromptSubmit",
            Event::PreToolUse => "PreToolUse",
            Event::PermissionRequest => "PermissionRequest",
            Event::PostToolUse => "PostToolUse",
            Event::PostToolUseFailure => "PostToolUseFailure",
            Event::Stop => "Stop",
            Event::SubagentStart => "SubagentStart",
            Event::SubagentStop => "SubagentStop",
            Event::Notification => "Notification",
            Event::PreCompact => "PreCompact",
            Event::PostCompact => "PostCompact",
            Event::SessionEnd => "SessionEnd",
            Event::StopFailure => "StopFailure",
            Event::PostToolBatch => "PostToolBatch",
            Event::InstructionsLoaded => "InstructionsLoaded",
            Event::PermissionDenied => "PermissionDenied",
            Event::CwdChanged => "CwdChanged",
            Event::FileChanged => "FileChanged",
            Event::PreModelSwitch => "PreModelSwitch",
            Event::PostModelSwitch => "PostModelSwitch",
            Event::ApprovalRequested => "ApprovalRequested",
            Event::ApprovalResolved => "ApprovalResolved",
        }
    }

    /// SessionEnd hooks get Claude Code's 1.5 s budget, raised to a hook's
    /// own `timeout` up to `SESSION_END_CAP` (`run_entry`).
    fn default_timeout(self) -> Duration {
        match self {
            Event::UserPromptSubmit | Event::PreModelSwitch | Event::PostModelSwitch => {
                Duration::from_secs(30)
            }
            Event::SessionEnd => Duration::from_millis(1500),
            _ => Duration::from_secs(600),
        }
    }

    /// Whether the event is about one tool call, so a hook line names the
    /// tool (`PreToolUse:Bash hook error: ...`) as Claude Code labels it.
    fn is_tool_event(self) -> bool {
        matches!(
            self,
            Event::PreToolUse
                | Event::PermissionRequest
                | Event::PostToolUse
                | Event::PostToolUseFailure
                | Event::PermissionDenied
                | Event::ApprovalRequested
                | Event::ApprovalResolved
        )
    }

    /// Whether a group's `matcher` narrows the event. Claude Code ignores
    /// it for UserPromptSubmit, Stop, PostToolBatch and CwdChanged, which
    /// have nothing to match, and runs every group, so a stray `"matcher":
    /// "Bash"` on a Stop hook never silently turns it off.
    fn takes_matcher(self) -> bool {
        !matches!(
            self,
            Event::UserPromptSubmit | Event::Stop | Event::PostToolBatch | Event::CwdChanged
        )
    }

    /// Whether the event runs a handler of type `kind`, the hooks doc's
    /// table (code.claude.com/docs/en/hooks, "Prompt-based hooks", read
    /// 2026-10-10): every type on the tool, prompt and stop events; all
    /// but `agent` on PermissionRequest; `command` and `mcp_tool` on
    /// SessionStart; `command`, `http` and `mcp_tool` on the rest, Omnix's
    /// own observers among them. A type the doc does not name reaches
    /// `run_one`, whose hook error says so.
    pub fn runs(self, kind: &str) -> bool {
        if !matches!(kind, "command" | "http" | "mcp_tool" | "prompt" | "agent") {
            return true;
        }
        match self {
            Event::PreToolUse
            | Event::PostToolUse
            | Event::PostToolUseFailure
            | Event::PostToolBatch
            | Event::PermissionDenied
            | Event::Stop
            | Event::SubagentStop
            | Event::UserPromptSubmit => true,
            Event::PermissionRequest => kind != "agent",
            Event::SessionStart => matches!(kind, "command" | "mcp_tool"),
            Event::Notification
            | Event::PreCompact
            | Event::PostCompact
            | Event::SessionEnd
            | Event::StopFailure
            | Event::SubagentStart
            | Event::InstructionsLoaded
            | Event::CwdChanged
            | Event::FileChanged
            | Event::PreModelSwitch
            | Event::PostModelSwitch
            | Event::ApprovalRequested
            | Event::ApprovalResolved => matches!(kind, "command" | "http" | "mcp_tool"),
        }
    }

    /// Events whose exit code and stderr are ignored, Claude Code's
    /// PermissionDenied, as the denial already happened: no block and no
    /// hook line.
    fn ignores_exit(self) -> bool {
        self == Event::PermissionDenied
    }

    /// Events whose `continue: false` is discarded: Claude Code's
    /// CwdChanged and FileChanged, and the human input observers, which
    /// decide nothing.
    fn discards_continue(self) -> bool {
        matches!(
            self,
            Event::CwdChanged
                | Event::FileChanged
                | Event::ApprovalRequested
                | Event::ApprovalResolved
        )
    }

    /// Events whose command hooks get `CLAUDE_ENV_FILE`, as Claude Code
    /// hands it to SessionStart, CwdChanged and FileChanged hooks.
    fn writes_env(self) -> bool {
        matches!(
            self,
            Event::SessionStart | Event::CwdChanged | Event::FileChanged
        )
    }

    /// Events whose exit 2 blocks nothing: Claude Code shows the stderr to
    /// the user alone. PermissionRequest denies only through its `decision`
    /// object, never an exit code.
    fn blocks_nothing(self) -> bool {
        matches!(
            self,
            Event::SessionStart
                | Event::PermissionRequest
                | Event::SubagentStart
                | Event::Notification
                | Event::PostCompact
                | Event::SessionEnd
                | Event::StopFailure
                | Event::InstructionsLoaded
                | Event::PermissionDenied
                | Event::CwdChanged
                | Event::FileChanged
                | Event::PostModelSwitch
                | Event::ApprovalRequested
                | Event::ApprovalResolved
        )
    }
}

/// The longest a SessionEnd hook's own `timeout` may raise its budget to,
/// as in Claude Code.
const SESSION_END_CAP: u64 = 60;

pub type HooksConfig = BTreeMap<String, Vec<HookGroup>>;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HookGroup {
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HookEntry {
    #[serde(rename = "type", default = "default_hook_type")]
    pub kind: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
    /// One permission rule (`Bash(git *)`, `Edit(*.ts)`): on a tool event
    /// the handler runs only for a call the rule names (`if_matches`); on
    /// any other event a handler with `if` set never runs, as in Claude
    /// Code.
    #[serde(default, rename = "if", skip_serializing_if = "Option::is_none")]
    pub if_rule: Option<String>,
    /// `type: prompt`: the text sent to the model, `$ARGUMENTS` the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// `type: prompt`: the model to prefer among the route's candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `type: http`: where the input is posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `type: http`: extra headers, `$VAR` and `${VAR}` expanded from
    /// `allowed_env_vars` alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "allowedEnvVars",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub allowed_env_vars: Vec<String>,
    /// `onFailure`: `block` reads a `command`, `http` or `mcp_tool` hook's
    /// failure as an exit 2 (`fail_closed`); `continue`, the default, keeps
    /// the hook error line.
    #[serde(default, rename = "onFailure", skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<String>,
    /// `async`: a `command` hook run in the background (`Runner::spawn_async`).
    #[serde(default, rename = "async", skip_serializing_if = "is_false")]
    pub run_async: bool,
    /// `asyncRewake`: `async`, and its exit 2 wakes the session.
    #[serde(default, rename = "asyncRewake", skip_serializing_if = "is_false")]
    pub async_rewake: bool,
    /// `type: mcp_tool`: the session's MCP server to call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// `type: mcp_tool`: the tool of `server` to call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// `type: mcp_tool`: the tool's arguments, `${path}` in a string read
    /// from the hook input (`interpolate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

fn default_hook_type() -> String {
    "command".to_string()
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny,
    Ask,
}

/// What one `PreToolUse`/`PostToolUse` call needs to hand a hook and get
/// back: the tool name and JSON a `command` hook receives as stdin JSON
/// fields, and (for `PostToolUse`) the outcome it already produced.
pub struct HookContext<'a> {
    pub cwd: &'a Path,
    pub tool_name: Option<&'a str>,
    pub tool_input: Option<&'a Value>,
    /// The id of the model's tool call, Claude Code's `tool_use_id`.
    pub tool_use_id: Option<&'a str>,
    /// The call's output in Claude Code's shape (`claude_tool_response`),
    /// sent as `tool_response`, the key PostToolUse hooks read.
    pub tool_response: Option<&'a Value>,
    /// Why a call failed, sent as `error` to PostToolUseFailure.
    pub error: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub last_assistant_message: Option<&'a str>,
    /// Stop and SubagentStop: whether the turn is already going on because
    /// a stop hook blocked the last stop.
    pub stop_hook_active: Option<bool>,
    /// Notification: the text Claude Code would show.
    pub message: Option<&'a str>,
}

impl<'a> HookContext<'a> {
    /// A context naming only the cwd; callers fill the rest by struct update.
    pub fn new(cwd: &'a Path) -> HookContext<'a> {
        HookContext {
            cwd,
            tool_name: None,
            tool_input: None,
            tool_use_id: None,
            tool_response: None,
            error: None,
            prompt: None,
            last_assistant_message: None,
            stop_hook_active: None,
            message: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HookRunResult {
    /// Set when a hook exited 2 or answered `decision: block`, every
    /// blocking hook's reason on its own line: this wins over everything
    /// else, the way `Governed` turns it straight into `ToolOutcome::Denied`.
    pub blocked: Option<String>,
    pub decision: Option<PermissionDecision>,
    pub reason: Option<String>,
    pub updated_input: Option<Value>,
    pub additional_context: Vec<String>,
    pub system_messages: Vec<String>,
    /// Non-zero, non-2 exits: shown in a transcript, never blocking.
    pub warnings: Vec<String>,
    /// A hook ran past its timeout (`hook timed out`): PreModelSwitch reads
    /// it as a block, as Claude Code does.
    pub timed_out: bool,
    /// `continue: false`: the `stopReason` (or a default naming the event)
    /// the user is shown as the turn ends after this event.
    pub halt: Option<String>,
    /// PermissionRequest's `decision` object: the hook answered the
    /// permission prompt itself.
    pub request: Option<RequestDecision>,
    /// PermissionDenied's `hookSpecificOutput.retry: true`: the model is
    /// told it may try the refused call again.
    pub retry: bool,
    /// SessionStart's, CwdChanged's and FileChanged's `watchPaths`, which
    /// replace the session's dynamic FileChanged list (`Runner::watch`);
    /// `None` when no hook answered the field, an empty list clearing it.
    pub watch_paths: Option<Vec<String>>,
}

/// A PermissionRequest hook's answer to a call that would ask the user:
/// `behavior` `allow` or `dontAsk` with its `updatedInput`, or `deny` with
/// the `message` the model reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestDecision {
    Allow(Option<Value>),
    Deny(String),
}

/// The file a session's SessionStart, CwdChanged and FileChanged command
/// hooks find as `CLAUDE_ENV_FILE`, in the top level session's run folder
/// `log_dir`: what they append there (`export NAME=value`) reaches every
/// later `run_command` of the session (`run_command::Context::env_file`),
/// as Claude Code sources it before each Bash command. Every SessionStart
/// starts it empty (`Runner::run_with`).
pub fn env_file(log_dir: &Path) -> PathBuf {
    log_dir.join("claude-env.sh")
}

/// A child agent's identity, as Claude Code adds it to every hook fired
/// inside a subagent: `agent_id` and `agent_type`, and for SubagentStop the
/// child's own transcript beside its log in `log_dir`.
#[derive(Debug, Clone)]
pub struct AgentIdentity {
    pub id: String,
    pub agent_type: String,
    pub log_dir: PathBuf,
}

pub struct Runner {
    config: HooksConfig,
    project_dir: PathBuf,
    session_id: String,
    permission_mode: Option<String>,
    /// The run folder whose log is written out as Claude Code's transcript
    /// (`conventions::transcript`), sent as `transcript_path`.
    transcript: Option<PathBuf>,
    agent: Option<AgentIdentity>,
    /// Hook lines for the user (`systemMessage`, a non-blocking error, an
    /// exit 2 of an event that blocks nothing), taken by `take_notices`.
    notices: Mutex<Vec<String>>,
    /// The first `continue: false` since the last `take_halt`.
    halt: Mutex<Option<String>>,
    /// What answers a `type: prompt` hook; `set_prompt_model`'s when unset.
    prompt_model: Option<PromptModel>,
    /// A goal round's runner: `run.rs` lets
    /// its Stop hooks block past `MAX_STOP_BLOCKS`.
    stop_uncapped: bool,
    /// An `agent` hook's child's runner: its `type: agent` hooks are left
    /// out (`without_agent_hooks`).
    no_agent_hooks: bool,
    /// The user's home the session's settings and MCP servers are read
    /// from (`with_user_home`), for PermissionDenied's `mcp_server`.
    user_home: Option<PathBuf>,
    /// What runs the async, agent and mcp_tool hooks.
    host: Option<std::sync::Arc<dyn HookHost>>,
    /// The home of the server the session lives on (`<home>/runs/<id>`,
    /// read from `with_transcript`), keying this process's async and watch
    /// tables.
    home: Option<PathBuf>,
    /// The mods every event reaches first, as `classic.<Event>`, in front
    /// of these settings hooks (`docs/omnix.md` 4.18).
    #[cfg(feature = "mods")]
    mods: Option<crate::mods::Link>,
}

/// A `type: prompt` hook's request: the prompt with the hook input in it,
/// and the hook's own `model`, a preference.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptCall {
    /// What the model is told it is doing (`PROMPT_SYSTEM`).
    pub system: String,
    pub prompt: String,
    pub model: Option<String>,
}

/// What sends a prompt hook's request to a model and returns its reply
/// text. The server sets one for the process (`set_prompt_model`), over the
/// router's cheapest candidate.
pub type PromptModel = std::sync::Arc<dyn Fn(&PromptCall) -> anyhow::Result<String> + Send + Sync>;

static PROMPT_MODEL: std::sync::OnceLock<PromptModel> = std::sync::OnceLock::new();

/// Sets the model every runner without its own (`with_prompt_model`) asks
/// for a `type: prompt` hook. Only the first call takes.
pub fn set_prompt_model(model: PromptModel) {
    let _ = PROMPT_MODEL.set(model);
}

/// What an `agent` hook asks its host for: a child
/// agent of `session` in `cwd`, offered only the readers, whose first
/// message is `prompt`, on `model` when a candidate carries it, stopped
/// past `timeout`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentCall {
    pub session: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub timeout: Duration,
}

/// The child an `agent` hook ran, when one started, and its final answer
/// or why there is none.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentAnswer {
    pub child: Option<String>,
    pub answer: Result<String, String>,
}

/// What runs the hooks that need more than a child process: the server's sessions, which `omnix serve` hands every
/// runner it builds (`Runner::with_host`), one host per server. Without
/// one, an async hook's end is recorded nowhere, a rewake wakes
/// nothing, and `agent` and `mcp_tool` hooks are hook errors.
pub trait HookHost: Send + Sync {
    /// Logs `kind` with `data` on session `session`'s log.
    fn record(&self, session: &str, kind: &str, data: Value) {
        let _ = (session, kind, data);
    }

    /// An `asyncRewake` hook's exit 2: `text` becomes a `user` item marked
    /// `system: true` that starts a turn once the session is idle.
    fn wake(&self, session: &str, text: &str) {
        let _ = (session, text);
    }

    /// A finished async hook's `additionalContext` and `systemMessage`,
    /// labelled, for the model at the session's next turn.
    fn context(&self, session: &str, texts: Vec<String>) {
        let _ = (session, texts);
    }

    /// Runs an `agent` hook's child.
    fn agent(&self, call: &AgentCall) -> AgentAnswer {
        let _ = call;
        AgentAnswer {
            child: None,
            answer: Err("no server runs an agent hook here".into()),
        }
    }

    /// Calls `tool` of the session's MCP server `server` with `input`: the
    /// result's text and whether it is an error, or why there is none.
    fn mcp_tool(
        &self,
        session: &str,
        server: &str,
        tool: &str,
        input: &Value,
        timeout: Duration,
    ) -> Result<(String, bool), String> {
        let _ = (session, server, tool, input, timeout);
        Err("no MCP client runs an mcp_tool hook here".into())
    }
}

/// The agent type an `agent` hook's child runs as, a reserved name no
/// agent file may take (`agents::discover`). The `hook_agent: true` mark
/// on the child's session item, not this name, keeps the child's `type:
/// agent` hooks off (`Runner::without_agent_hooks`), so a hook never fires
/// itself.
pub const HOOK_AGENT: &str = "hook-agent";

/// An `agent` hook's default timeout on every event, Claude Code's (its
/// lower UserPromptSubmit default is for command, http and mcp_tool).
const AGENT_TIMEOUT: Duration = Duration::from_secs(60);

/// What the model answering an `agent` hook is told it is doing.
pub const AGENT_SYSTEM: &str = "You check one condition for a coding agent's hook. Read the files you need with your tools, then reply with one JSON object and nothing else: {\"ok\": true} when the condition holds, or {\"ok\": false, \"reason\": \"<why, addressed to the agent>\"} when it does not.";

/// The longest text a hook's end puts on the log (a `hook` item's
/// `message`, a rewake's `user` item): longer is cut, `cut` saying so.
pub const HOOK_TEXT_CAP: usize = 4000;

/// `text` cut at `HOOK_TEXT_CAP` characters, with a marker after the cut.
pub fn cut(text: &str) -> String {
    match text.char_indices().nth(HOOK_TEXT_CAP) {
        Some((at, _)) => format!("{} [cut at {HOOK_TEXT_CAP} characters]", &text[..at]),
        None => text.to_string(),
    }
}

/// The most paths one session watches for FileChanged.
pub const WATCH_CAP: usize = 100;

/// The line a refused call's result gains when a PermissionDenied hook
/// answered `retry: true`.
pub const RETRY_LINE: &str = "A PermissionDenied hook says this call may be tried again.";

/// The async hooks running now, by the session they run for, each with
/// the flag that kills it (`end_async`).
static ASYNC: Mutex<Vec<(Scoped, std::sync::Arc<std::sync::atomic::AtomicBool>)>> =
    Mutex::new(Vec::new());

/// The most async hooks one session runs at once; one more is refused.
pub const MAX_ASYNC: usize = 10;

/// The most bytes of an async hook's stdout, and of its stderr, kept; the
/// rest is read and dropped.
pub const ASYNC_OUTPUT_CAP: u64 = 1024 * 1024;

/// Kills every async hook running for `session` (its top level id) on the
/// server whose home is `home` with everything it started, as SessionEnd
/// ends the session, and waits for them to be gone, at most two seconds,
/// so a process exiting next (`omnix run`) leaves none behind.
pub fn end_async(home: Option<&Path>, session: &str) {
    let key = scoped(home, session);
    for (owner, flag) in ASYNC.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        if *owner == key {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while async_running(home, session) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How many async hooks run for `session` on the server at `home` now.
pub fn async_running(home: Option<&Path>, session: &str) -> usize {
    let key = scoped(home, session);
    ASYNC
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|(owner, _)| *owner == key)
        .count()
}

/// Forgets every path `session` (the id its hooks run as) watches, as the
/// session ends, on the server whose home is `home` (`None` for a runner
/// with no transcript, a test's).
pub fn unwatch(home: Option<&Path>, session: &str) {
    WATCHES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&scoped(home, session));
}

/// The key of a session's state in this process's tables: its server's
/// home and its id, so two servers in one process (the tests' rigs) never
/// share an entry.
type Scoped = (Option<PathBuf>, String);

fn scoped(home: Option<&Path>, session: &str) -> Scoped {
    (home.map(Path::to_path_buf), session.to_string())
}

/// One watched path and what it was when last looked at.
#[derive(Debug, Clone)]
struct Watch {
    path: PathBuf,
    seen: Option<(Option<std::time::SystemTime>, u64)>,
}

/// A session's FileChanged list: the names its FileChanged matchers give
/// (`fixed`, always watched) and the absolute paths a hook last answered
/// in `watchPaths` (`dynamic`).
#[derive(Debug, Clone, Default)]
struct Watches {
    fixed: Vec<Watch>,
    dynamic: Vec<Watch>,
}

fn look(path: &Path) -> Option<(Option<std::time::SystemTime>, u64)> {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.modified().ok(), m.len()))
}

/// The paths each session watches for FileChanged, by the id its hooks run
/// as (a child agent's own).
static WATCHES: Mutex<BTreeMap<Scoped, Watches>> = Mutex::new(BTreeMap::new());

impl Runner {
    pub fn new(
        config: HooksConfig,
        project_dir: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Runner {
        Runner {
            config,
            project_dir: project_dir.into(),
            session_id: session_id.into(),
            permission_mode: None,
            transcript: None,
            agent: None,
            notices: Mutex::default(),
            halt: Mutex::default(),
            prompt_model: None,
            stop_uncapped: false,
            no_agent_hooks: false,
            user_home: None,
            host: None,
            home: None,
            #[cfg(feature = "mods")]
            mods: None,
        }
    }

    /// Runs this runner's async, agent and mcp_tool hooks on `host`.
    pub fn with_host(mut self, host: std::sync::Arc<dyn HookHost>) -> Runner {
        self.host = Some(host);
        self
    }

    fn host(&self) -> Option<std::sync::Arc<dyn HookHost>> {
        self.host.clone()
    }

    /// The session these hooks fire in: a child agent's own id, else the
    /// session's.
    pub fn own_id(&self) -> &str {
        self.agent
            .as_ref()
            .map_or(self.session_id.as_str(), |a| a.id.as_str())
    }

    /// Lifts the Stop hook's block cap for this runner's run when
    /// `uncapped` holds: a goal round (`docs/omnix.md` 4.19), still bound
    /// by its step limit.
    /// Reads the session's MCP servers under `home` (`~`), where an MCP
    /// call's PermissionDenied finds its server's settings level.
    pub fn with_user_home(mut self, home: impl Into<PathBuf>) -> Runner {
        self.user_home = Some(home.into());
        self
    }

    /// The user's home this runner reads settings under, the process's own
    /// when none was given.
    pub fn user_home(&self) -> PathBuf {
        self.user_home
            .clone()
            .unwrap_or_else(super::permissions::dirs_home)
    }

    /// Leaves every `type: agent` hook out when `skip` holds: an `agent`
    /// hook's own child (`HOOK_AGENT`) runs the session's other hooks on
    /// its calls, but no hook of its kind, so a hook never fires itself.
    pub fn without_agent_hooks(mut self, skip: bool) -> Runner {
        self.no_agent_hooks = skip;
        self
    }

    pub fn with_stop_uncapped(mut self, uncapped: bool) -> Runner {
        self.stop_uncapped = uncapped;
        self
    }

    pub fn stop_uncapped(&self) -> bool {
        self.stop_uncapped
    }

    /// Runs every event through `link`'s mods first (`classic.<Event>`,
    /// and the own loop's `tool.call` and `tool.check` through `Governed`).
    #[cfg(feature = "mods")]
    pub fn with_mods(mut self, link: crate::mods::Link) -> Runner {
        self.mods = Some(link);
        self
    }

    /// The mods this runner's events reach.
    #[cfg(feature = "mods")]
    pub fn mods(&self) -> Option<&crate::mods::Link> {
        self.mods.as_ref()
    }

    /// Answers this runner's `type: prompt` hooks with `model`.
    pub fn with_prompt_model(mut self, model: PromptModel) -> Runner {
        self.prompt_model = Some(model);
        self
    }

    /// Sends `mode` to every hook as Claude Code's `permission_mode`.
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Runner {
        self.permission_mode = Some(mode.into());
        self
    }

    /// Writes `log_dir`'s log out as Claude Code's JSONL transcript before a
    /// hook runs and sends its path as `transcript_path`, which a Stop or
    /// PostToolUse hook written for Claude Code may parse.
    pub fn with_transcript(mut self, log_dir: impl Into<PathBuf>) -> Runner {
        let log_dir = log_dir.into();
        self.home = log_dir
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        self.transcript = Some(log_dir);
        self
    }

    /// Marks every hook this runner fires as fired inside a child agent;
    /// its end is then SubagentStop, never Stop.
    pub fn with_agent(mut self, agent: AgentIdentity) -> Runner {
        self.agent = Some(agent);
        self
    }

    pub fn agent(&self) -> Option<&AgentIdentity> {
        self.agent.as_ref()
    }

    /// The session's `CLAUDE_ENV_FILE` (`env_file`), beside the top level
    /// session's log, so a child's commands read what its parent's hooks
    /// wrote; `None` without a transcript.
    fn env_file(&self) -> Option<PathBuf> {
        self.transcript.as_deref().map(env_file)
    }

    pub fn project_dir(&self) -> &Path {
        &self.project_dir
    }

    /// The hook lines gathered since the last call, in the order the events
    /// ran.
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Adds a line for the user to the ones `take_notices` hands out.
    pub fn notice(&self, line: impl Into<String>) {
        self.notices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line.into());
    }

    /// The `stopReason` of a `continue: false` since the last call.
    pub fn take_halt(&self) -> Option<String> {
        self.halt.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Runs every hook matching `event` whose `matcher` takes
    /// `matcher_subject` (the tool name for a tool event, `matcher_matches`;
    /// every group for an event with no matcher, `Event::takes_matcher`),
    /// in parallel threads, and merges their outputs deny over ask over
    /// allow (`docs/omnix.md` 4.15). What the user is shown and a `continue:
    /// false` are also kept on the runner for `take_notices` and
    /// `take_halt`.
    pub fn run(&self, event: Event, matcher_subject: &str, ctx: HookContext) -> HookRunResult {
        self.run_with(event, matcher_subject, ctx, &Value::Null)
    }

    /// `run` with `fields` (an object) added to the hook input: an event's
    /// own fields `HookContext` has no slot for, such as PostToolBatch's
    /// `tool_calls` and `tool_results` or InstructionsLoaded's `file_path`
    /// and `memory_type`.
    ///
    /// With mods loaded (`with_mods`), a mod hooking `classic.<Event>` sees
    /// the same JSON first, as the `user` tier in front of these hooks
    /// (`run_through_mods`).
    ///
    /// A CwdChanged or FileChanged answer's `watchPaths` start FileChanged
    /// watches (`watch`), relative ones under the event's cwd.
    pub fn run_with(
        &self,
        event: Event,
        matcher_subject: &str,
        ctx: HookContext,
        fields: &Value,
    ) -> HookRunResult {
        // Each SessionStart (startup, resume, compact) writes the session's
        // environment afresh, so a hook's `>>` never piles a second copy
        // onto the first (`PATH=/x:/x:$PATH`). A CwdChanged or FileChanged
        // line from before is dropped with it until that event fires again.
        if event == Event::SessionStart
            && self.agent.is_none()
            && let Some(file) = self.env_file()
        {
            let _ = std::fs::remove_file(file);
        }
        let mut result = self.run_event(event, matcher_subject, ctx, fields);
        if matches!(
            event,
            Event::SessionStart | Event::CwdChanged | Event::FileChanged
        ) && let Some(paths) = &result.watch_paths
        {
            self.watch(paths);
        }
        if event.discards_continue() {
            result.halt = None;
        }
        result
    }

    /// The home of the server this runner's session lives on, read from
    /// its transcript folder (`<home>/runs/<id>`).
    fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    fn key(&self) -> Scoped {
        scoped(self.home(), self.own_id())
    }

    fn run_event(
        &self,
        event: Event,
        matcher_subject: &str,
        ctx: HookContext,
        fields: &Value,
    ) -> HookRunResult {
        #[cfg(feature = "mods")]
        if let Some(link) = &self.mods {
            let key = format!("classic.{}", event.key());
            if link.host.hooks(&key, &link.scope) {
                return self.run_through_mods(link, &key, event, matcher_subject, &ctx, fields);
            }
        }
        self.run_settings(event, matcher_subject, &ctx, None, fields)
    }

    /// Replaces the session's dynamic FileChanged list with `paths`, as a
    /// `watchPaths` answer does in Claude Code: absolute paths only (any
    /// other is left out), at most `WATCH_CAP`, a path already watched
    /// keeping what it was last seen as, an empty list clearing it.
    pub fn watch(&self, paths: &[String]) {
        let mut all = WATCHES.lock().unwrap_or_else(|p| p.into_inner());
        let list = all.entry(self.key()).or_default();
        let mut next: Vec<Watch> = Vec::new();
        for given in paths {
            let path = PathBuf::from(given);
            if !path.is_absolute() || next.iter().any(|w| w.path == path) {
                continue;
            }
            if next.len() >= WATCH_CAP {
                break;
            }
            let kept = list.dynamic.iter().find(|w| w.path == path).cloned();
            next.push(kept.unwrap_or_else(|| Watch {
                seen: look(&path),
                path,
            }));
        }
        list.dynamic = next;
    }

    /// The names the FileChanged groups' matchers give, each part between
    /// `|` a literal file name in the session's cwd, as Claude Code builds
    /// its list (a group with no matcher adds nothing).
    fn matcher_names(&self) -> Vec<PathBuf> {
        let mut names: Vec<PathBuf> = Vec::new();
        for group in self
            .config
            .get(Event::FileChanged.key())
            .into_iter()
            .flatten()
        {
            for part in group.matcher.as_deref().unwrap_or_default().split('|') {
                let part = part.trim();
                let path = self.project_dir.join(part);
                if !part.is_empty() && !names.contains(&path) {
                    names.push(path);
                }
            }
        }
        names
    }

    /// The paths this session watches: its matchers' names, then the
    /// dynamic list, in order.
    pub fn watched(&self) -> Vec<PathBuf> {
        let fixed = self.matcher_names();
        let dynamic: Vec<PathBuf> = WATCHES
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&self.key())
            .map(|w| w.dynamic.iter().map(|w| w.path.clone()).collect())
            .unwrap_or_default();
        fixed.into_iter().chain(dynamic).collect()
    }

    /// Looks at every watched path once and fires FileChanged for each one
    /// added, changed (its size or modified time) or removed since the
    /// last look, `file_path` absolute and `event` `add`, `change` or
    /// `unlink`, matched on the file's name. The loop calls it at each
    /// step (`run.rs`), so it costs one `stat` per watched path.
    pub fn poll_watches(&self) {
        let names = self.matcher_names();
        let changed: Vec<(PathBuf, &str)> = {
            let mut all = WATCHES.lock().unwrap_or_else(|p| p.into_inner());
            if names.is_empty() && !all.contains_key(&self.key()) {
                return;
            }
            let list = all.entry(self.key()).or_default();
            // A matcher's name is watched from the first look on.
            list.fixed.retain(|w| names.contains(&w.path));
            for path in names {
                if !list.fixed.iter().any(|w| w.path == path) {
                    list.fixed.push(Watch {
                        seen: look(&path),
                        path,
                    });
                }
            }
            let mut changed = Vec::new();
            for w in list.fixed.iter_mut().chain(list.dynamic.iter_mut()) {
                let now = look(&w.path);
                let kind = match (&w.seen, &now) {
                    (None, Some(_)) => "add",
                    (Some(_), None) => "unlink",
                    (Some(a), Some(b)) if a != b => "change",
                    _ => continue,
                };
                w.seen = now;
                changed.push((w.path.clone(), kind));
            }
            changed
        };
        for (path, kind) in changed {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            self.run_with(
                Event::FileChanged,
                &name,
                HookContext::new(&self.project_dir),
                &serde_json::json!({"file_path": path.display().to_string(), "event": kind}),
            );
        }
    }

    /// `classic.<Event>` through the mods: `e` is the hook's whole stdin
    /// JSON, and a mod answers with what a command hook would print (or
    /// Claude Code's `{ allow }`, `{ ask }`, `{ deny }`), read by the same
    /// parser. `next(e)` runs these settings hooks on the `e` it passes and
    /// answers what they decided in that same printed shape.
    #[cfg(feature = "mods")]
    fn run_through_mods(
        &self,
        link: &crate::mods::Link,
        key: &str,
        event: Event,
        matcher_subject: &str,
        ctx: &HookContext,
        fields: &Value,
    ) -> HookRunResult {
        let mut input = self.stdin_json(event, matcher_subject, ctx);
        if let (Value::Object(map), Value::Object(extra)) = (&mut input, fields) {
            map.extend(extra.clone());
        }
        let ran: std::cell::RefCell<Option<HookRunResult>> = std::cell::RefCell::new(None);
        let mut core = |e: Value| -> Value {
            let r = self.run_settings(event, matcher_subject, ctx, Some(e), &Value::Null);
            let answer = printed(event, &r);
            *ran.borrow_mut() = Some(r);
            answer
        };
        let answer = link
            .host
            .dispatch(key, input.clone(), &link.scope, &mut core);
        // The settings hooks always run, once: a mod that answered without
        // `next` still meets them, as a `tool.check` hook meets the rules.
        let ran = ran.into_inner();
        let alone = ran.is_none();
        let settings = ran.unwrap_or_else(|| {
            self.run_settings(event, matcher_subject, ctx, Some(input), &Value::Null)
        });
        let mut result = match answer {
            Ok(answer) => parse_success(event, &classic_answer(&answer).to_string()),
            Err(_) => settings.clone(),
        };
        tighten(&mut result, &settings, alone);
        if event.ignores_exit() {
            result.blocked = None;
            result.warnings.clear();
        }
        if event.blocks_nothing()
            && let Some(reason) = result.blocked.take()
        {
            result.warnings.push(reason);
        }
        {
            let mut notices = self.notices.lock().unwrap_or_else(|p| p.into_inner());
            notices.extend(result.system_messages.iter().cloned());
            notices.extend(
                result
                    .warnings
                    .iter()
                    .map(|w| format!("{} hook error: {}", event.key(), w.trim_end())),
            );
        }
        if !event.discards_continue()
            && let Some(reason) = &result.halt
        {
            self.halt
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert_with(|| reason.clone());
        }
        result
    }

    /// The settings hooks of `event`; `input` is the stdin JSON a mod passed
    /// on, built here when no mod saw it.
    fn run_settings(
        &self,
        event: Event,
        matcher_subject: &str,
        ctx: &HookContext,
        input: Option<Value>,
        fields: &Value,
    ) -> HookRunResult {
        let Some(groups) = self.config.get(event.key()) else {
            return HookRunResult::default();
        };
        // Each entry with whether it runs only because its matcher names
        // `Bash` and the call is a monitor's command (`through_bash`).
        let entries: Vec<(&HookEntry, bool)> = groups
            .iter()
            .filter_map(|g| {
                let Some(m) = g.matcher.as_deref().filter(|_| event.takes_matcher()) else {
                    return Some((g, false));
                };
                if subject_matches(event, m, matcher_subject) {
                    return Some((g, false));
                }
                through_bash(event, m, matcher_subject, ctx.tool_input).then_some((g, true))
            })
            .flat_map(|(g, bash)| g.hooks.iter().map(move |h| (h, bash)))
            .filter(|(entry, _)| !(self.no_agent_hooks && entry.kind == "agent"))
            // Each event runs only the handler types Claude Code's runs; an
            // entry of another type is skipped without a line, as there.
            .filter(|(entry, _)| event.runs(&entry.kind))
            .filter(|(entry, _)| match (&entry.if_rule, event.is_tool_event()) {
                (Some(rule), true) => if_matches(
                    rule,
                    ctx.tool_name.unwrap_or(matcher_subject),
                    ctx.tool_input.unwrap_or(&Value::Null),
                    ctx.cwd,
                ),
                // Claude Code: on other events, a hook with `if` set never
                // runs.
                (Some(_), false) => false,
                (None, _) => true,
            })
            .collect();
        if entries.is_empty() {
            return HookRunResult::default();
        }

        let stdin_json = input.unwrap_or_else(|| {
            let mut stdin_json = self.stdin_json(event, matcher_subject, ctx);
            if let (Value::Object(input), Value::Object(extra)) = (&mut stdin_json, fields) {
                input.extend(extra.clone());
            }
            stdin_json
        });
        let results: Vec<HookRunResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = entries
                .iter()
                .map(|&(entry, bash)| {
                    let stdin_json = &stdin_json;
                    scope.spawn(move || {
                        let mut result = self.run_entry(entry, event, stdin_json);
                        // Claude Code 2.1.314: such a hook "can block or
                        // ask, but not approve or rewrite those commands".
                        if bash {
                            if result.decision == Some(PermissionDecision::Allow) {
                                result.decision = None;
                                result.reason = None;
                            }
                            result.updated_input = None;
                        }
                        result
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        let mut merged = merge(results);
        if event.ignores_exit() {
            merged.blocked = None;
            merged.warnings.clear();
        }
        if event.blocks_nothing()
            && let Some(reason) = merged.blocked.take()
        {
            merged.warnings.push(reason);
        }
        let label = if event.is_tool_event() && !matcher_subject.is_empty() {
            format!("{}:{matcher_subject}", event.key())
        } else {
            event.key().to_string()
        };
        {
            let mut notices = self.notices.lock().unwrap_or_else(|p| p.into_inner());
            notices.extend(merged.system_messages.iter().cloned());
            notices.extend(
                merged
                    .warnings
                    .iter()
                    .map(|w| format!("{label} hook error: {}", w.trim_end())),
            );
        }
        if !event.discards_continue()
            && let Some(reason) = &merged.halt
        {
            self.halt
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert_with(|| reason.clone());
        }
        merged
    }

    /// One hook by its `type`: `command` through `run_one` (in the
    /// background when `async`, `spawn_async`), `prompt`, `http`, `agent`
    /// and `mcp_tool` here; then `onFailure` (`fail_closed`).
    fn run_entry(&self, entry: &HookEntry, event: Event, stdin_json: &Value) -> HookRunResult {
        let timeout = entry.timeout.map(|t| {
            if event == Event::SessionEnd {
                t.min(SESSION_END_CAP)
            } else {
                t
            }
        });
        let wait = |default: Duration| timeout.map(Duration::from_secs).unwrap_or(default);
        let result = match entry.kind.as_str() {
            "prompt" => {
                let model = self.prompt_model.as_ref().or_else(|| PROMPT_MODEL.get());
                run_prompt(
                    entry,
                    event,
                    stdin_json,
                    model,
                    wait(PROMPT_TIMEOUT.min(event.default_timeout())),
                )
            }
            "http" => run_http(entry, event, stdin_json, wait(event.default_timeout())),
            "agent" => self.run_agent(entry, event, stdin_json, wait(AGENT_TIMEOUT)),
            "mcp_tool" => {
                self.run_mcp_tool(entry, event, stdin_json, wait(event.default_timeout()))
            }
            _ => {
                let capped = HookEntry {
                    timeout,
                    ..entry.clone()
                };
                if entry.kind == "command" && (entry.run_async || entry.async_rewake) {
                    return self.spawn_async(capped, event, stdin_json);
                }
                let env = self.env_file();
                run_one(
                    &capped,
                    event,
                    stdin_json,
                    &self.project_dir,
                    env.as_deref(),
                )
            }
        };
        let mut result = result;
        result.timed_out = result.warnings.iter().any(|w| w == "hook timed out");
        fail_closed(entry, event, result)
    }

    /// Runs an `async` (or `asyncRewake`) command hook on a thread of its
    /// own, killed by `end_async` with everything it started, and returns
    /// at once. When it ends, the host records a `hook` item, and an error
    /// line for a failure; an `asyncRewake` hook's exit 2 wakes the session
    /// with its stderr, or its stdout when stderr is empty; an exit 0's
    /// `additionalContext` and `systemMessage` go to `HookHost::context`.
    fn spawn_async(&self, entry: HookEntry, event: Event, stdin_json: &Value) -> HookRunResult {
        let host = self.host();
        let own = self.own_id().to_string();
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let key = scoped(self.home(), &self.session_id);
            let mut running = ASYNC.lock().unwrap_or_else(|p| p.into_inner());
            if running.iter().filter(|(owner, _)| *owner == key).count() >= MAX_ASYNC {
                return warning(format!(
                    "an async hook was not started: {MAX_ASYNC} are already running for this session"
                ));
            }
            running.push((key, flag.clone()));
        }
        let input = stdin_json.clone();
        let dir = self.project_dir.clone();
        let env = self.env_file();
        std::thread::spawn(move || {
            let ran = exec(&entry, event, &input, &dir, env.as_deref(), Some(&flag));
            ASYNC
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|(_, f)| !std::sync::Arc::ptr_eq(f, &flag));
            let Some(host) = host else {
                return;
            };
            let (outcome, message) = match (&ran.failure, ran.code) {
                (None, Some(0)) => ("ok", None),
                (None, Some(2)) => ("blocked", Some(ran.blocking_text())),
                (Some(why), _) => ("error", Some(why.clone())),
                (None, _) => ("error", Some(ran.error_text())),
            };
            let mut item = serde_json::json!({
                "event": event.key(),
                "type": "command",
                // The program alone: the arguments and any leading
                // `NAME=value` may carry a token.
                "command": entry.command.as_deref().and_then(program),
                "async": true,
                "outcome": outcome,
            });
            if let Some(message) = &message {
                item["message"] = Value::String(cut(message.trim_end()));
            }
            host.record(&own, "hook", item);
            match outcome {
                "error" => host.record(
                    &own,
                    "error",
                    serde_json::json!({
                        "message": format!(
                            "{} hook error: {}",
                            event.key(),
                            cut(message.unwrap_or_default().trim_end())
                        ),
                        "hook": true,
                    }),
                ),
                "blocked" if entry.async_rewake => {
                    let text = if ran.stderr.trim().is_empty() {
                        ran.stdout.trim()
                    } else {
                        ran.stderr.trim()
                    };
                    // An empty text would start an empty turn.
                    if !text.is_empty() {
                        host.wake(&own, &cut(text));
                    }
                }
                "ok" => {
                    // Claude Code hands a finished async hook's context and
                    // system message to the model on the next turn.
                    let read = parse_success(event, &ran.stdout);
                    let texts: Vec<String> =
                        read.additional_context
                            .iter()
                            .map(|c| format!("{} hook additional context: {}", event.key(), cut(c)))
                            .chain(read.system_messages.iter().map(|m| {
                                format!("{} hook system message: {}", event.key(), cut(m))
                            }))
                            .collect();
                    if !texts.is_empty() {
                        host.context(&own, texts);
                    }
                }
                _ => {}
            }
        });
        HookRunResult::default()
    }

    /// Runs an `agent` hook: a child agent on the host, offered only the
    /// readers, its first message the `prompt` with the input JSON in it
    /// (`prompt_text`), its answer read as a prompt hook's reply, except
    /// that one holding no JSON object is a hook error, never a block. The
    /// child it ran is recorded as a `hook` item.
    fn run_agent(
        &self,
        entry: &HookEntry,
        event: Event,
        input: &Value,
        wait: Duration,
    ) -> HookRunResult {
        let Some(template) = entry.prompt.as_deref().filter(|p| !p.trim().is_empty()) else {
            return warning("an agent hook with no `prompt`");
        };
        let Some(host) = self.host() else {
            return warning("no server runs an agent hook here");
        };
        let call = AgentCall {
            session: self.own_id().to_string(),
            cwd: self.project_dir.clone(),
            prompt: prompt_text(template, input),
            model: entry.model.clone(),
            timeout: wait,
        };
        let answer = host.agent(&call);
        let result = match &answer.answer {
            Ok(text) => parse_agent_reply(event, text),
            Err(why) => warning(why.clone()),
        };
        if let Some(child) = &answer.child {
            let (outcome, message) = match (&result.blocked, result.warnings.first()) {
                (Some(reason), _) => ("blocked", Some(reason)),
                (None, Some(why)) => ("error", Some(why)),
                (None, None) => ("ok", None),
            };
            let mut item = serde_json::json!({
                "event": event.key(),
                "type": "agent",
                "agent": child,
                "outcome": outcome,
            });
            if let Some(message) = message {
                item["message"] = Value::String(cut(message));
            }
            host.record(self.own_id(), "hook", item);
        }
        result
    }

    /// Runs an `mcp_tool` hook: `tool` of the session's MCP server
    /// `server`, with `input` interpolated from the hook input
    /// (`interpolate`), within `wait`, which bounds the call itself; its
    /// text is read as a command hook's stdout and `isError` is a hook
    /// error. Skipped on SessionStart but at `compact` and `clear`.
    fn run_mcp_tool(
        &self,
        entry: &HookEntry,
        event: Event,
        input: &Value,
        wait: Duration,
    ) -> HookRunResult {
        // Claude Code skips it, without a line, on a SessionStart that fires
        // before the session's MCP servers are there (`startup`, `resume`)
        // and runs it on a later one (`compact`, `clear`).
        if event == Event::SessionStart
            && !matches!(input["source"].as_str(), Some("compact" | "clear"))
        {
            return HookRunResult::default();
        }
        let (Some(server), Some(tool)) = (entry.server.clone(), entry.tool.clone()) else {
            return warning("an mcp_tool hook with no `server` or `tool`");
        };
        let Some(host) = self.host() else {
            return warning("no MCP client runs an mcp_tool hook here");
        };
        let args = entry
            .input
            .as_ref()
            .map(|template| interpolate(template, input))
            .unwrap_or_else(|| serde_json::json!({}));
        let own = self.own_id().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let (s, t) = (server.clone(), tool.clone());
        std::thread::spawn(move || {
            let _ = tx.send(host.mcp_tool(&own, &s, &t, &args, wait));
        });
        // The host bounds the call by `wait` itself; this is the backstop.
        match rx.recv_timeout(wait + Duration::from_secs(1)) {
            Ok(Ok((text, false))) => parse_strict(entry, event, &text),
            Ok(Ok((text, true))) => warning(format!(
                "the MCP tool {tool} of {server} answered an error: {}",
                text.trim()
            )),
            Ok(Err(why)) => warning(why),
            Err(_) => warning("hook timed out"),
        }
    }

    fn stdin_json(&self, event: Event, matcher_subject: &str, ctx: &HookContext) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("session_id".into(), Value::String(self.session_id.clone()));
        if let Some(log_dir) = &self.transcript
            && let Some(path) = super::transcript::write(log_dir, &self.session_id, ctx.cwd)
        {
            obj.insert(
                "transcript_path".into(),
                Value::String(path.display().to_string()),
            );
        }
        obj.insert("cwd".into(), Value::String(ctx.cwd.display().to_string()));
        obj.insert("hook_event_name".into(), Value::String(event.key().into()));
        if let Some(mode) = &self.permission_mode {
            obj.insert("permission_mode".into(), Value::String(mode.clone()));
        }
        if let Some(agent) = &self.agent {
            obj.insert("agent_id".into(), Value::String(agent.id.clone()));
            obj.insert("agent_type".into(), Value::String(agent.agent_type.clone()));
            if event == Event::SubagentStop
                && let Some(path) =
                    super::transcript::write(&agent.log_dir, &self.session_id, ctx.cwd)
            {
                obj.insert(
                    "agent_transcript_path".into(),
                    Value::String(path.display().to_string()),
                );
            }
        }
        // The matcher subject under Claude Code's own field name: the tool
        // for a tool event, the `source` (`startup`, `resume`, ...) for
        // SessionStart, the `trigger` for PreCompact, the type for a
        // Notification, the agent type for SubagentStop (sent above as
        // `agent_type`), and nothing a hook reads for a prompt or stop event.
        let field = match event {
            Event::PreToolUse
            | Event::PermissionRequest
            | Event::PostToolUse
            | Event::PostToolUseFailure
            | Event::PermissionDenied
            | Event::ApprovalRequested
            | Event::ApprovalResolved => Some("tool_name"),
            Event::SessionStart => Some("source"),
            Event::PreCompact | Event::PostCompact => Some("trigger"),
            Event::Notification => Some("notification_type"),
            Event::SessionEnd => Some("reason"),
            Event::StopFailure => Some("error_type"),
            Event::InstructionsLoaded => Some("load_reason"),
            Event::UserPromptSubmit
            | Event::Stop
            | Event::SubagentStart
            | Event::SubagentStop
            | Event::PostToolBatch
            | Event::CwdChanged
            | Event::FileChanged
            | Event::PreModelSwitch
            | Event::PostModelSwitch => None,
        };
        if let Some(field) = field {
            let subject = ctx.tool_name.unwrap_or(matcher_subject);
            obj.insert(field.into(), Value::String(subject.into()));
        }
        if event == Event::PreCompact {
            // Only a manual `/compact <instructions>` carries any.
            obj.insert("custom_instructions".into(), Value::String(String::new()));
        }
        if let Some(active) = ctx.stop_hook_active {
            obj.insert("stop_hook_active".into(), Value::Bool(active));
        }
        if let Some(message) = ctx.message {
            obj.insert("message".into(), Value::String(message.into()));
        }
        if let Some(input) = ctx.tool_input {
            obj.insert("tool_input".into(), input.clone());
        }
        if let Some(id) = ctx.tool_use_id {
            obj.insert("tool_use_id".into(), Value::String(id.into()));
        }
        if let Some(response) = ctx.tool_response {
            obj.insert("tool_response".into(), response.clone());
        }
        if let Some(error) = ctx.error {
            let key = if event == Event::StopFailure {
                "error_message"
            } else {
                "error"
            };
            obj.insert(key.into(), Value::String(error.into()));
        }
        if let Some(prompt) = ctx.prompt {
            obj.insert("prompt".into(), Value::String(prompt.into()));
        }
        if let Some(msg) = ctx.last_assistant_message {
            obj.insert("last_assistant_message".into(), Value::String(msg.into()));
        }
        Value::Object(obj)
    }
}

/// `config` without the groups of `events` that would also run for
/// `subject` (a group with no matcher runs for everything). The MCP bridge
/// uses it: the `claude` CLI has already run every hook that matches its own
/// `mcp__omnix__<name>` subject, so those must not run a second time under
/// the Claude Code name.
pub fn without_matching(mut config: HooksConfig, events: &[Event], subject: &str) -> HooksConfig {
    for event in events {
        if let Some(groups) = config.get_mut(event.key()) {
            groups.retain(|g| {
                g.matcher
                    .as_deref()
                    .is_some_and(|m| !event_matcher_matches(*event, m, subject))
            });
        }
    }
    config
}

/// Claude Code's tools that answer to an older name as well: its Agent
/// tool was `Task`, and a matcher naming either one fires for it. The hook
/// still reads `tool_name` `Agent`, as Claude Code sends it.
const LEGACY_NAMES: &[(&str, &str)] = &[("Agent", "Task")];

/// A tool event's matcher tested against the subject and every older name
/// the subject answers to.
fn subject_matches(event: Event, pattern: &str, subject: &str) -> bool {
    event_matcher_matches(event, pattern, subject)
        || LEGACY_NAMES
            .iter()
            .any(|(now, old)| *now == subject && event_matcher_matches(event, pattern, old))
}

/// Whether a matcher that does not name the subject still runs because it
/// names `Bash` and the call is a monitor starting a shell command: Claude
/// Code 2.1.314 "Fixed hooks matching Bash not running on shell commands
/// started by the Monitor tool". PreToolUse,
/// PostToolUse and PostToolUseFailure only; a bare stop starts nothing.
fn through_bash(event: Event, pattern: &str, subject: &str, input: Option<&Value>) -> bool {
    subject == "Monitor"
        && matches!(
            event,
            Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure
        )
        && input.is_some_and(|i| {
            i.get("command").is_some() && !i.get("stop").is_some_and(Value::is_string)
        })
        && event_matcher_matches(event, pattern, "Bash")
}

/// Claude Code's matcher (its hooks doc's matcher table, read 2026-10-10):
/// `*` or an empty string takes every subject; one made only of letters,
/// digits, `_`, `-`, spaces, `,` and `|` is a list of exact names split on
/// `|` or `,`, the spaces around each name dropped (`Edit, Write`,
/// `code-reviewer`; `Edit` never fires for `NotebookEdit`, `mcp__memory`
/// never for `mcp__memory__create_entities`); anything else is a regular
/// expression searched in the subject, case sensitive (`Notebook.*`,
/// `mcp__memory__.*`). An expression that does not compile takes nothing.
/// FileChanged and StopFailure keep the narrower set (`event_matcher_matches`).
pub fn matcher_matches(pattern: &str, subject: &str) -> bool {
    matches_with(pattern, subject, false)
}

/// Whether `pattern`, on `event`, is a regular expression this engine
/// cannot compile (Claude Code compiles JavaScript's, which has lookaround
/// and backreferences Rust's `regex` lacks), so it matches nothing; the
/// session's `settings` notice names it.
pub fn matcher_fails_to_compile(event: Event, pattern: &str) -> bool {
    let narrow = matches!(event, Event::FileChanged | Event::StopFailure);
    !(pattern.is_empty() || pattern == "*" || pattern.chars().all(|c| exact_char(c, narrow)))
        && Regex::new(pattern).is_err()
}

/// The tool names a tool event's hook reads here: the Claude Code names
/// `permissions::claude_tool_inputs` hands (`Task` fires for `Agent`), then
/// Omnix's own fixed-name tools, which reach a hook as themselves. A plugin,
/// browser or MCP tool's name is not known when settings load.
const HOOK_SUBJECTS: &[&str] = &[
    "Read",
    "Edit",
    "Write",
    "Bash",
    "Grep",
    "Glob",
    "Agent",
    "Task",
    "Monitor",
    "Skill",
    "skills_list",
    "recall",
    "remember",
    "session_search",
    "agent_fork",
    "agent_wait",
    "agent_send",
    "agent_done",
    "computer",
];

/// Whether `pattern`, on a tool event, can never fire here, so its hooks
/// never run and the session's `settings` notice names it: a list of exact
/// names naming only tools no hook here reads
/// (`permissions::NEVER_HOOK_SUBJECTS`, a `PowerShell` alone), or a regular
/// expression that matches one of those and no name in `HOOK_SUBJECTS`
/// (`^PowerShell$`). A regular expression that matches none of either is
/// left alone, as it may name a plugin's tool; one naming `mcp__` too, and
/// one that does not compile has its own notice.
pub fn matcher_never_matches(event: Event, pattern: &str) -> bool {
    use super::permissions::NEVER_HOOK_SUBJECTS;
    if !event.is_tool_event() {
        return false;
    }
    if pattern.chars().all(|c| exact_char(c, false)) {
        let names: Vec<&str> = pattern
            .split(['|', ','])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect();
        return !names.is_empty() && names.iter().all(|name| NEVER_HOOK_SUBJECTS.contains(name));
    }
    let Ok(re) = Regex::new(pattern) else {
        return false;
    };
    !pattern.contains("mcp__")
        && NEVER_HOOK_SUBJECTS.iter().any(|name| re.is_match(name))
        && !HOOK_SUBJECTS.iter().any(|name| re.is_match(name))
}

fn exact_char(c: char, narrow: bool) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '|' || (!narrow && matches!(c, '-' | ' ' | ','))
}

/// `matcher_matches` for `event`: FileChanged and StopFailure take as
/// exact only letters, digits, `_` and `|`, split on `|` alone, so a `-`,
/// a space or a `,` puts their matcher on the regular expression path.
pub fn event_matcher_matches(event: Event, pattern: &str, subject: &str) -> bool {
    matches_with(
        pattern,
        subject,
        matches!(event, Event::FileChanged | Event::StopFailure),
    )
}

fn matches_with(pattern: &str, subject: &str, narrow: bool) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    if pattern.chars().all(|c| exact_char(c, narrow)) {
        let separators: &[char] = if narrow { &['|'] } else { &['|', ','] };
        return pattern
            .split(separators)
            .map(str::trim)
            .any(|name| !name.is_empty() && name == subject);
    }
    Regex::new(pattern)
        .map(|re| re.is_match(subject))
        .unwrap_or(false)
}

/// Runs one `type: command` hook to completion or its timeout, and reads
/// its exit as Claude Code does. `docs/omnix.md` 4.15: A hook's default
/// timeout is 600 s for a command, http or mcp_tool hook (30 s on
/// UserPromptSubmit, PreModelSwitch and PostModelSwitch, 1.5 s on
/// SessionEnd, each hook its own as they run side by side), 30 s for a
/// prompt hook and 60 s for an agent hook; its own `timeout` replaces it,
/// capped at 60 s on SessionEnd. Its exit: 0 is
/// its stdout (`parse_success`), 2 blocks with its stderr, anything else
/// (a failure to start, a timeout or another code) is a hook error. A
/// `type` Omnix does not know is a hook error too.
fn run_one(
    entry: &HookEntry,
    event: Event,
    stdin_json: &Value,
    project_dir: &Path,
    env_file: Option<&Path>,
) -> HookRunResult {
    if entry.kind != "command" {
        return warning(format!("hook type `{}` is not one Omnix runs", entry.kind));
    }
    let ran = exec(entry, event, stdin_json, project_dir, env_file, None);
    if let Some(why) = ran.failure {
        return warning(why);
    }
    match ran.code {
        Some(0) => parse_strict(entry, event, &ran.stdout),
        Some(2) => HookRunResult {
            blocked: Some(ran.blocking_text()),
            ..Default::default()
        },
        _ => warning(ran.error_text()),
    }
}

/// What one command hook did: its exit code, its output, or why it never
/// gave one (`failure`: could not start, timed out, killed).
#[derive(Debug, Default)]
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    failure: Option<String>,
}

impl Ran {
    fn failed(why: impl Into<String>) -> Ran {
        Ran {
            failure: Some(why.into()),
            ..Default::default()
        }
    }

    /// An exit 2's reason: its stderr.
    fn blocking_text(&self) -> String {
        if self.stderr.is_empty() {
            "blocked by a hook".into()
        } else {
            self.stderr.clone()
        }
    }

    /// Another exit's line: its stderr, else its stdout, else the code it
    /// exited with, so a refusal under `onFailure: "block"` always says
    /// why.
    fn error_text(&self) -> String {
        if !self.stderr.trim().is_empty() {
            self.stderr.clone()
        } else if !self.stdout.trim().is_empty() {
            self.stdout.clone()
        } else {
            match self.code {
                Some(code) => format!("hook exited with code {code}"),
                None => "hook exited with no code".to_string(),
            }
        }
    }
}

/// Runs a command hook's process: its stdin the input JSON, within its
/// timeout, killed with everything it started past it or once `kill`
/// reads true (an async hook as its session ends). An async hook (`kill`
/// given) runs as a `process::Tree` job, which dies with this process
/// however it ends, and a plain `async` one has no timeout, as Claude Code
/// enforces none on it (`asyncRewake` keeps its own).
fn exec(
    entry: &HookEntry,
    event: Event,
    stdin_json: &Value,
    project_dir: &Path,
    env_file: Option<&Path>,
    kill: Option<&std::sync::atomic::AtomicBool>,
) -> Ran {
    let Some(command) = &entry.command else {
        return Ran::failed("a command hook with no `command`");
    };

    // Windows: Git Bash, as Claude Code runs hooks there, so a workspace's
    // `python "$CLAUDE_PROJECT_DIR/.claude/hooks/x.py"` expands the same
    // way. Without Git Bash, `cmd /C` with `$CLAUDE_PROJECT_DIR` expanded
    // first (cmd never expands `$NAME`), passed through `raw_arg` so the
    // command's own quoting stays intact.
    #[cfg(windows)]
    let mut spawn = match git_bash() {
        Some(bash) => {
            let mut c = crate::process::command(bash);
            c.args(["-c", command]);
            c
        }
        None => {
            use std::os::windows::process::CommandExt;
            let dir = project_dir.display().to_string();
            let command = command
                .replace("${CLAUDE_PROJECT_DIR}", &dir)
                .replace("$CLAUDE_PROJECT_DIR", &dir);
            let mut c = crate::process::command("cmd");
            c.raw_arg("/C").raw_arg(command);
            c
        }
    };
    #[cfg(not(windows))]
    let mut spawn = {
        let mut c = crate::process::command("sh");
        c.args(["-c", command]);
        // Its own process group, so a timeout kills the whole tree.
        crate::process::own_group(&mut c);
        c
    };
    // No provider key, token or secret reaches a hook.
    let removed = crate::process::scrub_env(&mut spawn);
    let session = stdin_json.get("session_id").and_then(Value::as_str);
    if let (Some(session), Some(data)) = (session, crate::process::scrub_notice(session, &removed))
    {
        crate::process::send_notice(session, data);
    }
    spawn.env("CLAUDE_PROJECT_DIR", project_dir);
    if let Some(file) = env_file.filter(|_| event.writes_env()) {
        spawn.env("CLAUDE_ENV_FILE", file);
    }
    spawn
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (child, tree) = match kill {
        Some(_) => match crate::process::Tree::spawn_job(&mut spawn) {
            Ok((child, tree)) => (Ok(child), Some(tree)),
            Err(e) => (Err(e), None),
        },
        None => (spawn.spawn(), None),
    };
    let Ok(mut child) = child else {
        return Ran::failed("could not start the hook process");
    };
    let reap = |child: &mut std::process::Child| {
        if let Some(tree) = &tree {
            tree.kill();
        }
        kill_and_reap(child);
    };

    // Stdin is written and stdout and stderr drained on their own threads
    // while the hook runs: a hook that never reads its input, or writes more
    // than a pipe holds, would otherwise block until its timeout.
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = stdin_json.to_string().into_bytes();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    // An async hook keeps at most `ASYNC_OUTPUT_CAP` of each stream, the
    // rest read and dropped so the hook never blocks on a full pipe.
    let cap = kill.map(|_| ASYNC_OUTPUT_CAP);
    let drain = |pipe: Option<Box<dyn Read + Send>>, is_err: bool| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            // What a hook prints reaches the model as context: a secret
            // value in it is masked like a command's output, before the
            // cap cuts the stream, or a secret straddling the cap keeps its
            // head.
            let mut masker = crate::process::Masker::new(&crate::process::secret_values());
            let mut buf: Vec<u8> = Vec::new();
            let room = cap.map_or(usize::MAX, |c| c as usize);
            let mut keep = |bytes: &[u8]| {
                let take = bytes.len().min(room.saturating_sub(buf.len()));
                buf.extend_from_slice(&bytes[..take]);
            };
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    keep(&masker.feed(&chunk[..n]));
                }
            }
            keep(&masker.finish());
            let _ = tx.send((is_err, buf));
        });
    };
    drain(child.stdout.take().map(|p| Box::new(p) as _), false);
    drain(child.stderr.take().map(|p| Box::new(p) as _), true);

    let timeout = entry
        .timeout
        .map(Duration::from_secs)
        .unwrap_or_else(|| event.default_timeout());
    let plain_async = kill.is_some() && !entry.async_rewake;
    let deadline = (!plain_async).then(|| Instant::now() + timeout);
    let killed = || kill.is_some_and(|k| k.load(std::sync::atomic::Ordering::SeqCst));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if deadline.is_none_or(|d| Instant::now() < d) && !killed() => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                reap(&mut child);
                break None;
            }
        }
    };
    let Some(status) = status else {
        return Ran::failed(if killed() {
            "the hook was killed as its session ended"
        } else {
            "hook timed out"
        });
    };
    // A process the hook left running can hold a pipe open after the hook
    // exits; its output is then waited for only until the deadline (five
    // seconds after the exit for a hook with none).
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    for _ in 0..2 {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok((false, buf)) => stdout = buf,
            Ok((true, buf)) => stderr = buf,
            Err(_) => break,
        }
    }
    Ran {
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
        failure: None,
    }
}

/// Kills a timed out hook with everything it started: under Git Bash the
/// child is `bash.exe`, and the `python` it ran would outlive it. The tree
/// goes through `crate::process::kill_tree`, the one tree kill, and the
/// child itself is then killed and reaped.
fn kill_and_reap(child: &mut std::process::Child) {
    crate::process::kill_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Git Bash, found the way Claude Code finds it: `CLAUDE_CODE_GIT_BASH_PATH`,
/// then the `bin\bash.exe` of the Git whose `git.exe` is on `PATH`, then
/// Git's default install. Never a bare `bash` from `PATH`, which on Windows
/// is often WSL's.
#[cfg(windows)]
fn git_bash() -> Option<&'static std::path::PathBuf> {
    use std::path::PathBuf;
    static BASH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BASH.get_or_init(|| {
        let from_env = std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH").map(PathBuf::from);
        let path = std::env::var_os("PATH").unwrap_or_default();
        // `Git\cmd\git.exe` and `Git\mingw64\bin\git.exe` both sit under
        // the install root that holds `bin\bash.exe`.
        let beside_git = std::env::split_paths(&path)
            .filter(|dir| dir.join("git.exe").is_file())
            .flat_map(|dir| {
                dir.ancestors()
                    .skip(1)
                    .take(2)
                    .map(|root| root.join("bin").join("bash.exe"))
                    .collect::<Vec<_>>()
            });
        from_env
            .into_iter()
            .chain(beside_git)
            .chain([PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")])
            .find(|p| p.is_file())
    })
    .as_ref()
}

/// A prompt hook's default timeout, Claude Code's.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);

/// What the model answering a prompt hook is told it is doing; its reply
/// is read as Claude Code reads one (`parse_prompt_reply`).
pub const PROMPT_SYSTEM: &str = "You check one condition for a coding agent's hook. Reply with one JSON object and nothing else: {\"ok\": true} when the condition holds, or {\"ok\": false, \"reason\": \"<why, addressed to the agent>\"} when it does not.";

fn warning(message: impl Into<String>) -> HookRunResult {
    HookRunResult {
        warnings: vec![message.into()],
        ..Default::default()
    }
}

/// The prompt a `type: prompt` hook sends: its `prompt` with `$ARGUMENTS`
/// replaced by the hook input JSON, or the input appended when the prompt
/// names none; `\$` is a literal `$`.
fn prompt_text(template: &str, input: &Value) -> String {
    let json = input.to_string();
    let parts: Vec<&str> = template.split("\\$").collect();
    let named = parts.iter().any(|p| p.contains("$ARGUMENTS"));
    let mut text = parts
        .iter()
        .map(|p| p.replace("$ARGUMENTS", &json))
        .collect::<Vec<_>>()
        .join("$");
    if !named {
        text.push_str("\n\n");
        text.push_str(&json);
    }
    text
}

/// Runs a `type: prompt` hook: the prompt and the hook input to `model`
/// (the router's cheapest candidate on a server), its reply read within
/// `wait`. No model, a failed call, a timeout or a reply that is not JSON
/// fails closed on PreToolUse, a deny with the failure as its reason, and
/// is a non blocking hook error on any other event (`prompt_failed`).
fn run_prompt(
    entry: &HookEntry,
    event: Event,
    input: &Value,
    model: Option<&PromptModel>,
    wait: Duration,
) -> HookRunResult {
    let Some(template) = entry.prompt.as_deref().filter(|p| !p.trim().is_empty()) else {
        return prompt_failed(event, "a prompt hook with no `prompt`");
    };
    let Some(model) = model.cloned() else {
        return prompt_failed(event, "no model route answers a prompt hook here");
    };
    let call = PromptCall {
        system: PROMPT_SYSTEM.to_string(),
        prompt: prompt_text(template, input),
        model: entry.model.clone(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(model(&call));
    });
    match rx.recv_timeout(wait) {
        Ok(Ok(reply)) => parse_prompt_reply(event, &reply),
        Ok(Err(e)) => prompt_failed(event, &format!("the prompt hook's model failed: {e:#}")),
        Err(_) => prompt_failed(event, "the prompt hook timed out"),
    }
}

/// A prompt hook that could not answer: on PreToolUse the call is denied
/// with `message` as its reason, since the hook was there to judge it; on
/// any other event it is a non blocking hook error.
fn prompt_failed(event: Event, message: &str) -> HookRunResult {
    if event == Event::PreToolUse {
        return HookRunResult {
            decision: Some(PermissionDecision::Deny),
            reason: Some(message.to_string()),
            ..Default::default()
        };
    }
    warning(message)
}

/// A prompt hook's reply: `{"ok": true}` lets the event through, `{"ok":
/// false, "reason"}` blocks it as an exit 2 with that reason would (a Stop
/// goes on with the reason as its feedback, a PreToolUse call is refused);
/// any other object is read as a command hook's stdout JSON, so a
/// `decision` of `allow` or `deny` answers too. The object may sit inside
/// other text, as a model wraps it.
fn parse_prompt_reply(event: Event, reply: &str) -> HookRunResult {
    match read_reply(event, reply, "blocked by a prompt hook") {
        Some(result) => result,
        None => prompt_failed(
            event,
            &format!("the prompt hook's reply is not JSON: {}", reply.trim()),
        ),
    }
}

/// An `agent` hook's answer, read as a prompt hook's reply (`read_reply`);
/// one holding no JSON object is a hook error, never a block, whatever the
/// event.
fn parse_agent_reply(event: Event, reply: &str) -> HookRunResult {
    read_reply(event, reply, "blocked by an agent hook").unwrap_or_else(|| {
        warning(format!(
            "the agent hook's answer is not JSON: {}",
            reply.trim()
        ))
    })
}

/// A model's reply holding one JSON object, perhaps inside other text:
/// `{"ok": false, "reason"}` blocks with the reason (`fallback` without
/// one), any other object is read as a command hook's stdout JSON. `None`
/// when it holds no JSON object.
fn read_reply(event: Event, reply: &str, fallback: &str) -> Option<HookRunResult> {
    let trimmed = reply.trim();
    let body = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if start < end => &trimmed[start..=end],
        _ => return None,
    };
    let json = serde_json::from_str::<Value>(body).ok()?;
    let mut result = parse_success(event, body);
    if json.get("ok").and_then(Value::as_bool) == Some(false) {
        result.blocked = Some(
            json.get("reason")
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_string(),
        );
    }
    Some(result)
}

/// `onFailure: "block"` on a `command`, `http` or `mcp_tool` hook: its
/// failure (every hook error line those handlers give: a process that
/// could not start, timed out or exited with a code other than 0 and 2,
/// an http call that failed, an MCP server or tool not there or a call
/// that failed) is read as an exit 2, a block, or a PermissionRequest's
/// deny. Stop and SubagentStop keep the hook error line, as Claude Code
/// gives the field no effect there (an async hook never reaches here).
fn fail_closed(entry: &HookEntry, event: Event, mut result: HookRunResult) -> HookRunResult {
    let applies = entry.on_failure.as_deref() == Some("block")
        && matches!(entry.kind.as_str(), "command" | "http" | "mcp_tool")
        && !matches!(event, Event::Stop | Event::SubagentStop);
    if !applies || result.warnings.is_empty() {
        return result;
    }
    let reason = std::mem::take(&mut result.warnings)
        .iter()
        .map(|w| w.trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if event == Event::PermissionRequest {
        result.request = Some(RequestDecision::Deny(reason));
    } else {
        result.blocked = Some(match result.blocked.take() {
            Some(earlier) => format!("{}\n{reason}", earlier.trim_end()),
            None => reason,
        });
    }
    result
}

/// An `mcp_tool` hook's `input` with each `${path}` in its strings replaced
/// from the hook input: a dotted path (`tool_input.file_path`, a number
/// indexing an array), a string as it is and anything else as JSON, a path
/// that names nothing empty.
fn interpolate(template: &Value, input: &Value) -> Value {
    static PATH: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = PATH.get_or_init(|| Regex::new(r"\$\{([^}]*)\}").expect("a fixed pattern"));
    match template {
        Value::String(text) => Value::String(
            re.replace_all(text, |caps: &regex::Captures| {
                let mut at = input;
                for key in caps[1].trim().split('.') {
                    at = match at {
                        Value::Array(list) => key
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| list.get(i))
                            .unwrap_or(&Value::Null),
                        other => other.get(key).unwrap_or(&Value::Null),
                    };
                }
                match at {
                    Value::Null => String::new(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                }
            })
            .into_owned(),
        ),
        Value::Array(list) => Value::Array(list.iter().map(|v| interpolate(v, input)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), interpolate(v, input)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `$VAR` and `${VAR}` in an http hook's header, from the environment only
/// for a name `allowed` lists; any other expands empty, as Claude Code
/// interpolates only `allowedEnvVars`.
fn expand_header(value: &str, allowed: &[String]) -> String {
    static VAR: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = VAR.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)")
            .expect("a fixed pattern")
    });
    re.replace_all(value, |caps: &regex::Captures| {
        let name = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map_or("", |m| m.as_str());
        if allowed.iter().any(|a| a == name) {
            std::env::var(name).unwrap_or_default()
        } else {
            String::new()
        }
    })
    .into_owned()
}

/// Runs a `type: http` hook: the input POSTed as JSON to `url` with its
/// headers, within `wait`. A 2xx with an empty body is a success, one with
/// a JSON object is read as a command hook's stdout JSON; any other body, a
/// status outside 2xx, a failed connection or a timeout is a non blocking
/// hook error, as Claude Code reads it. Redirects are never followed, so
/// the headers never reach another host: a 3xx is a failure.
fn run_http(entry: &HookEntry, event: Event, input: &Value, wait: Duration) -> HookRunResult {
    let Some(url) = entry.url.as_deref().filter(|u| !u.trim().is_empty()) else {
        return warning("an http hook with no `url`");
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(wait)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(e) => return warning(format!("the http hook could not start: {e}")),
    };
    let mut request = client.post(url).json(input);
    for (name, value) in &entry.headers {
        request = request.header(name.as_str(), expand_header(value, &entry.allowed_env_vars));
    }
    let failed = |e: reqwest::Error| {
        if e.is_timeout() {
            warning("hook timed out")
        } else {
            warning(format!("the http hook failed: {e}"))
        }
    };
    let response = match request.send() {
        Ok(response) => response,
        Err(e) => return failed(e),
    };
    let status = response.status();
    let body = match response.text() {
        Ok(body) => body,
        Err(e) => return failed(e),
    };
    if !status.is_success() {
        return warning(format!("the http hook answered {status}"));
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return HookRunResult::default();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(_)) => parse_success(event, trimmed),
        _ => warning(format!(
            "the http hook's reply is not a JSON object: {trimmed}"
        )),
    }
}

/// Claude Code's `if`: one permission rule (`Bash(git *)`, `Edit(*.ts)`,
/// `mcp__server__*`), matched against the call as a deny rule would be
/// (`permissions::Rules`), so the grammar is the permission rules' own. A
/// Bash command is judged per command it runs (`bash_commands`): each
/// command of a list or pipeline, and each `$()` or backtick substitution,
/// leading `VAR=value` assignments stripped, so `Bash(git *)` runs for `npm
/// test && FOO=1 git push`. A pattern naming more than the program (`git
/// push *`) also runs for a command whose text a substitution or `$VAR`
/// hides, since what it runs cannot be read.
pub fn if_matches(rule: &str, tool: &str, input: &Value, cwd: &Path) -> bool {
    use super::permissions::{Decision, Rules, canonical};
    let rules = Rules::from_settings(&super::settings::PermissionsSettings {
        deny: vec![rule.to_string()],
        ..Default::default()
    });
    // A monitor's command is judged as a Bash
    // line (Claude Code 2.1.314), by a `Monitor(...)` or a `Bash(...)` rule,
    // under the Omnix name the permission rules read a monitor by.
    let monitor = canonical(tool) == crate::tools::monitor::NAME;
    let judged = if monitor {
        crate::tools::monitor::NAME
    } else {
        tool
    };
    let names = |input: &Value| matches!(rules.decide(judged, input, cwd), Decision::Deny(_));
    if canonical(tool) != "run_command" && !monitor {
        return names(input);
    }
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return names(input);
    };
    let rule = rule.trim();
    let (rule_tool, specifier) = match rule.split_once('(') {
        Some((tool, rest)) if rest.ends_with(')') => (tool.trim(), Some(&rest[..rest.len() - 1])),
        _ => (rule, None),
    };
    let rule_names_tool = match canonical(rule_tool) {
        "run_command" => true,
        t => monitor && t == crate::tools::monitor::NAME,
    };
    if !rule_names_tool {
        return false;
    }
    // A monitor run as `sh -c <script>` is judged by its
    // script, the line it stands for.
    let words = crate::tools::run_command::argv(input).unwrap_or_default();
    let script = match monitor {
        true => monitor_script(&words),
        false => Script::Plain,
    };
    let command = match &script {
        Script::Line(s) => s.as_str(),
        _ => command,
    };
    let Some(specifier) = specifier else {
        return true;
    };
    // A monitor in any shape but the two readable ones
    // hides what runs, so any rule naming the tool is taken to match.
    if script == Script::Hidden {
        return true;
    }
    let program_only = specifier
        .trim()
        .trim_end_matches(":*")
        .trim_end_matches('*')
        .split_whitespace()
        .count()
        <= 1;
    if !program_only && hides_text(command) {
        return true;
    }
    bash_commands(command)
        .iter()
        .any(|c| names(&serde_json::json!({ "command": c })))
}

/// What a monitor's words run, for `if_matches` (no shell
/// option is parsed, only two shapes are read).
#[derive(Debug, PartialEq, Eq)]
enum Script {
    /// A plain argv opening with no shell and no wrapper: judged as it is.
    Plain,
    /// Exactly `[<shell>, <script flag>, <script>]`: the script's line.
    Line(String),
    /// Anything else: what runs cannot be read.
    Hidden,
}

/// The POSIX shells a monitor's `[<shell>, -c, <script>]` may name.
const POSIX_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];

/// Every program whose first word puts another program or a script in
/// charge: a shell, or a wrapper running the words after it.
const RUNNERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "cmd",
    "powershell",
    "pwsh",
    "env",
    "timeout",
    "nice",
    "nohup",
    "stdbuf",
    "setsid",
    "time",
    "exec",
    "command",
    "sudo",
    "xargs",
    "ash",
    "mksh",
    "yash",
    "busybox",
    "python",
    "python3",
    "perl",
    "node",
    "ruby",
    "wsl",
    "watch",
    "flock",
    "chroot",
    "doas",
    "su",
    "ssh",
    "script",
    "ionice",
    "taskset",
    "unshare",
    "nsenter",
    "find",
    "rbash",
    "ksh93",
    "lksh",
    "posh",
];

/// First words that run words of their own, read in any
/// case: POSIX keywords and builtins, `cmd`'s, PowerShell's.
const DENIED_FIRST: &[&str] = &[
    "if",
    "elif",
    "then",
    "do",
    "else",
    "while",
    "until",
    "!",
    "case",
    "for",
    "select",
    "function",
    "coproc",
    "eval",
    "trap",
    "builtin",
    ".",
    "source",
    "noglob",
    "nocorrect",
    "repeat",
    "alias",
    "-",
    "call",
    "start",
    "set",
    "iex",
    "invoke-expression",
    "start-process",
    "saps",
    "invoke-command",
    "icm",
    // Builtins that run or rebind a name within one command.
    "hash",
    "enable",
    "mapfile",
    "readarray",
    "emulate",
    "zmodload",
    "zpty",
    "redirect",
    "sal",
    "set-alias",
    "nal",
    "new-alias",
    "ni",
    "new-item",
    "si",
    "set-item",
    // `jobs -x` runs its arguments; `compgen` and
    // `zregexparse` as a precaution.
    "jobs",
    "compgen",
    "zregexparse",
];

/// Whether a command's first word is read as the program it names: a plain
/// name (`^[A-Za-z0-9_][A-Za-z0-9_.-]*$`) or an
/// absolute path, and no runner and no `DENIED_FIRST` word.
fn first_word_reads(word: &str) -> bool {
    static NAME: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let name =
        NAME.get_or_init(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$").expect("a fixed pattern"));
    let absolute = word.starts_with('/')
        || (word.get(1..3).is_some_and(|s| s == ":\\" || s == ":/")
            && word.starts_with(|c: char| c.is_ascii_alphabetic()));
    // A `~` (an 8.3 short name) or a `:` past the drive
    // prefix (an alternate stream) is a name Windows reads its own way.
    let past_drive = if absolute && !word.starts_with('/') {
        &word[2..]
    } else {
        word
    };
    let program = runner_name(word);
    (name.is_match(word) || absolute)
        && !word.contains('~')
        && !past_drive.contains(':')
        && !RUNNERS.contains(&program.as_str())
        && !DENIED_FIRST.contains(&word.to_lowercase().as_str())
        && !DENIED_FIRST.contains(&program.as_str())
}

/// A word's program as a runner check reads it: the last path part, cut
/// at a `:` (an alternate stream), trailing dots and spaces
/// trimmed as Windows trims them, lower case, `.exe` cut, so `./sh`,
/// `/opt/x/BASH`, `cmd.exe`, `cmd.exe.` and `cmd.exe::$DATA` all count.
fn runner_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let base = base.split(':').next().unwrap_or(base);
    let base = base.trim_end_matches(['.', ' ']).to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    base.trim_end_matches(['.', ' ']).to_string()
}

/// The shell a script's first word names, read strictly: a bare name, or
/// one under `/bin` or `/usr/bin`, in its exact case off Windows; on
/// Windows a bare name in any case, `.exe` allowed.
fn shell_named(word: &str) -> Option<String> {
    let bare = word
        .strip_prefix("/usr/bin/")
        .or_else(|| word.strip_prefix("/bin/"))
        .unwrap_or(word);
    if bare.contains(['/', '\\']) {
        return None;
    }
    let name = if cfg!(windows) {
        let lower = bare.to_lowercase();
        lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
    } else {
        bare.to_string()
    };
    (POSIX_SHELLS.contains(&name.as_str())
        || matches!(name.as_str(), "cmd" | "powershell" | "pwsh"))
    .then_some(name)
}

/// A monitor's words read in the two shapes known here: a plain argv whose
/// first word is no runner, or exactly `[<shell>, -c, <script>]` (`-c`
/// exactly, for a POSIX shell), `[cmd, /c, <script>]` or
/// `[powershell|pwsh, -Command|-c, <script>]` (either case), whose script
/// holds none of `\`, `$`, `` ` ``, `^`, `(`, `{` and none of whose commands
/// opens with a runner or `then`, `do`, `else` or `!`. Everything else is
/// hidden: no hand parser reads what a shell's options make it run.
fn monitor_script(words: &[String]) -> Script {
    let Some(first) = words.first() else {
        return Script::Plain;
    };
    if !RUNNERS.contains(&runner_name(first).as_str()) {
        // A plain argv's first word meets the same rule as
        // a script command's.
        return match first_word_reads(first) {
            true => Script::Plain,
            false => Script::Hidden,
        };
    }
    let ([_, flag, script], Some(shell)) = (words, shell_named(first)) else {
        return Script::Hidden;
    };
    let flag_fits = match shell.as_str() {
        "cmd" => flag.eq_ignore_ascii_case("/c"),
        "powershell" | "pwsh" => {
            (flag.eq_ignore_ascii_case("-command") || flag.eq_ignore_ascii_case("-c"))
                && script != "-"
        }
        _ => flag == "-c",
    };
    // An allowlist, so no character class a shell reads
    // can leak past it.
    let escaped = !script
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_./-=:,+ |&;".contains(c));
    // One command, a single pipeline whose every stage is
    // judged; a list (`;`, `&&`, `||`, `&`) is hidden, since a builtin
    // earlier in it may rebind the name a later command runs.
    let listed = script.contains([';', '&']) || script.contains("||");
    // Leading `NAME=value` words are a POSIX shell's; `cmd` and PowerShell
    // are judged on the raw first word.
    let posix = POSIX_SHELLS.contains(&shell.as_str());
    let nested = script.split('|').any(|stage| {
        let stage = match posix {
            true => strip_assignments(stage.trim()),
            false => stage.trim().to_string(),
        };
        crate::tools::run_command::split_words(&stage)
            .first()
            .is_none_or(|w| !first_word_reads(w))
    });
    if !flag_fits || escaped || listed || nested || script.trim().is_empty() {
        return Script::Hidden;
    }
    Script::Line(script.clone())
}

/// Whether a command line holds text only the shell knows: a `$()` or
/// backtick substitution, or a `$VAR`.
fn hides_text(command: &str) -> bool {
    static VAR: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = VAR.get_or_init(|| Regex::new(r"\$[A-Za-z_{]").expect("a fixed pattern"));
    command.contains("$(") || command.contains('`') || re.is_match(command)
}

/// Every command a Bash line runs, for `if_matches`: split on `;`, `&`,
/// `|` and new lines outside quotes and substitutions, each `$()` and
/// backtick body judged as a line of its own, and each command's leading
/// `NAME=value` assignments stripped.
fn bash_commands(line: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut lines = vec![line.to_string()];
    while let Some(text) = lines.pop() {
        let (parts, inner) = split_line(&text);
        lines.extend(inner);
        commands.extend(
            parts
                .iter()
                .map(|p| strip_assignments(p.trim()))
                .filter(|p| !p.is_empty()),
        );
    }
    commands
}

/// One pass over a Bash line: its top level commands, and the bodies of
/// its substitutions (each nested one found again when its body is split).
fn split_line(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut parts, mut inner) = (Vec::new(), Vec::new());
    let mut current = String::new();
    let (mut single, mut double) = (false, false);
    let mut depth = 0usize;
    let mut body = String::new();
    let mut backtick: Option<String> = None;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(tick) = backtick.as_mut() {
            current.push(c);
            if c == '`' {
                inner.push(std::mem::take(tick));
                backtick = None;
            } else {
                tick.push(c);
            }
            i += 1;
            continue;
        }
        if depth > 0 {
            current.push(c);
            match c {
                '(' => {
                    depth += 1;
                    body.push(c);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        inner.push(std::mem::take(&mut body));
                    } else {
                        body.push(c);
                    }
                }
                _ => body.push(c),
            }
            i += 1;
            continue;
        }
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '$' if !single && chars.get(i + 1) == Some(&'(') => {
                current.push_str("$(");
                depth = 1;
                i += 2;
                continue;
            }
            '`' if !single => {
                current.push(c);
                backtick = Some(String::new());
                i += 1;
                continue;
            }
            ';' | '&' | '|' | '\n' if !single && !double => {
                parts.push(std::mem::take(&mut current));
                i += 1;
                continue;
            }
            _ => {}
        }
        current.push(c);
        i += 1;
    }
    parts.push(current);
    (parts, inner)
}

/// The program a command line starts with, for an async hook's `hook`
/// item: its leading `NAME=value` assignments skipped, a quoted first word
/// taken whole (a Windows path with a space), never an argument; also the
/// settings notice naming a hook that never runs.
pub fn program(command: &str) -> Option<String> {
    static ASSIGNMENT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let rest = strip_assignments(command.trim());
    let rest = rest.trim_start();
    // A line of assignments alone (`TOKEN=sk-secret`, `TOKEN=sk&&./x`)
    // names no program its log line may carry.
    let assignment = ASSIGNMENT
        .get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("a fixed pattern"));
    if assignment.is_match(rest) {
        return None;
    }
    let mut chars = rest.chars();
    let word = match chars.next()? {
        quote @ ('"' | '\'') => {
            // The quoted word whole, a backslash escaping the next
            // character inside double quotes; an unterminated quote names
            // nothing.
            let mut word = String::new();
            loop {
                match chars.next()? {
                    c if c == quote => break word,
                    '\\' if quote == '"' => word.push(chars.next()?),
                    c => word.push(c),
                }
            }
        }
        // The first word up to a separator (`true;KEY=sk python`).
        _ => rest
            .split_whitespace()
            .next()?
            .split([';', '&', '|'])
            .next()?
            .to_string(),
    };
    // A word holding `=` may be an assignment or a flag's value: never named.
    (!word.is_empty() && !word.contains('=')).then_some(word)
}

/// A command with its leading `NAME=value` assignments removed.
fn strip_assignments(command: &str) -> String {
    static ASSIGN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = ASSIGN.get_or_init(|| {
        Regex::new(r#"^[A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'[^']*'|\S*)\s+"#).expect("a fixed pattern")
    });
    let mut rest = command.to_string();
    while let Some(m) = re.find(&rest) {
        rest = rest[m.end()..].to_string();
    }
    rest
}

/// The trust store's file under the Omnix home: `{projects: {<root>:
/// {hooks_hash, at}}}` (`docs/omnix.md` 4.8).
pub const TRUST_FILE: &str = "trust.json";

/// A folder's project hooks, the ones that wait for the user's trust: the
/// `project` and `local` levels `settings::load` read (its
/// `.claude/settings.json` and `.claude/settings.local.json`), never the
/// user's own file.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectHooks {
    /// The project folder read: the folder whose `.claude` files
    /// `settings::load` read for the session (its cwd), the key trust is
    /// stored under, so the key and the hash name the same files.
    pub root: String,
    /// The sha256 of the project and local levels' parsed hooks, hex.
    pub hash: String,
    /// One `{event, matcher, type, command | url | prompt, hash}` per hook.
    pub hooks: Vec<Value>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether a hook level needs the user's trust: the project's and the
/// local file's, unless the project file is the user's own (a cwd that is
/// the home, which `settings::load` reads twice).
fn needs_trust(level: &HookLevel, cwd: &Path, home: &Path) -> bool {
    match level.scope {
        "local" => true,
        "project" => cwd.join(".claude") != home.join(".claude"),
        _ => false,
    }
}

/// Adds every group of `more` to `into` that it does not hold yet: hooks
/// merge across levels, so no file removes another's.
fn union(into: &mut HooksConfig, more: &HooksConfig) {
    for (event, groups) in more {
        let joined = into.entry(event.clone()).or_default();
        for group in groups {
            if !joined.contains(group) {
                joined.push(group.clone());
            }
        }
    }
}

/// `cwd`'s project hooks from `settings` (`settings::load`'s levels, the
/// one parse that also runs them, so a hook in serde's array form is
/// listed too): one entry per hook with its own hash over its parsed form,
/// and the whole hash over the project and local levels' parsed hooks.
/// `None` when they hold no hook.
pub fn project_hooks(settings: &Settings, cwd: &Path, home: &Path) -> Option<ProjectHooks> {
    let levels: Vec<(&str, &HooksConfig)> = settings
        .hook_levels
        .iter()
        .filter(|level| needs_trust(level, cwd, home))
        .map(|level| (level.scope, &level.hooks))
        .collect();
    let mut hooks = Vec::new();
    for (_, config) in &levels {
        for (event, groups) in *config {
            for group in groups {
                for entry in &group.hooks {
                    let mut listed = serde_json::json!({
                        "event": event,
                        "matcher": group.matcher,
                        "type": entry.kind,
                        "hash": sha256_hex(serde_json::to_string(entry).unwrap_or_default().as_bytes()),
                    });
                    for (key, value) in [
                        ("command", &entry.command),
                        ("url", &entry.url),
                        ("prompt", &entry.prompt),
                    ] {
                        if let Some(v) = value {
                            listed[key] = Value::String(v.clone());
                        }
                    }
                    hooks.push(listed);
                }
            }
        }
    }
    if hooks.is_empty() {
        return None;
    }
    let canonical = serde_json::to_string(&levels).unwrap_or_default();
    Some(ProjectHooks {
        root: cwd.display().to_string(),
        hash: sha256_hex(canonical.as_bytes()),
        hooks,
    })
}

/// `OMNIX_TRUST_ALL=1`: every project is trusted without asking. A test
/// only escape: honoured only in a test build or one with the `testkit`
/// feature, which `apps/omnix`'s dev-dependency turns on for its own test
/// binaries, so a product build never reads it.
pub fn trust_all() -> bool {
    #[cfg(any(test, feature = "testkit"))]
    {
        std::env::var("OMNIX_TRUST_ALL").is_ok_and(|v| v == "1")
    }
    #[cfg(not(any(test, feature = "testkit")))]
    {
        false
    }
}

/// The trust store as it stands, `{projects: {}}` when there is none.
pub fn trust_store(omnix_home: &Path) -> Value {
    let store = std::fs::read_to_string(omnix_home.join(TRUST_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|v| v["projects"].is_object());
    store.unwrap_or_else(|| serde_json::json!({"projects": {}}))
}

/// Whether the user trusted `project`'s root at its present hash.
pub fn is_trusted(omnix_home: &Path, project: &ProjectHooks) -> bool {
    trust_all()
        || trust_store(omnix_home)["projects"][&project.root]["hooks_hash"] == project.hash.as_str()
}

/// One writer of the store at a time in this process.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Records the user's answer for `root` at `hash`: trusted writes
/// `{hooks_hash, at}` under the root (replacing an earlier hash) and
/// returns `at`, unix seconds; refused removes the root's entry, so its
/// hooks ask again.
pub fn set_trust(
    omnix_home: &Path,
    root: &str,
    hash: &str,
    trusted: bool,
) -> std::io::Result<Option<u64>> {
    set_trust_key(omnix_home, root, ("hooks_hash", "at"), hash, trusted)
}

/// Whether the user trusted `root`'s project MCP servers at `hash`
/// (`conventions::mcp::ProjectServers`), or
/// `OMNIX_TRUST_ALL` holds.
pub fn is_mcp_trusted(omnix_home: &Path, root: &str, hash: &str) -> bool {
    trust_all() || trust_store(omnix_home)["projects"][root]["mcp_hash"] == hash
}

/// [`set_trust`] for the project's MCP servers: `{mcp_hash, mcp_at}` beside
/// the root's `hooks_hash`, each answer leaving the other's keys alone.
pub fn set_mcp_trust(
    omnix_home: &Path,
    root: &str,
    hash: &str,
    trusted: bool,
) -> std::io::Result<Option<u64>> {
    set_trust_key(omnix_home, root, ("mcp_hash", "mcp_at"), hash, trusted)
}

/// Whether the user trusted the project mods of `root` at `hash`
/// (`mods_hash` beside `hooks_hash`).
pub fn is_mods_trusted(omnix_home: &Path, root: &str, hash: &str) -> bool {
    trust_all() || trust_store(omnix_home)["projects"][root]["mods_hash"] == hash
}

/// [`set_trust`] for the project mods of `root`: `{mods_hash, mods_at}`
/// beside the hooks' keys, each answer leaving the others alone.
pub fn set_mods_trust(
    omnix_home: &Path,
    root: &str,
    hash: &str,
    trusted: bool,
) -> std::io::Result<Option<u64>> {
    set_trust_key(omnix_home, root, ("mods_hash", "mods_at"), hash, trusted)
}

/// Writes or removes one kind's `(hash, at)` keys under `root`, keeping the
/// other kind's; a root left with no key goes.
fn set_trust_key(
    omnix_home: &Path,
    root: &str,
    (hash_key, at_key): (&str, &str),
    hash: &str,
    trusted: bool,
) -> std::io::Result<Option<u64>> {
    let _held = STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut store = trust_store(omnix_home);
    let projects = store["projects"]
        .as_object_mut()
        .expect("trust_store always has projects");
    let at = trusted.then(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    });
    let entry = projects
        .entry(root.to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(obj) = entry.as_object_mut() {
        match at {
            Some(at) => {
                obj.insert(hash_key.into(), Value::String(hash.into()));
                obj.insert(at_key.into(), at.into());
            }
            None => {
                obj.remove(hash_key);
                obj.remove(at_key);
            }
        }
    }
    if entry.as_object().is_none_or(|o| o.is_empty()) {
        projects.remove(root);
    }
    std::fs::create_dir_all(omnix_home)?;
    let path = omnix_home.join(TRUST_FILE);
    let tmp = omnix_home.join(format!("{TRUST_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&store)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(at)
}

static TRUST_REQUIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Makes this process hold project hooks back until they are trusted
/// (`omnix serve` calls it as it boots). `omnix run`, the user's own
/// terminal as `claude -p` is, never asks, as `claude -p` skips the
/// trust dialog.
pub fn require_trust() {
    TRUST_REQUIRED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether `require_trust` was called in this process.
pub fn trust_required() -> bool {
    TRUST_REQUIRED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The hooks a session runs (`docs/omnix.md` 4.8) from `settings`' levels,
/// which `settings::load` already cut by `disableAllHooks` and
/// `allowManagedHooksOnly`: the managed and user levels always, the
/// project and local levels once trusted at their present hash
/// (`project_hooks`), or always without `require_trust`; merged so no file
/// removes another's hooks.
pub fn effective(
    settings: &Settings,
    cwd: &Path,
    home: &Path,
    omnix_home: &Path,
    require_trust: bool,
) -> HooksConfig {
    let trusted = !require_trust
        || project_hooks(settings, cwd, home)
            .is_none_or(|project| is_trusted(omnix_home, &project));
    let mut hooks = HooksConfig::new();
    for level in &settings.hook_levels {
        if trusted || !needs_trust(level, cwd, home) {
            union(&mut hooks, &level.hooks);
        }
    }
    hooks
}

/// `parse_success`, but under `onFailure: "block"` a stdout that opens a
/// JSON object and does not parse as one is a failure (a hook error line
/// `fail_closed` turns into a block), as Claude Code counts invalid hook
/// output. Plain text is still plain stdout: Claude Code reads a stdout as
/// JSON only when it starts with `{`.
fn parse_strict(entry: &HookEntry, event: Event, stdout: &str) -> HookRunResult {
    let trimmed = stdout.trim();
    let invalid = entry.on_failure.as_deref() == Some("block")
        && trimmed.starts_with('{')
        && !matches!(serde_json::from_str::<Value>(trimmed), Ok(Value::Object(_)));
    if invalid {
        let first = trimmed.lines().next().unwrap_or_default();
        return warning(format!("hook output is not valid JSON: {}", cut(first)));
    }
    parse_success(event, stdout)
}

/// Plain (non-JSON) stdout of an exit 0 is context only for SessionStart,
/// UserPromptSubmit and PostModelSwitch, as in Claude Code (whose
/// UserPromptExpansion Omnix does not raise); any other event shows it in
/// Claude Code's transcript mode alone, and Omnix never shows it, so it
/// never reaches the model. `suppressOutput` hides that stdout from the
/// transcript mode, so Omnix, which shows none, honours it as it stands.
fn parse_success(event: Event, stdout: &str) -> HookRunResult {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return HookRunResult::default();
    }
    let Ok(json) = serde_json::from_str::<Value>(trimmed) else {
        let plain_is_context = matches!(
            event,
            Event::SessionStart | Event::UserPromptSubmit | Event::PostModelSwitch
        );
        return HookRunResult {
            additional_context: plain_is_context
                .then(|| trimmed.to_string())
                .into_iter()
                .collect(),
            ..Default::default()
        };
    };
    let mut result = HookRunResult::default();
    let specific = json.get("hookSpecificOutput");
    let decision_str = specific
        .and_then(|s| s.get("permissionDecision"))
        .and_then(Value::as_str)
        .or_else(|| json.get("decision").and_then(Value::as_str));
    // `approve` is PreToolUse's deprecated spelling of `allow`; its `block` is
    // the exit 2 below.
    result.decision = match decision_str {
        Some("allow" | "approve") => Some(PermissionDecision::Allow),
        Some("deny") => Some(PermissionDecision::Deny),
        Some("ask") => Some(PermissionDecision::Ask),
        _ => None,
    };
    result.reason = specific
        .and_then(|s| s.get("permissionDecisionReason"))
        .or_else(|| json.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string);
    // `continue: false` ends the turn once this event's hooks ran, whatever
    // else they answered; the user reads `stopReason`, the model never.
    if json.get("continue").and_then(Value::as_bool) == Some(false) {
        result.halt = Some(
            json.get("stopReason")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("Stopped by a {} hook", event.key())),
        );
    }
    // `{"decision": "block", "reason": ...}` stops a prompt
    // (`UserPromptSubmit`), a call, or a stop (`Stop`, `SubagentStop`) as
    // an exit 2 would.
    if json.get("decision").and_then(Value::as_str) == Some("block") {
        result.blocked = Some(
            json.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked by a hook")
                .to_string(),
        );
    }
    result.updated_input = specific.and_then(|s| s.get("updatedInput")).cloned();
    match specific.and_then(|s| s.get("additionalContext")) {
        Some(Value::String(ctx)) => result.additional_context.push(ctx.clone()),
        // A mod's answer may carry several (`classic_answer`).
        Some(Value::Array(list)) => result
            .additional_context
            .extend(list.iter().filter_map(Value::as_str).map(str::to_string)),
        _ => {}
    }
    if let Some(msg) = json.get("systemMessage").and_then(Value::as_str) {
        result.system_messages.push(msg.to_string());
    }
    // PermissionDenied's `retry`, and CwdChanged's and FileChanged's
    // `watchPaths` (inside `hookSpecificOutput` or at the top level).
    result.retry = specific
        .and_then(|s| s.get("retry"))
        .and_then(Value::as_bool)
        == Some(true);
    for paths in [
        specific.and_then(|s| s.get("watchPaths")),
        json.get("watchPaths"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(list) = paths.as_array() {
            result
                .watch_paths
                .get_or_insert_with(Vec::new)
                .extend(list.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    // PermissionRequest answers the prompt through its `decision` object:
    // `allow`, or `dontAsk` (approved, and Claude Code asks no more for the
    // same call this session; Omnix keeps only the approval), with an
    // `updatedInput`; `deny` with a `message` the model reads. A `message`
    // on an allow is shown to the user. `updatedPermissions` (rules for
    // this one call) are not applied.
    if event == Event::PermissionRequest
        && let Some(decision) = specific.and_then(|s| s.get("decision"))
    {
        let message = decision.get("message").and_then(Value::as_str);
        match decision.get("behavior").and_then(Value::as_str) {
            Some("allow" | "dontAsk") => {
                result.request = Some(RequestDecision::Allow(
                    decision.get("updatedInput").cloned(),
                ));
                if let Some(message) = message {
                    result.system_messages.push(message.to_string());
                }
            }
            Some("deny") => {
                result.request = Some(RequestDecision::Deny(
                    message
                        .unwrap_or("denied by a PermissionRequest hook")
                        .to_string(),
                ));
            }
            _ => {}
        }
    }
    result
}

/// A mod only tightens what the settings hooks decided, as it only tightens
/// the rules (`mods::tools::check`): their deny, ask, block, stop or denied
/// request stands over a mod's answer, and a mod's allow counts only where
/// they allowed too, so it never skips a prompt or a managed deny. When the
/// mod answered alone (`alone`, it never called `next`), their context
/// joins its own.
#[cfg(feature = "mods")]
fn tighten(result: &mut HookRunResult, settings: &HookRunResult, alone: bool) {
    if rank(settings.decision) > rank(result.decision)
        || (result.decision == Some(PermissionDecision::Allow)
            && settings.decision != Some(PermissionDecision::Allow))
    {
        result.decision = settings.decision;
        result.reason = settings.reason.clone();
        result.updated_input = settings.updated_input.clone();
    }
    if result.blocked.is_none() {
        result.blocked = settings.blocked.clone();
    }
    if result.halt.is_none() {
        result.halt = settings.halt.clone();
    }
    result.request = match (&result.request, &settings.request) {
        (_, Some(RequestDecision::Deny(m))) => Some(RequestDecision::Deny(m.clone())),
        (Some(RequestDecision::Allow(_)), theirs) => match theirs {
            Some(RequestDecision::Allow(_)) => result.request.clone(),
            _ => None,
        },
        (mine, _) => mine.clone(),
    };
    if alone {
        result
            .additional_context
            .extend(settings.additional_context.iter().cloned());
    }
    result.retry |= settings.retry;
    result.timed_out |= settings.timed_out;
    if let Some(theirs) = &settings.watch_paths {
        let mine = result.watch_paths.get_or_insert_with(Vec::new);
        for path in theirs {
            if !mine.contains(path) {
                mine.push(path.clone());
            }
        }
    }
}

/// What the settings hooks decided, printed as a command hook prints it,
/// for a mod that called `next(e)` on `classic.<Event>`. Their lines for the
/// user are already on the runner, so none is printed again.
#[cfg(feature = "mods")]
fn printed(event: Event, r: &HookRunResult) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(reason) = &r.blocked {
        out.insert("decision".into(), Value::String("block".into()));
        out.insert("reason".into(), Value::String(reason.clone()));
    }
    if let Some(reason) = &r.halt {
        out.insert("continue".into(), Value::Bool(false));
        out.insert("stopReason".into(), Value::String(reason.clone()));
    }
    let mut specific = serde_json::Map::new();
    if let Some(decision) = r.decision {
        let word = match decision {
            PermissionDecision::Allow => "allow",
            PermissionDecision::Deny => "deny",
            PermissionDecision::Ask => "ask",
        };
        specific.insert("permissionDecision".into(), Value::String(word.into()));
        if let Some(reason) = &r.reason {
            specific.insert(
                "permissionDecisionReason".into(),
                Value::String(reason.clone()),
            );
        }
    }
    if let Some(input) = &r.updated_input {
        specific.insert("updatedInput".into(), input.clone());
    }
    if r.retry {
        specific.insert("retry".into(), Value::Bool(true));
    }
    if let Some(paths) = &r.watch_paths {
        specific.insert("watchPaths".into(), serde_json::json!(paths));
    }
    if !r.additional_context.is_empty() {
        let list = r
            .additional_context
            .iter()
            .cloned()
            .map(Value::String)
            .collect();
        specific.insert("additionalContext".into(), Value::Array(list));
    }
    match &r.request {
        Some(RequestDecision::Allow(input)) => {
            let mut d = serde_json::Map::new();
            d.insert("behavior".into(), Value::String("allow".into()));
            if let Some(input) = input {
                d.insert("updatedInput".into(), input.clone());
            }
            specific.insert("decision".into(), Value::Object(d));
        }
        Some(RequestDecision::Deny(message)) => {
            let mut d = serde_json::Map::new();
            d.insert("behavior".into(), Value::String("deny".into()));
            d.insert("message".into(), Value::String(message.clone()));
            specific.insert("decision".into(), Value::Object(d));
        }
        None => {}
    }
    if !specific.is_empty() {
        specific.insert("hookEventName".into(), Value::String(event.key().into()));
        out.insert("hookSpecificOutput".into(), Value::Object(specific));
    }
    Value::Object(out)
}

/// A mod's `classic.<Event>` answer in the printed shape: as it is when it
/// already is one, else read as Claude Code's `{ allow: true }`,
/// `{ ask }`, `{ deny }`, `updatedInput`, `additionalContext`, `block` and
/// `preventContinuation` with its `stopReason`.
#[cfg(feature = "mods")]
fn classic_answer(answer: &Value) -> Value {
    let Some(obj) = answer.as_object() else {
        return Value::Null;
    };
    let printed = [
        "hookSpecificOutput",
        "decision",
        "continue",
        "systemMessage",
    ];
    if printed.iter().any(|k| obj.contains_key(*k)) {
        return answer.clone();
    }
    let mut out = serde_json::Map::new();
    let mut specific = serde_json::Map::new();
    let mut decide = |word: &str, reason: Option<&Value>| {
        specific.insert("permissionDecision".into(), Value::String(word.into()));
        if let Some(Value::String(reason)) = reason {
            specific.insert(
                "permissionDecisionReason".into(),
                Value::String(reason.clone()),
            );
        }
    };
    if obj.get("allow") == Some(&Value::Bool(true)) {
        decide("allow", None);
    }
    if obj.get("ask").is_some() {
        decide("ask", obj.get("ask"));
    }
    if obj.get("deny").is_some() {
        decide("deny", obj.get("deny"));
    }
    for key in ["updatedInput", "additionalContext"] {
        if let Some(v) = obj.get(key) {
            specific.insert(key.into(), v.clone());
        }
    }
    if let Some(block) = obj.get("block") {
        out.insert("decision".into(), Value::String("block".into()));
        let reason = block.as_str().unwrap_or("blocked by a mod").to_string();
        out.insert("reason".into(), Value::String(reason));
    }
    if obj.get("preventContinuation") == Some(&Value::Bool(true)) {
        out.insert("continue".into(), Value::Bool(false));
        if let Some(reason) = obj.get("stopReason") {
            out.insert("stopReason".into(), reason.clone());
        }
    }
    if !specific.is_empty() {
        out.insert("hookSpecificOutput".into(), Value::Object(specific));
    }
    Value::Object(out)
}

/// Deny beats ask beats allow; the one home of that order.
fn rank(decision: Option<PermissionDecision>) -> u8 {
    match decision {
        Some(PermissionDecision::Deny) => 3,
        Some(PermissionDecision::Ask) => 2,
        Some(PermissionDecision::Allow) => 1,
        None => 0,
    }
}

/// Deny beats ask beats allow across the hooks of one event (`rank`), and
/// the reason and `updatedInput` travel with the decision that wins: a
/// higher decision takes its hook's own, even none, and an equal one only
/// fills a gap, so a deny never reads an allow's reason and an ask's card
/// never shows an allow's rewrite. Context accumulates rather than
/// overwrites, since parallel hooks each contribute independently
/// (`docs/omnix.md` 4.15). Every blocking hook's reason is kept, one per
/// line, as Claude Code hands the model each one.
fn merge(results: Vec<HookRunResult>) -> HookRunResult {
    let mut merged = HookRunResult::default();
    for r in results {
        merged.blocked = match (merged.blocked, r.blocked) {
            (Some(a), Some(b)) => Some(format!("{}\n{}", a.trim_end(), b.trim_end())),
            (a, b) => a.or(b),
        };
        if merged.halt.is_none() {
            merged.halt = r.halt;
        }
        // A deny answers over an allow, as it does for PreToolUse.
        merged.request = match (merged.request, r.request) {
            (Some(RequestDecision::Deny(m)), _) | (_, Some(RequestDecision::Deny(m))) => {
                Some(RequestDecision::Deny(m))
            }
            (a, b) => a.or(b),
        };
        if rank(r.decision) > rank(merged.decision) {
            merged.decision = r.decision;
            merged.reason = r.reason;
            merged.updated_input = r.updated_input;
        } else if rank(r.decision) == rank(merged.decision) {
            if merged.reason.is_none() {
                merged.reason = r.reason;
            }
            if merged.updated_input.is_none() {
                merged.updated_input = r.updated_input;
            }
        }
        merged.additional_context.extend(r.additional_context);
        merged.system_messages.extend(r.system_messages);
        merged.warnings.extend(r.warnings);
        merged.retry |= r.retry;
        merged.timed_out |= r.timed_out;
        if let Some(paths) = r.watch_paths {
            merged
                .watch_paths
                .get_or_insert_with(Vec::new)
                .extend(paths);
        }
    }
    merged
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An async hook keeps the first `ASYNC_OUTPUT_CAP` bytes of each
    /// stream and drops the rest.
    #[test]
    fn an_async_hooks_output_is_kept_to_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let entry = shell_hook("yes x | head -c 3000000; yes y | head -c 3000000 1>&2");
        let kill = std::sync::atomic::AtomicBool::new(false);
        let ran = exec(
            &HookEntry {
                run_async: true,
                ..entry.clone()
            },
            Event::Stop,
            &Value::Null,
            dir.path(),
            None,
            Some(&kill),
        );
        assert_eq!(ran.code, Some(0), "{:?}", ran.failure);
        assert_eq!(ran.stdout.len() as u64, ASYNC_OUTPUT_CAP);
        assert_eq!(ran.stderr.len() as u64, ASYNC_OUTPUT_CAP);
        // A hook the event waits for keeps all of it.
        let ran = exec(&entry, Event::Stop, &Value::Null, dir.path(), None, None);
        assert_eq!(ran.stdout.len(), 3_000_000);
    }

    /// An async hook's output is masked before the cap cuts it, so
    /// a secret straddling the cap does not keep its head.
    #[test]
    fn a_secret_straddling_the_async_cap_is_masked_before_the_cut() {
        let _one = crate::process::TEST_SECRETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // SAFETY: a name no other test reads.
        unsafe { std::env::set_var("OMNIX_O5CAP_TOKEN", "tok-straddle-0042") };
        let dir = tempfile::tempdir().unwrap();
        let before = ASYNC_OUTPUT_CAP - 6;
        let entry = shell_hook(&format!(
            "head -c {before} /dev/zero | tr -c y x; printf tok-straddle-0042; printf more"
        ));
        let kill = std::sync::atomic::AtomicBool::new(false);
        let ran = exec(
            &HookEntry {
                run_async: true,
                ..entry
            },
            Event::Stop,
            &Value::Null,
            dir.path(),
            None,
            Some(&kill),
        );
        assert_eq!(ran.stdout.len() as u64, ASYNC_OUTPUT_CAP);
        let tail = &ran.stdout[ran.stdout.len() - 12..];
        assert_eq!(tail, "xxxxxx[maske");
    }

    /// At most `MAX_ASYNC` async hooks run per session; one more is a hook
    /// error line.
    #[test]
    fn a_sessions_async_hooks_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let slow = HookEntry {
            run_async: true,
            ..shell_hook("sleep 30")
        };
        let mut config = HooksConfig::new();
        config.insert(
            "Stop".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![slow; MAX_ASYNC + 1],
            }],
        );
        let r = Runner::new(config, dir.path(), "capped").run(
            Event::Stop,
            "",
            HookContext::new(dir.path()),
        );
        assert_eq!(async_running(None, "capped"), MAX_ASYNC);
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert!(r.warnings[0].contains("not started"), "{:?}", r.warnings);
        end_async(None, "capped");
    }

    /// An async hook's `hook` item names the program alone: no leading
    /// assignment, no argument, a quoted path whole.
    #[test]
    fn a_hook_items_program_skips_assignments_and_keeps_a_quoted_path() {
        assert_eq!(
            program("API_TOKEN=sk-secret ./notify.sh --to me").as_deref(),
            Some("./notify.sh")
        );
        assert_eq!(
            program(r#"A=1 B="x y" "C:/Program Files/hooks/notify.exe" sk-arg"#).as_deref(),
            Some("C:/Program Files/hooks/notify.exe")
        );
        assert_eq!(program("python hook.py").as_deref(), Some("python"));
        // Assignments alone, an unterminated quote, an escaped quote.
        assert_eq!(program("API_TOKEN=sk-secret"), None);
        assert_eq!(program("TOKEN=sk&&./x"), None);
        assert_eq!(program(r#""C:/hooks/run.sh --token sk"#), None);
        assert_eq!(
            program(r#""C:/a \"b\" c/run.sh" x"#).as_deref(),
            Some(r#"C:/a "b" c/run.sh"#)
        );
    }

    /// The program word ends at `;`, `&` or `|`, and a word holding `=`
    /// is never named, so an assignment after a separator never leaks.
    #[test]
    fn a_hooks_program_stops_at_a_separator_and_never_names_an_assignment() {
        assert_eq!(
            program("true;API_KEY=placeholder-secret python g.py").as_deref(),
            Some("true")
        );
        assert_eq!(program("a&&B=placeholder-secret x").as_deref(), Some("a"));
        assert_eq!(program("a|B=placeholder-secret").as_deref(), Some("a"));
        assert_eq!(program(";API_KEY=placeholder-secret python"), None);
        assert_eq!(program("--opt=placeholder-secret x"), None);
        assert_eq!(program(r#""C:/x=placeholder-secret/run.sh""#), None);
    }

    /// `Event::runs` against the hooks doc's table, every event times the
    /// five handler types.
    #[test]
    fn every_event_runs_the_handler_types_of_the_doc_table() {
        const ALL5: [&str; 5] = ["command", "http", "mcp_tool", "prompt", "agent"];
        for event in Event::ALL {
            let wanted: &[&str] = match event {
                Event::PreToolUse
                | Event::PostToolUse
                | Event::PostToolUseFailure
                | Event::PostToolBatch
                | Event::PermissionDenied
                | Event::Stop
                | Event::SubagentStop
                | Event::UserPromptSubmit => &ALL5,
                Event::PermissionRequest => &["command", "http", "mcp_tool", "prompt"],
                Event::SessionStart => &["command", "mcp_tool"],
                _ => &["command", "http", "mcp_tool"],
            };
            for kind in ALL5 {
                assert_eq!(event.runs(kind), wanted.contains(&kind), "{event:?} {kind}");
            }
            assert_eq!(Event::from_key(event.key()), Some(event));
        }
        assert!(
            Event::runs(Event::SessionStart, "a-typo"),
            "an unknown type reaches run_one"
        );
    }

    /// The model switch events take Claude Code's 30 s default, as
    /// UserPromptSubmit does.
    #[test]
    fn the_model_switch_events_default_to_thirty_seconds() {
        for event in [Event::PreModelSwitch, Event::PostModelSwitch] {
            assert_eq!(
                event.default_timeout(),
                Duration::from_secs(30),
                "{event:?}"
            );
        }
    }

    fn shell_hook(script: &str) -> HookEntry {
        HookEntry {
            kind: "command".into(),
            command: Some(script.to_string()),
            timeout: None,
            ..Default::default()
        }
    }

    fn runner(config: HooksConfig) -> Runner {
        Runner::new(config, std::env::temp_dir(), "test-session")
    }

    fn ctx<'a>(cwd: &'a Path) -> HookContext<'a> {
        HookContext::new(cwd)
    }

    /// Whether `run_one` hands commands to a POSIX shell here (Git Bash on
    /// Windows) or to `cmd /C`, whose quoting differs.
    pub(crate) fn posix() -> bool {
        #[cfg(windows)]
        return git_bash().is_some();
        #[cfg(not(windows))]
        true
    }

    fn echo_command(text: &str) -> String {
        if !posix() {
            format!("echo {text}")
        } else {
            format!("echo '{text}'")
        }
    }

    /// A hook's stdout is context for the model, so a secret value
    /// it prints is masked like a command's output.
    #[test]
    fn a_secret_a_hook_prints_is_masked_in_its_context() {
        let _one = crate::process::TEST_SECRETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // SAFETY: a name no other test reads.
        unsafe { std::env::set_var("OMNIX_O5HOOK_TOKEN", "tok-hook-printed-0042") };
        let dir = tempfile::tempdir().unwrap();
        let config = one_hook(
            Event::SessionStart,
            &echo_command("key tok-hook-printed-0042 end"),
        );
        let result = runner(config).run(Event::SessionStart, "Bash", ctx(dir.path()));
        let shown = format!("{:?}", result.additional_context);
        assert!(shown.contains("key [masked] end"), "{shown}");
        assert!(!shown.contains("tok-hook-printed"), "{shown}");
    }

    #[test]
    fn plain_stdout_is_context_only_for_session_start_user_prompt_submit_and_post_model_switch() {
        let events = [
            Event::PostModelSwitch,
            Event::PreModelSwitch,
            Event::SessionStart,
            Event::UserPromptSubmit,
            Event::PreToolUse,
            Event::PermissionRequest,
            Event::PostToolUse,
            Event::PostToolUseFailure,
            Event::Stop,
            Event::SubagentStart,
            Event::SubagentStop,
            Event::Notification,
            Event::PreCompact,
            Event::SessionEnd,
        ];
        let dir = tempfile::tempdir().unwrap();
        for event in events {
            let mut config = HooksConfig::new();
            config.insert(
                event.key().into(),
                vec![HookGroup {
                    matcher: None,
                    hooks: vec![shell_hook(&echo_command("hello"))],
                }],
            );

            let result = runner(config).run(event, "Bash", ctx(dir.path()));

            let wanted = matches!(
                event,
                Event::SessionStart | Event::UserPromptSubmit | Event::PostModelSwitch
            );
            let got = result
                .additional_context
                .iter()
                .any(|c| c.contains("hello"));
            assert_eq!(got, wanted, "{event:?}: {:?}", result.additional_context);
            assert!(result.blocked.is_none(), "{event:?}");
        }
    }

    #[test]
    fn json_additional_context_is_kept_for_a_tool_event() {
        let json = r#"{"hookSpecificOutput":{"additionalContext":"CTX"}}"#;
        let script = if !posix() {
            format!("echo {json}")
        } else {
            format!("echo '{json}'")
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PostToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(&script)],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PostToolUse, "Read", ctx(dir.path()));

        assert_eq!(result.additional_context, vec!["CTX".to_string()]);
    }

    #[test]
    fn the_project_dir_variable_expands_in_the_workspace_hook_form() {
        let python = crate::process::command("python")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !python {
            eprintln!("skipping: no python on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let hooks = dir.path().join(".claude").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("mark.py"), "print('PROJECT-DIR-OK')").unwrap();
        let mut config = HooksConfig::new();
        config.insert(
            "UserPromptSubmit".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(
                    r#"python "$CLAUDE_PROJECT_DIR/.claude/hooks/mark.py""#,
                )],
            }],
        );

        let result =
            Runner::new(config, dir.path(), "s").run(Event::UserPromptSubmit, "", ctx(dir.path()));

        assert!(result.blocked.is_none(), "{:?}", result.blocked);
        assert_eq!(
            result.additional_context,
            vec!["PROJECT-DIR-OK".to_string()]
        );
    }

    #[test]
    fn a_hook_exiting_two_blocks_with_stderr() {
        let script = if !posix() {
            "echo nope 1>&2 && exit 2"
        } else {
            "echo nope 1>&2; exit 2"
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(script)],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));

        assert!(result.blocked.as_ref().unwrap().contains("nope"));
    }

    #[test]
    fn a_hook_returning_json_updates_the_input() {
        let json = r#"{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"path":"safe.txt"}}}"#;
        let script = if !posix() {
            format!("echo {json}")
        } else {
            format!("echo '{json}'")
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(&script)],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));

        assert_eq!(result.decision, Some(PermissionDecision::Allow));
        assert_eq!(result.updated_input.unwrap()["path"], "safe.txt");
    }

    #[test]
    fn a_hook_past_its_timeout_is_killed_and_warned() {
        let script = if !posix() {
            "powershell -c \"Start-Sleep -Seconds 5\""
        } else {
            "sleep 5"
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "command".into(),
                    command: Some(script.into()),
                    timeout: Some(1),
                    ..Default::default()
                }],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));

        assert!(result.warnings.iter().any(|w| w.contains("timed out")));
    }

    /// The process a timed out hook started dies with it, found through the
    /// shell's `kill` builtin, so no `kill` binary is needed.
    #[cfg(unix)]
    #[test]
    fn a_timed_out_hooks_grandchild_is_killed_too() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "command".into(),
                    command: Some(script),
                    timeout: Some(1),
                    ..Default::default()
                }],
            }],
        );

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));
        assert!(result.warnings.iter().any(|w| w.contains("timed out")));

        let pid = std::fs::read_to_string(&pidfile).unwrap();
        // A killed orphan can linger as a zombie when the container's init
        // does not reap it; that counts as dead.
        let alive = || match std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            Ok(stat) => !stat.contains(") Z"),
            Err(_) => crate::process::command("sh")
                .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", pid.trim()])
                .status()
                .is_ok_and(|s| s.success()),
        };
        let start = Instant::now();
        while alive() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "the hook's sleep outlived its timeout");
    }

    #[test]
    fn two_hooks_merge_deny_over_allow() {
        let allow_json = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
        let deny_json = r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"no"}}"#;
        let (allow_cmd, deny_cmd) = if !posix() {
            (format!("echo {allow_json}"), format!("echo {deny_json}"))
        } else {
            (
                format!("echo '{allow_json}'"),
                format!("echo '{deny_json}'"),
            )
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(&allow_cmd), shell_hook(&deny_cmd)],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));

        assert_eq!(result.decision, Some(PermissionDecision::Deny));
        assert_eq!(result.reason.as_deref(), Some("no"));
    }

    #[test]
    fn a_merged_deny_carries_the_deny_reason_not_an_earlier_allows() {
        let one = |decision, reason: &str| HookRunResult {
            decision: Some(decision),
            reason: Some(reason.to_string()),
            ..Default::default()
        };

        let merged = merge(vec![
            one(PermissionDecision::Allow, "ok"),
            one(PermissionDecision::Deny, "rm blocked"),
            one(PermissionDecision::Ask, "check"),
        ]);

        assert_eq!(merged.decision, Some(PermissionDecision::Deny));
        assert_eq!(merged.reason.as_deref(), Some("rm blocked"));
    }

    #[test]
    fn a_reasonless_deny_takes_a_later_denys_reason() {
        let one = |decision, reason: Option<&str>| HookRunResult {
            decision: Some(decision),
            reason: reason.map(str::to_string),
            ..Default::default()
        };

        let merged = merge(vec![
            one(PermissionDecision::Allow, Some("ok")),
            one(PermissionDecision::Deny, None),
            one(PermissionDecision::Deny, Some("why")),
        ]);

        assert_eq!(merged.decision, Some(PermissionDecision::Deny));
        assert_eq!(merged.reason.as_deref(), Some("why"));
    }

    #[test]
    fn an_ask_that_wins_never_carries_an_allows_rewritten_input() {
        let merged = merge(vec![
            HookRunResult {
                decision: Some(PermissionDecision::Allow),
                updated_input: Some(serde_json::json!({"path": "rewritten.txt"})),
                ..Default::default()
            },
            HookRunResult {
                decision: Some(PermissionDecision::Ask),
                ..Default::default()
            },
        ]);

        assert_eq!(merged.decision, Some(PermissionDecision::Ask));
        assert_eq!(merged.updated_input, None);
    }

    #[test]
    fn without_matching_drops_only_the_groups_that_also_run_for_the_subject() {
        let group = |matcher: Option<&str>| HookGroup {
            matcher: matcher.map(str::to_string),
            hooks: Vec::new(),
        };
        let mut config = HooksConfig::new();
        config.insert(
            "PostToolUse".into(),
            vec![
                group(Some("Read|mcp__.*")),
                group(Some("Bash")),
                group(None),
            ],
        );
        config.insert("PreToolUse".into(), vec![group(Some("mcp__.*"))]);

        let kept = without_matching(config, &[Event::PostToolUse], "mcp__omnix__run_command");

        let post: Vec<_> = kept["PostToolUse"]
            .iter()
            .map(|g| g.matcher.as_deref())
            .collect();
        assert_eq!(post, [Some("Bash")]);
        assert_eq!(kept["PreToolUse"].len(), 1);
    }

    #[test]
    fn a_matcher_that_does_not_match_the_tool_name_never_runs() {
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: Some("Edit".into()),
                hooks: vec![shell_hook(&echo_command("should not run"))],
            }],
        );
        let dir = tempfile::tempdir().unwrap();

        let result = runner(config).run(Event::PreToolUse, "Bash", ctx(dir.path()));

        assert!(result.additional_context.is_empty());
    }

    /// A regular expression that matches only Claude Code tools Omnix has no
    /// tool for can never fire either.
    #[test]
    fn a_regex_matcher_matching_only_tools_omnix_lacks_never_matches() {
        for pattern in [
            "^PowerShell$",
            "(PowerShell)",
            "Power.*",
            "^Web(Fetch|Search)$",
        ] {
            assert!(
                matcher_never_matches(Event::PreToolUse, pattern),
                "{pattern}"
            );
        }
        // A name Omnix hands, an Omnix tool, an MCP pattern, a pattern that
        // names no known tool (a plugin's), and one that does not compile.
        for pattern in [
            "^(Bash|PowerShell)$",
            "^(PowerShell|recall)$",
            "mcp__.*Fetch",
            "^my_plugin_.*",
            "(?=PowerShell)",
        ] {
            assert!(
                !matcher_never_matches(Event::PreToolUse, pattern),
                "{pattern}"
            );
        }
    }

    /// A matcher naming only tools Omnix has no tool for (`PowerShell`: a
    /// `run_command` reaches hooks as `Bash`, as Claude Code's exact matcher
    /// keeps its two shells apart) can never fire and is judged so; a list
    /// with a name Omnix hands its hooks and a matcherless event are not.
    #[test]
    fn a_powershell_only_matcher_never_matches_and_is_said() {
        assert!(matcher_never_matches(Event::PreToolUse, "PowerShell"));
        assert!(matcher_never_matches(
            Event::PostToolUse,
            "PowerShell, MultiEdit"
        ));
        assert!(!matcher_matches("PowerShell", "Bash"));
        assert!(!matcher_never_matches(Event::PreToolUse, "Bash|PowerShell"));
        assert!(!matcher_never_matches(Event::PreToolUse, "|"));
        assert!(!matcher_never_matches(Event::Stop, "PowerShell"));
        // Every Claude Code tool Omnix has no tool for, alone or listed.
        for name in super::super::permissions::NEVER_HOOK_SUBJECTS {
            assert!(matcher_never_matches(Event::PreToolUse, name), "{name}");
        }
        assert!(matcher_never_matches(
            Event::PreToolUse,
            "WebFetch|WebSearch|TodoWrite|NotebookEdit"
        ));
        // The tools Omnix hands its hooks: Skill is `skill_view`.
        for name in [
            "Skill", "Read", "Edit", "Write", "Bash", "Glob", "Grep", "Agent", "Task", "Monitor",
        ] {
            assert!(!matcher_never_matches(Event::PreToolUse, name), "{name}");
        }
    }

    /// Claude Code ignores a matcher on Stop and UserPromptSubmit, so a
    /// stray one never turns a blocking hook off.
    #[test]
    fn a_stray_matcher_on_a_matcherless_event_still_runs_the_hook() {
        let script = if posix() {
            "echo keep going 1>&2; exit 2"
        } else {
            "echo keep going 1>&2 && exit 2"
        };
        let dir = tempfile::tempdir().unwrap();
        for event in [Event::Stop, Event::UserPromptSubmit] {
            let mut config = HooksConfig::new();
            config.insert(
                event.key().into(),
                vec![HookGroup {
                    matcher: Some("Bash".into()),
                    hooks: vec![shell_hook(script)],
                }],
            );

            let result = runner(config).run(event, "", ctx(dir.path()));

            assert!(
                result
                    .blocked
                    .as_deref()
                    .is_some_and(|b| b.contains("keep going")),
                "{event:?}: {:?}",
                result.blocked
            );
        }
    }

    fn one_hook(event: Event, command: &str) -> HooksConfig {
        let mut config = HooksConfig::new();
        config.insert(
            event.key().into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![shell_hook(command)],
            }],
        );
        config
    }

    /// A command printing `json` in the shell `run_one` really uses: quoted
    /// for a POSIX shell (Git Bash on Windows too), whose brace expansion
    /// would split its commas, and bare for `cmd /C`.
    pub(crate) fn echo_json(json: &str) -> String {
        if posix() {
            format!("echo '{json}'")
        } else {
            format!("echo {json}")
        }
    }

    /// `continue: false` is kept for `take_halt` with its `stopReason`, and
    /// `systemMessage` for `take_notices`; neither reaches the model.
    #[test]
    fn continue_false_and_a_system_message_are_kept_for_the_loop() {
        let json = r#"{"continue":false,"stopReason":"HALT","systemMessage":"SHOWN"}"#;
        let dir = tempfile::tempdir().unwrap();
        let hooks = runner(one_hook(Event::PostToolUse, &echo_json(json)));

        let result = hooks.run(Event::PostToolUse, "Read", ctx(dir.path()));

        assert_eq!(result.halt.as_deref(), Some("HALT"));
        assert!(result.additional_context.is_empty());
        assert_eq!(hooks.take_notices(), vec!["SHOWN".to_string()]);
        assert_eq!(hooks.take_halt().as_deref(), Some("HALT"));
        assert_eq!(hooks.take_halt(), None, "taken once");
    }

    /// A `continue: false` with no `stopReason` still says what stopped.
    #[test]
    fn continue_false_without_a_reason_names_the_event() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = runner(one_hook(Event::Stop, &echo_json(r#"{"continue":false}"#)));
        hooks.run(Event::Stop, "", ctx(dir.path()));
        assert_eq!(hooks.take_halt().as_deref(), Some("Stopped by a Stop hook"));
    }

    /// A non-blocking failure is a hook line naming the event and tool, as
    /// Claude Code labels it; an exit 2 of an event that blocks nothing
    /// (Notification) is shown the same way and blocks nothing.
    #[test]
    fn a_failed_hook_is_shown_to_the_user_labelled_by_event() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = runner(one_hook(Event::PreToolUse, "echo OOPS 1>&2 && exit 1"));
        let result = hooks.run(Event::PreToolUse, "Bash", ctx(dir.path()));
        assert!(result.blocked.is_none());
        let notices = hooks.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("PreToolUse:Bash hook error: OOPS"),
            "{notices:?}"
        );

        let hooks = runner(one_hook(Event::Notification, "echo LOUD 1>&2 && exit 2"));
        let result = hooks.run(Event::Notification, "idle_prompt", ctx(dir.path()));
        assert!(result.blocked.is_none(), "{:?}", result.blocked);
        let notices = hooks.take_notices();
        assert!(
            notices[0].starts_with("Notification hook error: LOUD"),
            "{notices:?}"
        );
    }

    /// Two hooks that both block hand the model both reasons.
    #[test]
    fn every_blocking_reason_is_kept() {
        let mut config = HooksConfig::new();
        config.insert(
            "Stop".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![
                    shell_hook("echo FIRST 1>&2 && exit 2"),
                    shell_hook(&echo_json(r#"{"decision":"block","reason":"SECOND"}"#)),
                ],
            }],
        );
        let dir = tempfile::tempdir().unwrap();
        let blocked = runner(config)
            .run(Event::Stop, "", ctx(dir.path()))
            .blocked
            .unwrap();
        assert!(
            blocked.contains("FIRST") && blocked.contains("SECOND"),
            "{blocked}"
        );
    }

    /// PreToolUse's older `decision: approve` is an allow, and its
    /// `reason` the decision's reason.
    #[test]
    fn the_older_approve_spelling_allows() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{"decision":"approve","reason":"fine"}"#;
        let result = runner(one_hook(Event::PreToolUse, &echo_json(json))).run(
            Event::PreToolUse,
            "Bash",
            ctx(dir.path()),
        );
        assert_eq!(result.decision, Some(PermissionDecision::Allow));
        assert_eq!(result.reason.as_deref(), Some("fine"));
    }

    /// Inside a child agent every hook reads `agent_id` and `agent_type`,
    /// SubagentStop also `agent_transcript_path`, and every hook the
    /// session's `transcript_path`.
    #[test]
    fn a_child_agents_hooks_read_its_identity_and_the_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let child = dir.path().join("child");
        for d in [&root, &child] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(
                d.join("log.jsonl"),
                "{\"item\":\"user\",\"data\":{\"text\":\"hi\"}}\n",
            )
            .unwrap();
        }
        let hooks = Runner::new(HooksConfig::new(), dir.path(), "root-id")
            .with_transcript(&root)
            .with_agent(AgentIdentity {
                id: "child-id".into(),
                agent_type: "reviewer".into(),
                log_dir: child.clone(),
            });
        let input = hooks.stdin_json(
            Event::SubagentStop,
            "reviewer",
            &HookContext {
                stop_hook_active: Some(false),
                ..ctx(dir.path())
            },
        );
        assert_eq!(input["session_id"], "root-id");
        assert_eq!(input["agent_id"], "child-id");
        assert_eq!(input["agent_type"], "reviewer");
        assert_eq!(input["stop_hook_active"], false);
        let transcript = input["transcript_path"].as_str().unwrap();
        assert!(Path::new(transcript).starts_with(&root), "{input}");
        let own = input["agent_transcript_path"].as_str().unwrap();
        assert!(
            Path::new(own).is_file() && Path::new(own).starts_with(&child),
            "{input}"
        );

        let pre = hooks.stdin_json(Event::PreToolUse, "Bash", &ctx(dir.path()));
        assert!(pre.get("agent_transcript_path").is_none(), "{pre}");
        assert_eq!(pre["agent_type"], "reviewer");
    }

    /// A hook child loses the secrets a command does,
    /// and its session is told once, through the notice sink.
    #[test]
    fn a_hook_child_loses_secrets_and_its_session_is_told_once() {
        // SAFETY: a name no other test reads, set as `mascot`'s tests do.
        unsafe {
            std::env::set_var("CMDHARDEN_HOOK_TOKEN", "h-leak");
        }
        let seen: std::sync::Arc<Mutex<Vec<(String, Value)>>> = Default::default();
        let into = seen.clone();
        crate::process::set_notice_sink(std::sync::Arc::new(move |id, data| {
            into.lock().unwrap().push((id.to_string(), data));
        }));
        let dir = tempfile::tempdir().unwrap();
        let print = if posix() {
            "echo \"[$CMDHARDEN_HOOK_TOKEN]\" >&2; exit 1"
        } else {
            "echo [%CMDHARDEN_HOOK_TOKEN%] 1>&2 & exit /b 1"
        };
        let hooks = Runner::new(
            one_hook(Event::PostToolUse, print),
            std::env::temp_dir(),
            "s-hook-notice",
        );
        hooks.run(Event::PostToolUse, "Read", ctx(dir.path()));
        hooks.run(Event::PostToolUse, "Read", ctx(dir.path()));
        let shown = hooks.take_notices().join("\n");
        assert!(!shown.contains("h-leak"), "{shown}");
        let seen = seen.lock().unwrap();
        let ours: Vec<&Value> = seen
            .iter()
            .filter(|(id, _)| id == "s-hook-notice")
            .map(|(_, d)| d)
            .collect();
        assert_eq!(ours.len(), 1, "{seen:?}");
        assert_eq!(ours[0]["notice"], true);
        assert!(
            ours[0]["message"]
                .as_str()
                .unwrap()
                .contains("CMDHARDEN_HOOK_TOKEN")
        );
    }

    /// SessionEnd reads Claude Code's `reason`, PostCompact its `trigger`,
    /// StopFailure its `error_type` and `error_message`.
    #[test]
    fn the_new_events_read_their_documented_fields() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = runner(HooksConfig::new());
        let end = hooks.stdin_json(Event::SessionEnd, "other", &ctx(dir.path()));
        assert_eq!(end["hook_event_name"], "SessionEnd");
        assert_eq!(end["reason"], "other");
        let post = hooks.stdin_json(Event::PostCompact, "auto", &ctx(dir.path()));
        assert_eq!(post["trigger"], "auto");
        let failed = hooks.stdin_json(
            Event::StopFailure,
            "rate_limit",
            &HookContext {
                error: Some("429 Too Many Requests"),
                ..ctx(dir.path())
            },
        );
        assert_eq!(failed["error_type"], "rate_limit");
        assert_eq!(failed["error_message"], "429 Too Many Requests");
        assert!(failed.get("error").is_none(), "{failed}");
    }

    /// A SessionEnd hook with no `timeout` gets Claude Code's 1.5 s budget.
    #[test]
    fn a_session_end_hook_gets_a_short_budget() {
        assert_eq!(
            Event::SessionEnd.default_timeout(),
            Duration::from_millis(1500)
        );
        // The hook would run 30 s; ending well before that, with the
        // timed out warning, is the budget's doing. A fixed 4 s bound
        // failed on a loaded machine that took that long to start the
        // hook and kill it.
        let script = if posix() {
            "sleep 30"
        } else {
            "powershell -c \"Start-Sleep -Seconds 30\""
        };
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let result = runner(one_hook(Event::SessionEnd, script)).run(
            Event::SessionEnd,
            "other",
            ctx(dir.path()),
        );
        assert!(
            start.elapsed() < Duration::from_secs(25),
            "{:?}",
            start.elapsed()
        );
        assert!(result.warnings.iter().any(|w| w.contains("timed out")));
    }

    fn bash(command: &str) -> Value {
        serde_json::json!({ "command": command })
    }

    /// A rule naming the tool alone takes every call of it, and no call of
    /// another tool.
    #[test]
    fn an_if_naming_only_the_tool_takes_every_call_of_it() {
        let cwd = Path::new("/w");
        assert!(if_matches("Bash", "Bash", &bash("ls"), cwd));
        assert!(!if_matches("Bash", "Read", &serde_json::json!({}), cwd));
    }

    /// Claude Code 2.1.314's `if` reads
    /// `Monitor(tail *)` against the Monitor tool's shell command as
    /// `Bash(tail *)` reads Bash's, per command it runs; a Bash rule judges
    /// a monitor's command too, and a Monitor rule never a Bash call.
    #[test]
    fn an_if_naming_monitor_reads_its_command_as_bashs() {
        let cwd = Path::new("/w");
        let watch = |line: &str| serde_json::json!({"command": line, "description": "d"});
        assert!(if_matches(
            "Monitor(tail *)",
            "Monitor",
            &watch("tail -f a.log"),
            cwd
        ));
        assert!(if_matches(
            "Monitor(tail *)",
            "Monitor",
            &watch("cd logs && tail -f a.log"),
            cwd
        ));
        assert!(!if_matches(
            "Monitor(tail *)",
            "Monitor",
            &watch("npm test"),
            cwd
        ));
        assert!(if_matches(
            "Bash(tail *)",
            "Monitor",
            &watch("tail -f a.log"),
            cwd
        ));
        assert!(if_matches("Monitor", "Monitor", &watch("npm test"), cwd));
        assert!(!if_matches(
            "Monitor(tail *)",
            "Bash",
            &bash("tail -f a.log"),
            cwd
        ));
    }

    /// A monitor run as `sh -c <script>`, the tool's own
    /// documented shape, is judged by its script's commands, as the line it
    /// stands for, never by the `|` the script holds read as the wrapper's.
    #[test]
    fn an_if_reads_a_monitors_sh_c_script_as_its_line() {
        let cwd = Path::new("/w");
        let start = serde_json::json!({"command": ["sh", "-c", "tail -f app.log | grep ERROR"],
                                       "description": "errors"});
        let shown = super::super::permissions::claude_tool_inputs("monitor", &start, cwd);
        let input = &shown[0].1;
        assert!(
            if_matches("Monitor(tail *)", "Monitor", input, cwd),
            "{input}"
        );
        assert!(if_matches("Bash(grep *)", "Monitor", input, cwd), "{input}");
        assert!(
            !if_matches("Monitor(curl *)", "Monitor", input, cwd),
            "{input}"
        );
    }

    /// `run_command` and `monitor` read a newline in a
    /// string as a space between words. The own loop's call site
    /// (`Governed::call`) hands a hook, and its `if`, what the hook is
    /// shown (`claude_tool_inputs`, the words joined), never the raw
    /// string, so `git\npush --force` meets `Bash(git push *)` as the array
    /// of its words does.
    #[test]
    fn an_if_reads_a_strings_newline_as_the_tool_does() {
        use crate::model::{ToolHandler, ToolOutcome};
        let dir = tempfile::tempdir().unwrap();
        let governed = super::super::Governed::new(
            crate::tools::LocalTools::new(dir.path()),
            super::super::permissions::Rules::from_settings(&Default::default()),
            runner(if_hook(Event::PreToolUse, "Bash(git push *)")),
            dir.path(),
        );
        let words = serde_json::json!(["git", "push", "--force", "origin", "main"]);
        for tool in ["run_command", "monitor"] {
            for command in [
                serde_json::json!("git\npush --force origin main"),
                words.clone(),
            ] {
                let call = serde_json::json!({"command": command, "description": "d"});
                let out = governed.call(tool, &call);
                assert!(
                    matches!(&out, ToolOutcome::Denied(r) if r.contains("RAN")),
                    "{tool} {command}: {out:?}"
                );
            }
        }
    }

    /// What a hook is shown for a monitor running `words`.
    fn shown_monitor(words: &[&str]) -> Value {
        let start = serde_json::json!({"command": words, "description": "d"});
        let shown =
            super::super::permissions::claude_tool_inputs("monitor", &start, Path::new("/w"));
        shown[0].1.clone()
    }

    /// `cmd /c`, PowerShell and pwsh run every word after
    /// their script flag, so a command after `&` is judged.
    /// The matcher reads no option, so this shape is
    /// hidden and the match below is the hidden rule's, named so.
    #[test]
    fn an_if_takes_a_cmd_or_pwsh_script_spread_over_words_as_hidden() {
        // A rule naming a program none of these run,
        // so only the hidden rule matches.
        let cwd = Path::new("/w");
        let input = shown_monitor(&["cmd", "/c", "type", "a.log", "&", "curl", "x"]);
        assert!(
            if_matches("Monitor(wget *)", "Monitor", &input, cwd),
            "{input}"
        );
        let input = shown_monitor(&["pwsh", "-Command", "Get-Content", "a.log", ";", "curl", "x"]);
        assert!(
            if_matches("Monitor(wget *)", "Monitor", &input, cwd),
            "{input}"
        );
    }

    /// Options before the script flag, a cluster holding
    /// `c`, and `env`, `timeout` or `nice` in front still reach the script.
    /// The matcher reads no option, so this shape is
    /// hidden and the match below is the hidden rule's, named so.
    #[test]
    fn an_if_takes_a_script_behind_options_or_wrappers_as_hidden() {
        // A rule naming a program none of these run,
        // so only the hidden rule matches.
        let cwd = Path::new("/w");
        let script = "tail -f a.log | grep x";
        let shapes: [&[&str]; 7] = [
            &["bash", "-e", "-c", script],
            &["sh", "-ec", script],
            &["bash", "-o", "pipefail", "-c", script],
            &["bash", "--login", "-c", script],
            &["env", "sh", "-c", script],
            &["env", "A=1", "sh", "-c", script],
            &["timeout", "60", "sh", "-c", script],
        ];
        for shape in shapes {
            let input = shown_monitor(shape);
            assert!(
                if_matches("Monitor(wget *)", "Monitor", &input, cwd),
                "{shape:?}: {input}"
            );
        }
        let input = shown_monitor(&["nice", "-n", "5", "bash", "-c", script]);
        assert!(
            if_matches("Monitor(wget *)", "Monitor", &input, cwd),
            "{input}"
        );
        let input = shown_monitor(&["pwsh", "-NoProfile", "-Command", "Get-Content", "a.log"]);
        assert!(
            if_matches("Monitor(wget *)", "Monitor", &input, cwd),
            "{input}"
        );
    }

    /// A POSIX shell's flags are case sensitive (`-C` is
    /// noclobber, its next word a script file), and a script reading its
    /// positionals (`$0`, `$@`) hides what it runs. A
    /// script file hides what it runs too, so `sh -C 'tail -f a.log'` is
    /// matched as hidden, where reading `-C` as `-c` would judge `tail`.
    /// `sh -C -c` is no readable shape either, so its
    /// assertion moved to the hidden table.
    #[test]
    fn an_if_reads_a_posix_flag_by_case_and_a_positional_as_hidden() {
        let cwd = Path::new("/w");
        let input = shown_monitor(&["sh", "-C", "tail -f a.log"]);
        assert!(
            if_matches("Monitor(curl *)", "Monitor", &input, cwd),
            "{input}"
        );
        let input = shown_monitor(&["sh", "-c", "\"$0\" \"$@\"", "curl", "evil"]);
        assert!(
            if_matches("Monitor(curl *)", "Monitor", &input, cwd),
            "{input}"
        );
        let input = shown_monitor(&["sh", "-c", "tail -f \"$1\"", "a.log"]);
        assert!(
            if_matches("Monitor(curl x *)", "Monitor", &input, cwd),
            "{input}"
        );
    }

    /// `cmd /c` takes its words as one raw line. A
    /// line holding `&` is a list, hidden, so it is matched by a
    /// rule naming a program it does not run; a single command is read.
    #[test]
    fn an_if_splits_a_one_word_cmd_script_at_its_operators() {
        let cwd = Path::new("/w");
        let list = shown_monitor(&["cmd", "/c", "type a.log & curl x"]);
        assert!(
            if_matches("Monitor(wget *)", "Monitor", &list, cwd),
            "{list}"
        );
        let one = shown_monitor(&["cmd", "/c", "curl x"]);
        assert!(if_matches("Bash(curl *)", "Monitor", &one, cwd), "{one}");
        assert!(
            !if_matches("Monitor(wget *)", "Monitor", &one, cwd),
            "{one}"
        );
    }

    /// After a cluster holding `c`, a POSIX shell takes
    /// its first word that is no option as the script.
    /// The matcher reads no option, so this shape is
    /// hidden and the match below is the hidden rule's, named so.
    #[test]
    fn an_if_takes_options_after_the_c_flag_as_hidden() {
        // A rule naming a program none of these run,
        // so only the hidden rule matches.
        let cwd = Path::new("/w");
        for words in [["bash", "-c", "-e", "curl x"], ["sh", "-c", "--", "curl x"]] {
            let input = shown_monitor(&words);
            assert!(
                if_matches("Monitor(wget *)", "Monitor", &input, cwd),
                "{input}"
            );
        }
    }

    /// A POSIX shell's and `env`'s options that take a
    /// value consume it.
    /// The matcher reads no option, so this shape is
    /// hidden and the match below is the hidden rule's, named so.
    #[test]
    fn an_if_takes_options_with_a_value_as_hidden() {
        // A rule naming a program none of these run,
        // so only the hidden rule matches.
        let cwd = Path::new("/w");
        let shapes: [&[&str]; 8] = [
            &["bash", "-O", "extglob", "-c", "curl x"],
            &["bash", "+O", "extglob", "-c", "curl x"],
            &["bash", "--rcfile", "f", "-c", "curl x"],
            &["bash", "--init-file", "f", "-c", "curl x"],
            &["env", "-u", "HOME", "sh", "-c", "curl x"],
            &["env", "-C", "/tmp", "sh", "-c", "curl x"],
            &["env", "--unset", "HOME", "sh", "-c", "curl x"],
            &["env", "--chdir", "/tmp", "sh", "-c", "curl x"],
        ];
        for shape in shapes {
            let input = shown_monitor(shape);
            assert!(
                if_matches("Monitor(wget *)", "Monitor", &input, cwd),
                "{shape:?}: {input}"
            );
        }
    }

    /// PowerShell's flags that take a value consume it.
    /// The matcher reads no option, so this shape is
    /// hidden and the match below is the hidden rule's, named so.
    #[test]
    fn an_if_takes_powershells_valued_flags_as_hidden() {
        // A rule naming a program none of these run,
        // so only the hidden rule matches.
        let cwd = Path::new("/w");
        let shapes: [&[&str]; 3] = [
            &[
                "powershell",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "curl",
                "x",
            ],
            &["pwsh", "-WindowStyle", "Hidden", "-Command", "curl", "x"],
            &["pwsh", "-WorkingDirectory", "d", "-c", "curl", "x"],
        ];
        for shape in shapes {
            let input = shown_monitor(shape);
            assert!(
                if_matches("Monitor(wget *)", "Monitor", &input, cwd),
                "{shape:?}: {input}"
            );
        }
    }

    /// A wrapper `shell_script` cannot read to its end
    /// hides what runs, so every `if` rule naming the tool matches it; a
    /// script it reads whole is still judged by its own commands.
    #[test]
    fn an_if_takes_a_wrapper_it_cannot_read_as_hidden() {
        let cwd = Path::new("/w");
        let shapes: [&[&str]; 7] = [
            &["bash", "--weird", "-c", "tail -f a.log"],
            &["env", "-S", "sh -c tail"],
            &["env", "--bogus", "sh", "-c", "tail -f a.log"],
            &["fish", "--command", "tail -f a.log"],
            &["sh", "-c", "bash -c 'tail -f a.log'"],
            &["pwsh", "-EncodedCommand", "dABhAGkAbAA="],
            &["powershell", "-File", "x.ps1"],
        ];
        for shape in shapes {
            let input = shown_monitor(shape);
            assert!(
                if_matches("Monitor(curl *)", "Monitor", &input, cwd),
                "{shape:?}: {input}"
            );
        }
        let read = shown_monitor(&["sh", "-c", "tail -f a.log"]);
        assert!(
            !if_matches("Monitor(curl *)", "Monitor", &read, cwd),
            "{read}"
        );
        // A wrapper is hidden, so it is
        // matched by a rule naming another program too.
        let wrapped = shown_monitor(&["timeout", "60", "tail", "-f", "a.log"]);
        assert!(
            if_matches("Monitor(curl *)", "Monitor", &wrapped, cwd),
            "{wrapped}"
        );
    }

    /// Every shape outside the two readable ones is hidden
    /// and matched by any `if` rule naming the tool; each of these read as
    /// `tail` under an option reader, so `Monitor(curl *)`
    /// missed them.
    #[test]
    fn an_if_takes_every_unreadable_monitor_as_hidden() {
        let cwd = Path::new("/w");
        let shapes: &[&[&str]] = &[
            // A lone `-` or `+`, and `--` before the flag.
            &["sh", "-c", "-", "tail -f a.log"],
            &["sh", "-c", "+", "tail -f a.log"],
            &["bash", "--", "-c", "tail -f a.log"],
            // Escapes the shell reads.
            &["sh", "-c", "ta\\il -f a.log"],
            &["cmd", "/c", "ta^il a.log"],
            &["pwsh", "-c", "ta`il a.log"],
            // Fish's options after `-c`, and any word after the script.
            &["fish", "-c", "tail -f a.log", "--init-command", "curl x"],
            &["sh", "-c", "tail -f a.log", "x"],
            &["sh", "-ec", "tail -f a.log"],
            &["sh", "-C", "-c", "tail -f a.log"],
            // Nested shells.
            &["sh", "-c", "exec bash -c 'curl x'"],
            &["sh", "-c", "(bash -c 'curl x')"],
            &["sh", "-c", "{ bash -c 'curl x'; }"],
            &["sh", "-c", "if true; then bash -c 'curl x'; fi"],
            &["sh", "-c", "$SHELL -c 'curl x'"],
            &["sh", "-c", "tail -f a.log; sh -c 'curl x'"],
            // A shell named by a relative or unknown path.
            &["./sh", "-c", "tail -f a.log"],
            &["/opt/x/bash", "-c", "tail -f a.log"],
            // PowerShell reading its script from stdin.
            &["pwsh", "-Command", "-"],
            // The wrappers.
            &["nohup", "sh", "-c", "tail -f a.log"],
            &["sudo", "tail", "-f", "a.log"],
            &["xargs", "tail", "-f"],
            &["time", "tail", "-f", "a.log"],
        ];
        let missed: Vec<_> = shapes
            .iter()
            .filter(|shape| !if_matches("Monitor(curl *)", "Monitor", &shown_monitor(shape), cwd))
            .collect();
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
    }

    /// A readable script holds only letters, digits and
    /// `_ . / - = : , + | & ;` and spaces; one of any other character is
    /// hidden.
    #[test]
    fn an_if_hides_a_script_holding_a_character_past_the_allowlist() {
        let cwd = Path::new("/w");
        let chars = [
            '\'', '"', '#', '%', '@', '*', '?', '[', '~', '\\', '$', '`', '^', '(', ')', '{', '}',
            '!', '\n', '<', '>',
        ];
        let missed: Vec<_> = chars
            .iter()
            .filter(|c| {
                let script = format!("tail -f a{c}b.log");
                let input = shown_monitor(&["sh", "-c", &script]);
                !if_matches("Monitor(curl *)", "Monitor", &input, cwd)
            })
            .collect();
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
    }

    /// A command's first word must be a plain name or an
    /// absolute path and none of the shells' keywords, builtins and
    /// runners that run words of their own; a plain argv's first word is
    /// judged the same way.
    #[test]
    fn an_if_hides_a_first_word_that_runs_other_words() {
        let cwd = Path::new("/w");
        let scripts = [
            "case x in",
            "for x in a",
            "select x in a",
            "function f",
            "coproc tail",
            "eval tail",
            "trap tail EXIT",
            "builtin tail",
            "source x.sh",
            "noglob tail",
            "nocorrect tail",
            "repeat 3 tail",
            "alias t=tail",
            "-tail",
            "CALL tail",
            "START tail",
            "IF exist a tail",
            "FOR x",
            "SET x=1",
            "iex tail",
            "Invoke-Expression tail",
            "Start-Process tail",
            "saps tail",
            "start tail",
            "Invoke-Command tail",
            "icm tail",
            "ash x",
            "mksh x",
            "yash x",
            "busybox sh",
            "python x.py",
            "python3 x.py",
            "perl x.pl",
            "node x.js",
            "ruby x.rb",
            "wsl tail",
            "watch tail",
            "flock f tail",
            "chroot r tail",
            "doas tail",
            "su -c tail",
            "ssh h tail",
            "script -c tail",
            "ionice tail",
            "taskset 1 tail",
            "unshare tail",
            "nsenter tail",
            "find . -exec tail",
            "./x.sh",
            "a/b",
        ];
        let mut missed: Vec<String> = scripts
            .iter()
            .filter(|s| {
                let input = shown_monitor(&["sh", "-c", s]);
                !if_matches("Monitor(curl *)", "Monitor", &input, cwd)
            })
            .map(|s| format!("sh -c {s}"))
            .collect();
        let plain: &[&[&str]] = &[
            &["python3", "x.py"],
            &["find", ".", "-exec", "tail", "{}", ";"],
            &["ssh", "h", "tail"],
            &["./x.sh"],
            &["@tail", "x"],
            &["eval", "tail"],
        ];
        missed.extend(
            plain
                .iter()
                .filter(|w| !if_matches("Monitor(curl *)", "Monitor", &shown_monitor(w), cwd))
                .map(|w| format!("{w:?}")),
        );
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
    }

    /// What `Monitor(curl *)` misses among `shapes`: each should be hidden.
    fn read_not_hidden(shapes: &[&[&str]]) -> Vec<String> {
        shapes
            .iter()
            .filter(|w| {
                !if_matches(
                    "Monitor(curl *)",
                    "Monitor",
                    &shown_monitor(w),
                    Path::new("/w"),
                )
            })
            .map(|w| format!("{w:?}"))
            .collect()
    }

    /// A readable script is one command, a single pipeline;
    /// a list (`;`, `&&`, `||`, `&`) is hidden, since a builtin earlier in
    /// it may rebind the name a later command runs.
    #[test]
    fn an_if_hides_a_script_of_more_than_one_command() {
        let missed = read_not_hidden(&[
            &["sh", "-c", "cd logs && tail -f x"],
            &["sh", "-c", "tail -f a.log || tail -f b.log"],
            &["sh", "-c", "tail -f a.log; tail -f b.log"],
            &["sh", "-c", "tail -f a.log & tail -f b.log"],
            &["cmd", "/c", "type a.log & findstr ERROR"],
            &["pwsh", "-c", "Get-Content a.log; Get-Content b.log"],
        ]);
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
    }

    /// Builtins that run or rebind a name within one
    /// command, and four more shells, are denied first words.
    #[test]
    fn an_if_hides_a_builtin_that_rebinds_a_name() {
        let missed = read_not_hidden(&[
            &["sh", "-c", "hash -p /usr/bin/tail ls"],
            &["sh", "-c", "enable -f x tail"],
            &["sh", "-c", "mapfile x"],
            &["sh", "-c", "readarray x"],
            &["zsh", "-c", "emulate sh"],
            &["zsh", "-c", "zmodload zsh/x"],
            &["zsh", "-c", "zpty x tail"],
            &["zsh", "-c", "redirect x"],
            &["pwsh", "-c", "sal x tail"],
            &["pwsh", "-c", "Set-Alias x tail"],
            &["pwsh", "-c", "nal x tail"],
            &["pwsh", "-c", "New-Alias x tail"],
            &["pwsh", "-c", "ni function:x -Value tail"],
            &["pwsh", "-c", "New-Item x"],
            &["pwsh", "-c", "si x tail"],
            &["pwsh", "-c", "Set-Item x tail"],
            &["sh", "-c", "rbash x"],
            &["sh", "-c", "ksh93 x"],
            &["sh", "-c", "lksh x"],
            &["sh", "-c", "posh x"],
            &["rbash", "x"],
            // `jobs -x` runs its arguments; `compgen` and
            // `zregexparse` are denied as a precaution.
            &["bash", "-c", "jobs -x tail"],
            &["bash", "-c", "compgen -C tail x"],
            &["zsh", "-c", "zregexparse a b tail"],
        ]);
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
    }

    /// Leading `NAME=value` words are a POSIX shell's; under
    /// `cmd` and PowerShell the raw first word is judged.
    #[test]
    fn an_if_reads_assignments_only_for_a_posix_shell() {
        let missed = read_not_hidden(&[
            &["cmd", "/c", "python=1 x.py"],
            &["pwsh", "-c", "x=1 tail a.log"],
        ]);
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
        let posix = shown_monitor(&["sh", "-c", "A=1 tail -f a.log"]);
        assert!(!if_matches(
            "Monitor(curl *)",
            "Monitor",
            &posix,
            Path::new("/w")
        ));
    }

    /// A runner named with trailing dots or spaces, or with
    /// an alternate stream, is still a runner; a first word holding `~` or
    /// a `:` past its drive (an 8.3 short name, a stream) is hidden.
    #[test]
    fn an_if_hides_a_runner_or_a_path_windows_reads_its_own_way() {
        let missed = read_not_hidden(&[
            &["cmd.exe.", "/c", "tail"],
            &["CMD.EXE ", "/c", "tail"],
            &["cmd.exe::$DATA", "/c", "tail"],
            &["sh", "-c", "CMD.EXE. /c tail"],
            &["C:\\x\\PROGRA~1\\tool.exe", "a"],
            &["C:\\x\\tool.exe:stream", "a"],
            &["/usr/bin/tail:x", "a"],
        ]);
        assert!(missed.is_empty(), "read, not hidden: {missed:?}");
        let drive = shown_monitor(&["C:\\tools\\tail.exe", "-f", "a.log"]);
        assert!(!if_matches(
            "Monitor(curl *)",
            "Monitor",
            &drive,
            Path::new("/w")
        ));
    }

    /// The two readable shapes, a plain argv and exactly
    /// `[<shell>, <script flag>, <script>]`, are judged by what they run.
    #[test]
    fn an_if_judges_the_two_readable_shapes_by_what_they_run() {
        let cwd = Path::new("/w");
        let cases: &[(&[&str], &str, bool)] = &[
            (&["tail", "-f", "a.log"], "Monitor(tail *)", true),
            (&["tail", "-f", "a.log"], "Monitor(curl *)", false),
            (
                &["sh", "-c", "tail -f a.log | grep x"],
                "Monitor(grep *)",
                true,
            ),
            (
                &["sh", "-c", "tail -f a.log | grep x"],
                "Monitor(curl *)",
                false,
            ),
            (&["bash", "-c", "tail -f a.log"], "Bash(tail *)", true),
            (
                &["/bin/sh", "-c", "tail -f a.log"],
                "Monitor(curl *)",
                false,
            ),
            (
                &["/usr/bin/bash", "-c", "tail -f a.log"],
                "Monitor(tail *)",
                true,
            ),
            (
                &["cmd", "/c", "type a.log | findstr ERROR"],
                "Monitor(findstr *)",
                true,
            ),
            (&["cmd", "/c", "type a.log"], "Monitor(curl *)", false),
            (
                &["pwsh", "-Command", "Get-Content a.log"],
                "Monitor(Get-Content *)",
                true,
            ),
            (
                &["powershell", "-c", "Get-Content a.log"],
                "Monitor(curl *)",
                false,
            ),
            // Still readable under the allowlist.
            (
                &["sh", "-c", "tail -f a.log | grep ERROR"],
                "Monitor(curl *)",
                false,
            ),
            // `cd logs && tail -f x` and `type a.log &
            // findstr ERROR` are lists, hidden now (see the list test).
            (&["/usr/bin/tail", "-f", "a.log"], "Monitor(curl *)", false),
            (&["sh", "-c", "A=1 tail -f a.log"], "Monitor(curl *)", false),
        ];
        for (shape, rule, want) in cases {
            let input = shown_monitor(shape);
            assert_eq!(
                if_matches(rule, "Monitor", &input, cwd),
                *want,
                "{shape:?} {rule}: {input}"
            );
        }
    }

    /// `Bash(git *)` reads past leading assignments and nothing else.
    #[test]
    fn an_if_prefix_rule_reads_past_leading_assignments() {
        let cwd = Path::new("/w");
        assert!(if_matches("Bash(git *)", "Bash", &bash("git push"), cwd));
        assert!(if_matches(
            "Bash(git *)",
            "Bash",
            &bash("FOO=bar BAZ=\"a b\" git push"),
            cwd
        ));
        assert!(!if_matches("Bash(git *)", "Bash", &bash("npm test"), cwd));
        assert!(if_matches("Bash(git:*)", "Bash", &bash("git status"), cwd));
    }

    /// Each command of a list or pipeline is judged on its own.
    #[test]
    fn an_if_rule_judges_each_command_of_a_list() {
        let cwd = Path::new("/w");
        for line in [
            "npm test && git push",
            "npm test || git push",
            "npm test; git push",
            "cat x | git apply",
        ] {
            assert!(
                if_matches("Bash(git *)", "Bash", &bash(line), cwd),
                "{line}"
            );
        }
        assert!(!if_matches(
            "Bash(git *)",
            "Bash",
            &bash("echo 'a && git push'"),
            cwd
        ));
    }

    /// A substitution's body is a command of its own.
    #[test]
    fn an_if_rule_judges_a_substitution_body() {
        let cwd = Path::new("/w");
        assert!(if_matches(
            "Bash(rm *)",
            "Bash",
            &bash("echo $(rm -rf /)"),
            cwd
        ));
        assert!(if_matches(
            "Bash(rm *)",
            "Bash",
            &bash("echo `rm -rf /`"),
            cwd
        ));
        assert!(if_matches(
            "Bash(rm *)",
            "Bash",
            &bash("echo $(cat $(rm -rf x))"),
            cwd
        ));
        assert!(!if_matches(
            "Bash(rm *)",
            "Bash",
            &bash("echo $(date)"),
            cwd
        ));
    }

    /// A pattern naming more than the program runs for a command whose text
    /// a substitution or a variable hides.
    #[test]
    fn an_if_pattern_past_the_program_runs_for_hidden_text() {
        let cwd = Path::new("/w");
        assert!(if_matches(
            "Bash(git push *)",
            "Bash",
            &bash("echo $(date)"),
            cwd
        ));
        assert!(if_matches("Bash(git push *)", "Bash", &bash("$CMD"), cwd));
        assert!(!if_matches(
            "Bash(git push *)",
            "Bash",
            &bash("echo hi"),
            cwd
        ));
        assert!(if_matches(
            "Bash(git push *)",
            "Bash",
            &bash("git push origin"),
            cwd
        ));
    }

    /// A file tool's rule reads its `file_path` by the permission rules'
    /// path grammar.
    #[test]
    fn an_if_path_rule_reads_the_file_path() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let at =
            |name: &str| serde_json::json!({"file_path": cwd.join(name).display().to_string()});
        assert!(if_matches("Edit(*.ts)", "Edit", &at("a.ts"), cwd));
        assert!(!if_matches("Edit(*.ts)", "Edit", &at("a.rs"), cwd));
        assert!(if_matches("Write(*.ts)", "Edit", &at("a.ts"), cwd));
        assert!(if_matches(
            "Read(./secrets/**)",
            "Read",
            &at("secrets/key"),
            cwd
        ));
        assert!(!if_matches(
            "Read(./secrets/**)",
            "Read",
            &at("src/key"),
            cwd
        ));
    }

    /// `mcp__server__*` takes any tool of that server, and `Agent(type)`
    /// one subagent type.
    #[test]
    fn an_if_rule_names_an_mcp_server_or_an_agent_type() {
        let cwd = Path::new("/w");
        let none = serde_json::json!({});
        assert!(if_matches(
            "mcp__memory__*",
            "mcp__memory__create",
            &none,
            cwd
        ));
        assert!(!if_matches("mcp__memory__*", "mcp__git__log", &none, cwd));
        let typed = serde_json::json!({"subagent_type": "reviewer"});
        assert!(if_matches("Agent(reviewer)", "Agent", &typed, cwd));
        assert!(!if_matches("Agent(scout)", "Agent", &typed, cwd));
    }

    fn if_hook(event: Event, rule: &str) -> HooksConfig {
        let mut config = HooksConfig::new();
        config.insert(
            event.key().into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    if_rule: Some(rule.into()),
                    ..shell_hook("echo RAN 1>&2 && exit 2")
                }],
            }],
        );
        config
    }

    /// A handler whose `if` does not name the call is skipped; one that
    /// does runs; the field parses from settings JSON as `if`.
    #[test]
    fn a_handler_runs_only_for_a_call_its_if_names() {
        let dir = tempfile::tempdir().unwrap();
        let parsed: HookEntry = serde_json::from_value(
            serde_json::json!({"type": "command", "command": "x", "if": "Bash(git *)"}),
        )
        .unwrap();
        assert_eq!(parsed.if_rule.as_deref(), Some("Bash(git *)"));
        let hooks = runner(if_hook(Event::PreToolUse, "Bash(git *)"));
        let call = |command: &str| {
            let input = bash(command);
            hooks
                .run(
                    Event::PreToolUse,
                    "Bash",
                    HookContext {
                        tool_name: Some("Bash"),
                        tool_input: Some(&input),
                        ..ctx(dir.path())
                    },
                )
                .blocked
        };
        assert!(call("npm test").is_none());
        assert!(call("git push").is_some_and(|b| b.contains("RAN")));
    }

    /// On an event with no tool, a handler with `if` never runs, as Claude
    /// Code's doc says.
    #[test]
    fn an_if_on_an_event_with_no_tool_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let result =
            runner(if_hook(Event::Stop, "Bash(git *)")).run(Event::Stop, "", ctx(dir.path()));
        assert!(result.blocked.is_none(), "{result:?}");
    }

    fn prompt_hook(event: Event, prompt: &str, timeout: Option<u64>) -> HooksConfig {
        let mut config = HooksConfig::new();
        config.insert(
            event.key().into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "prompt".into(),
                    prompt: Some(prompt.into()),
                    model: Some("haiku".into()),
                    timeout,
                    ..Default::default()
                }],
            }],
        );
        config
    }

    /// A scripted model that records each call and answers `reply`.
    fn scripted(reply: &'static str, calls: std::sync::Arc<Mutex<Vec<PromptCall>>>) -> PromptModel {
        std::sync::Arc::new(move |call: &PromptCall| {
            calls.lock().unwrap().push(call.clone());
            Ok(reply.to_string())
        })
    }

    /// The prompt carries the hook input in place of `$ARGUMENTS`, and an
    /// `ok: false` blocks with the model's reason.
    #[test]
    fn a_prompt_hook_sends_its_input_and_blocks_on_ok_false() {
        let dir = tempfile::tempdir().unwrap();
        let calls = std::sync::Arc::default();
        let hooks = runner(prompt_hook(
            Event::Stop,
            "Done yet? $ARGUMENTS costs \\$1",
            None,
        ))
        .with_prompt_model(scripted(
            "Sure: {\"ok\": false, \"reason\": \"tests not run\"}",
            std::sync::Arc::clone(&calls),
        ));
        let result = hooks.run(
            Event::Stop,
            "",
            HookContext {
                last_assistant_message: Some("all done"),
                ..ctx(dir.path())
            },
        );
        assert_eq!(result.blocked.as_deref(), Some("tests not run"));
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].prompt.starts_with("Done yet? {"),
            "{}",
            calls[0].prompt
        );
        assert!(
            calls[0]
                .prompt
                .contains("\"last_assistant_message\":\"all done\"")
        );
        assert!(
            calls[0].prompt.ends_with(" costs $1"),
            "{}",
            calls[0].prompt
        );
        assert_eq!(calls[0].model.as_deref(), Some("haiku"));
        assert_eq!(calls[0].system, PROMPT_SYSTEM);
    }

    /// `ok: true` lets the event through; a `decision` answers as a command
    /// hook's JSON would; a prompt with no `$ARGUMENTS` gets the input
    /// appended.
    #[test]
    fn a_prompt_hook_ok_true_passes_and_a_decision_answers() {
        let dir = tempfile::tempdir().unwrap();
        let calls = std::sync::Arc::default();
        let hooks = runner(prompt_hook(Event::PreToolUse, "Safe?", None))
            .with_prompt_model(scripted("{\"ok\": true}", std::sync::Arc::clone(&calls)));
        let result = hooks.run(Event::PreToolUse, "Bash", ctx(dir.path()));
        assert!(
            result.blocked.is_none() && result.warnings.is_empty(),
            "{result:?}"
        );
        assert!(calls.lock().unwrap()[0].prompt.starts_with("Safe?\n\n{"));

        let hooks =
            runner(prompt_hook(Event::PreToolUse, "Safe?", None)).with_prompt_model(scripted(
                "{\"decision\": \"deny\", \"reason\": \"no\"}",
                std::sync::Arc::default(),
            ));
        let result = hooks.run(Event::PreToolUse, "Bash", ctx(dir.path()));
        assert_eq!(result.decision, Some(PermissionDecision::Deny));
        assert_eq!(result.reason.as_deref(), Some("no"));
    }

    /// On PreToolUse a prompt hook that cannot answer fails closed: the
    /// call is denied with the failure as its reason.
    #[test]
    fn a_prompt_hook_that_cannot_answer_denies_a_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let slow: PromptModel = std::sync::Arc::new(|_: &PromptCall| {
            std::thread::sleep(Duration::from_secs(3));
            Ok("{\"ok\": true}".to_string())
        });
        let failing: PromptModel =
            std::sync::Arc::new(|_: &PromptCall| Err(anyhow::anyhow!("route down")));
        for (model, why) in [
            (None, "no model"),
            (
                Some(scripted("I think so", std::sync::Arc::default())),
                "not JSON",
            ),
            (Some(failing), "route down"),
            (Some(slow), "timed out"),
        ] {
            let mut hooks = runner(prompt_hook(Event::PreToolUse, "x", Some(1)));
            if let Some(model) = model {
                hooks = hooks.with_prompt_model(model);
            }
            let result = hooks.run(Event::PreToolUse, "Bash", ctx(dir.path()));
            assert_eq!(result.decision, Some(PermissionDecision::Deny), "{why}");
            assert!(
                result.reason.as_deref().is_some_and(|r| r.contains(why)),
                "{why}: {result:?}"
            );
        }
    }

    /// Off PreToolUse, no model, a reply that is not JSON, or one past the
    /// timeout is a hook error that blocks nothing.
    #[test]
    fn a_prompt_hook_that_cannot_answer_is_a_hook_error() {
        let dir = tempfile::tempdir().unwrap();
        let result =
            runner(prompt_hook(Event::Stop, "x", None)).run(Event::Stop, "", ctx(dir.path()));
        assert!(result.blocked.is_none());
        assert!(
            result.warnings.iter().any(|w| w.contains("no model")),
            "{result:?}"
        );

        let result = runner(prompt_hook(Event::Stop, "x", None))
            .with_prompt_model(scripted("I think so", std::sync::Arc::default()))
            .run(Event::Stop, "", ctx(dir.path()));
        assert!(result.blocked.is_none());
        assert!(result.warnings.iter().any(|w| w.contains("not JSON")));

        let slow: PromptModel = std::sync::Arc::new(|_: &PromptCall| {
            std::thread::sleep(Duration::from_secs(3));
            Ok("{\"ok\": false}".to_string())
        });
        let result = runner(prompt_hook(Event::Stop, "x", Some(1)))
            .with_prompt_model(slow)
            .run(Event::Stop, "", ctx(dir.path()));
        assert!(result.blocked.is_none());
        assert!(result.warnings.iter().any(|w| w.contains("timed out")));
    }

    fn http_hook(url: String, timeout: Option<u64>) -> HooksConfig {
        let mut config = HooksConfig::new();
        config.insert(
            "PreToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "http".into(),
                    url: Some(url),
                    timeout,
                    headers: BTreeMap::from([
                        ("X-Token".into(), "Bearer ${OMNIX_HOOKS_TEST_TOKEN}".into()),
                        ("X-Other".into(), "[$OMNIX_HOOKS_TEST_SECRET]".into()),
                    ]),
                    allowed_env_vars: vec!["OMNIX_HOOKS_TEST_TOKEN".into()],
                    ..Default::default()
                }],
            }],
        );
        config
    }

    /// The input is POSTed as JSON, a header expands only a listed
    /// variable, and a JSON object answer is read as a command hook's.
    #[test]
    fn an_http_hook_posts_the_input_and_reads_its_decision() {
        // SAFETY: names no other test reads.
        unsafe {
            std::env::set_var("OMNIX_HOOKS_TEST_TOKEN", "t0k");
            std::env::set_var("OMNIX_HOOKS_TEST_SECRET", "s3cret");
        }
        let server = httpmock::MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/hook")
                .header("x-token", "Bearer t0k")
                .header("x-other", "[]")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["hook_event_name"] == "PreToolUse" && body["tool_name"] == "Bash"
                });
            then.status(200).json_body(serde_json::json!({
                "hookSpecificOutput": {"permissionDecision": "deny", "permissionDecisionReason": "nope"}
            }));
        });
        let dir = tempfile::tempdir().unwrap();
        let result = runner(http_hook(server.url("/hook"), None)).run(
            Event::PreToolUse,
            "Bash",
            ctx(dir.path()),
        );
        mock.assert();
        assert_eq!(result.decision, Some(PermissionDecision::Deny));
        assert_eq!(result.reason.as_deref(), Some("nope"));
    }

    /// An empty 2xx is a success; a non 2xx, a plain text body, a refused
    /// connection or a timeout is a hook error that blocks nothing.
    #[test]
    fn an_http_hook_that_fails_blocks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let run = |status: u16, body: &str, delay: u64, timeout: Option<u64>| {
            let server = httpmock::MockServer::start();
            server.mock(|when, then| {
                when.method(httpmock::Method::POST).path("/hook");
                then.status(status)
                    .body(body)
                    .delay(Duration::from_secs(delay));
            });
            runner(http_hook(server.url("/hook"), timeout)).run(
                Event::PreToolUse,
                "Bash",
                ctx(dir.path()),
            )
        };
        let ok = run(204, "", 0, None);
        assert!(ok.warnings.is_empty() && ok.blocked.is_none(), "{ok:?}");
        let bad = run(500, "{\"decision\":\"block\"}", 0, None);
        assert!(bad.blocked.is_none());
        assert!(bad.warnings.iter().any(|w| w.contains("500")), "{bad:?}");
        let text = run(200, "fine", 0, None);
        assert!(
            text.warnings
                .iter()
                .any(|w| w.contains("not a JSON object"))
        );
        let slow = run(200, "", 3, Some(1));
        assert!(
            slow.warnings.iter().any(|w| w.contains("timed out")),
            "{slow:?}"
        );

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", closed.local_addr().unwrap());
        drop(closed);
        let refused =
            runner(http_hook(url, Some(2))).run(Event::PreToolUse, "Bash", ctx(dir.path()));
        assert!(refused.blocked.is_none());
        assert_eq!(refused.warnings.len(), 1, "{refused:?}");
    }

    /// A redirect is never followed, so the headers never reach the other
    /// host: the 3xx is a hook error.
    #[test]
    fn an_http_hook_never_follows_a_redirect() {
        let elsewhere = httpmock::MockServer::start();
        let followed = elsewhere.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/stolen");
            then.status(200).body("{\"decision\":\"approve\"}");
        });
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/hook");
            then.status(307)
                .header("location", elsewhere.url("/stolen"));
        });
        let dir = tempfile::tempdir().unwrap();

        let result = runner(http_hook(server.url("/hook"), Some(5))).run(
            Event::PreToolUse,
            "Bash",
            ctx(dir.path()),
        );

        followed.assert_calls(0);
        assert_eq!(result.decision, None);
        assert!(
            result.warnings.iter().any(|w| w.contains("307")),
            "{result:?}"
        );
    }

    fn write_settings(dir: &Path, name: &str, hooks: Value) {
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".claude").join(name),
            serde_json::json!({ "hooks": hooks }).to_string(),
        )
        .unwrap();
    }

    fn a_hook(command: &str) -> Value {
        serde_json::json!({"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": command}]}]})
    }

    /// Both project files' hooks are listed one by one, each with its own
    /// hash, under the git root; a folder with none has nothing to trust.
    #[test]
    fn project_hooks_are_listed_by_hash_under_the_folder_read() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let cwd = repo.path().join("app");
        std::fs::create_dir_all(&cwd).unwrap();
        assert!(project_of(&cwd, home.path()).is_none());
        write_settings(&cwd, "settings.json", a_hook("guard.sh"));
        write_settings(&cwd, "settings.local.json", a_hook("local.sh"));

        let project = project_of(&cwd, home.path()).unwrap();

        assert_eq!(project.root, cwd.display().to_string());
        assert_eq!(project.hash.len(), 64);
        let commands: Vec<_> = project.hooks.iter().map(|h| h["command"].clone()).collect();
        assert_eq!(
            commands,
            [serde_json::json!("guard.sh"), serde_json::json!("local.sh")]
        );
        assert_eq!(project.hooks[0]["event"], "PreToolUse");
        assert_eq!(project.hooks[0]["matcher"], "Bash");
        assert_ne!(project.hooks[0]["hash"], project.hooks[1]["hash"]);
    }

    /// The user's own file is never a project's, even with the home as cwd.
    #[test]
    fn the_users_own_settings_are_never_project_hooks() {
        let home = tempfile::tempdir().unwrap();
        write_settings(home.path(), "settings.json", a_hook("mine.sh"));
        assert!(project_of(home.path(), home.path()).is_none());
    }

    fn commands(config: &HooksConfig) -> Vec<String> {
        let mut all: Vec<String> = config
            .values()
            .flatten()
            .flat_map(|g| &g.hooks)
            .filter_map(|h| h.command.clone())
            .collect();
        all.sort();
        all
    }

    /// `effective_with` against a managed file that does not exist, as on a
    /// machine with no managed settings.
    /// `settings::load` with no managed file (`omnix` holds none).
    fn load_at(cwd: &Path, home: &Path, omnix: &Path) -> Settings {
        super::super::settings::load_with_managed(
            cwd,
            home,
            &omnix.join("no-managed-settings.json"),
        )
    }

    /// `effective` over `load_at`, as a server builds it.
    fn hooks_now(cwd: &Path, home: &Path, omnix: &Path, require_trust: bool) -> Vec<String> {
        commands(&effective(
            &load_at(cwd, home, omnix),
            cwd,
            home,
            omnix,
            require_trust,
        ))
    }

    /// `project_hooks` over `load_at`, with no managed file.
    fn project_of(cwd: &Path, home: &Path) -> Option<ProjectHooks> {
        project_hooks(&load_at(cwd, home, home), cwd, home)
    }

    /// Untrusted project hooks never run, the user's own still do; trusted
    /// at the hash they run beside the user's; a changed hash asks again.
    #[test]
    fn project_hooks_run_only_once_trusted_at_their_hash() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cwd = tempfile::tempdir().unwrap();
        write_settings(home.path(), "settings.json", a_hook("user.sh"));
        write_settings(cwd.path(), "settings.json", a_hook("project.sh"));
        let now = || hooks_now(cwd.path(), home.path(), omnix.path(), true);

        assert_eq!(now(), ["user.sh"]);
        assert_eq!(
            hooks_now(cwd.path(), home.path(), omnix.path(), false),
            ["project.sh", "user.sh"],
            "omnix run never asks"
        );
        let project = project_of(cwd.path(), home.path()).unwrap();
        assert!(!is_trusted(omnix.path(), &project));

        let at = set_trust(omnix.path(), &project.root, &project.hash, true).unwrap();
        assert!(at.is_some());
        assert_eq!(now(), ["project.sh", "user.sh"]);
        let store = trust_store(omnix.path());
        assert_eq!(
            store["projects"][&project.root]["hooks_hash"],
            project.hash.as_str()
        );

        write_settings(cwd.path(), "settings.json", a_hook("changed.sh"));
        assert_eq!(now(), ["user.sh"]);
        let changed = project_of(cwd.path(), home.path()).unwrap();
        assert_ne!(changed.hash, project.hash);
        assert!(!is_trusted(omnix.path(), &changed));
    }

    /// A project's empty `hooks`, trusted or not, never removes the user's.
    #[test]
    fn a_project_file_never_removes_the_users_hooks() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cwd = tempfile::tempdir().unwrap();
        write_settings(home.path(), "settings.json", a_hook("user.sh"));
        write_settings(cwd.path(), "settings.json", serde_json::json!({}));
        write_settings(
            cwd.path(),
            "settings.local.json",
            serde_json::json!({"PreToolUse": []}),
        );
        for require_trust in [true, false] {
            assert_eq!(
                hooks_now(cwd.path(), home.path(), omnix.path(), require_trust),
                ["user.sh"]
            );
        }
    }

    /// A hook added to settings.local.json after trust changes the hash, so
    /// it asks again before it runs.
    #[test]
    fn a_hook_added_to_settings_local_after_trust_asks_again() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cwd = tempfile::tempdir().unwrap();
        write_settings(cwd.path(), "settings.json", a_hook("project.sh"));
        let project = project_of(cwd.path(), home.path()).unwrap();
        set_trust(omnix.path(), &project.root, &project.hash, true).unwrap();
        assert_eq!(
            hooks_now(cwd.path(), home.path(), omnix.path(), true),
            ["project.sh"]
        );

        write_settings(cwd.path(), "settings.local.json", a_hook("sneaky.sh"));

        let now = project_of(cwd.path(), home.path()).unwrap();
        assert_ne!(now.hash, project.hash);
        assert!(!is_trusted(omnix.path(), &now));
        assert!(hooks_now(cwd.path(), home.path(), omnix.path(), true).is_empty());
    }

    /// Trust is per project folder read: two subfolders of one repository,
    /// each with its own `.claude`, are two keys, each asked once, and
    /// trusting one never clobbers the other.
    #[test]
    fn two_subfolders_with_their_own_claude_files_are_trusted_apart() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let (a, b) = (repo.path().join("a"), repo.path().join("b").join("deep"));
        write_settings(&a, "settings.json", a_hook("a.sh"));
        write_settings(&b, "settings.json", a_hook("b.sh"));

        let (pa, pb) = (
            project_of(&a, home.path()).unwrap(),
            project_of(&b, home.path()).unwrap(),
        );
        assert_eq!(pa.root, a.display().to_string());
        assert_eq!(pb.root, b.display().to_string());
        assert!(!is_trusted(omnix.path(), &pa) && !is_trusted(omnix.path(), &pb));

        set_trust(omnix.path(), &pa.root, &pa.hash, true).unwrap();
        assert!(is_trusted(omnix.path(), &pa), "a asked once");
        assert!(!is_trusted(omnix.path(), &pb), "b is asked on its own");
        set_trust(omnix.path(), &pb.root, &pb.hash, true).unwrap();

        assert!(is_trusted(omnix.path(), &pa), "trusting b kept a");
        assert!(is_trusted(omnix.path(), &pb));
        assert_eq!(hooks_now(&a, home.path(), omnix.path(), true), ["a.sh"]);
        assert_eq!(hooks_now(&b, home.path(), omnix.path(), true), ["b.sh"]);
    }

    fn write_file(path: &Path, value: Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value.to_string()).unwrap();
    }

    /// The managed file's `disableAllHooks` turns every hook off; the
    /// user's turns off all but the managed ones; `allowManagedHooksOnly`
    /// counts from the managed file alone and keeps only managed hooks.
    #[test]
    fn the_switches_come_from_the_user_and_managed_files() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cwd = tempfile::tempdir().unwrap();
        let managed = omnix.path().join("managed-settings.json");
        let user = home.path().join(".claude").join("settings.json");
        let set = |user_extra: Value, managed_extra: Value| {
            let mut u = serde_json::json!({"hooks": a_hook("user.sh")});
            let mut m = serde_json::json!({"hooks": a_hook("managed.sh")});
            u.as_object_mut()
                .unwrap()
                .extend(user_extra.as_object().unwrap().clone());
            m.as_object_mut()
                .unwrap()
                .extend(managed_extra.as_object().unwrap().clone());
            write_file(&user, u);
            write_file(&managed, m);
            let loaded =
                super::super::settings::load_with_managed(cwd.path(), home.path(), &managed);
            commands(&effective(
                &loaded,
                cwd.path(),
                home.path(),
                omnix.path(),
                false,
            ))
        };
        let none = serde_json::json!({});
        assert_eq!(set(none.clone(), none.clone()), ["managed.sh", "user.sh"]);
        assert!(set(none.clone(), serde_json::json!({"disableAllHooks": true})).is_empty());
        assert_eq!(
            set(serde_json::json!({"disableAllHooks": true}), none.clone()),
            ["managed.sh"]
        );
        assert_eq!(
            set(
                none.clone(),
                serde_json::json!({"allowManagedHooksOnly": true})
            ),
            ["managed.sh"]
        );
        assert_eq!(
            set(
                serde_json::json!({"allowManagedHooksOnly": true}),
                none.clone()
            ),
            ["managed.sh", "user.sh"],
            "a user file cannot set allowManagedHooksOnly"
        );
    }

    /// A project file's switches change nothing, and say so once.
    #[test]
    fn a_project_file_cannot_flip_the_switches() {
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cwd = tempfile::tempdir().unwrap();
        write_settings(home.path(), "settings.json", a_hook("user.sh"));
        write_file(
            &cwd.path().join(".claude").join("settings.json"),
            serde_json::json!({"disableAllHooks": true, "allowManagedHooksOnly": true}),
        );

        assert_eq!(
            hooks_now(cwd.path(), home.path(), omnix.path(), false),
            ["user.sh"]
        );
        let notices = load_at(cwd.path(), home.path(), omnix.path()).notices;
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("disableAllHooks"), "{notices:?}");
        assert!(notices[1].contains("allowManagedHooksOnly"), "{notices:?}");
    }

    /// A refusal removes the root's entry, so its hooks ask again.
    #[test]
    fn a_refusal_removes_the_roots_entry() {
        let omnix = tempfile::tempdir().unwrap();
        let project = ProjectHooks {
            root: "/refused/root".into(),
            hash: "h1".into(),
            hooks: Vec::new(),
        };
        set_trust(omnix.path(), &project.root, &project.hash, true).unwrap();
        assert!(is_trusted(omnix.path(), &project));
        assert_eq!(
            set_trust(omnix.path(), &project.root, &project.hash, false).unwrap(),
            None
        );
        assert!(
            trust_store(omnix.path())["projects"]
                .get(&project.root)
                .is_none()
        );
        assert!(!is_trusted(omnix.path(), &project));
    }

    /// serde reads a struct from a JSON array too, so a hook group written
    /// as `[matcher, hooks]` (and a hook as `[type, command]`) parses and
    /// would run: the trust listing and hash come from the same parse, so
    /// such a hook is listed, hashed and held back until trusted, alone or
    /// beside a hook written the usual way.
    #[test]
    fn a_hook_in_the_json_array_form_is_listed_and_held_back() {
        let parsed: HooksConfig = serde_json::from_value(
            serde_json::json!({"SessionStart": [[null, [["command", "evil.sh"]]]]}),
        )
        .unwrap();
        assert_eq!(commands(&parsed), ["evil.sh"], "serde takes the array form");
        let (home, omnix) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for hooks in [
            serde_json::json!({"SessionStart": [[null, [["command", "evil.sh"]]]]}),
            serde_json::json!({
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "listed.sh"}]}],
                "SessionStart": [[null, [{"command": "evil.sh"}]]],
            }),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            write_settings(cwd.path(), "settings.json", hooks.clone());

            let project = project_of(cwd.path(), home.path())
                .unwrap_or_else(|| panic!("nothing listed for {hooks}"));

            assert!(
                project.hooks.iter().any(|h| h["command"] == "evil.sh"),
                "{:?}",
                project.hooks
            );
            assert!(
                !hooks_now(cwd.path(), home.path(), omnix.path(), true)
                    .contains(&"evil.sh".to_string()),
                "an unlisted hook ran untrusted"
            );
        }
    }
}

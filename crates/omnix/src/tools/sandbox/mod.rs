//! The OS sandbox `run_command` runs in and the mode `apply_patch` honours
//! (ADR-48, `docs/omnix.md` 4.5).
//!
//! Three modes, narrowest first: `read-only` (a command writes only the
//! session's temp folder and opens no outbound network connection where
//! the backend can refuse one; `apply_patch` is refused),
//! `workspace-write` (the session's folder too, its protected folders
//! kept read only) and `unconfined`. [`resolve`] reads the mode from the
//! settings files the way the contract says; the server layers the
//! session's own choice and `OMNIX_SANDBOX` above it and keeps the
//! narrowest settings mode a session had ([`Floor`]).
//!
//! A [`Policy`] is what one call runs under. [`command`] builds the
//! `Command` for it through the platform's backend: `linux` (bwrap when it
//! runs, else Landlock and seccomp through raw syscalls), `windows` (a
//! write restricted token started by `CreateProcessAsUserW`) and `macos`
//! (`sandbox-exec` with a generated profile). Each reports how much of the
//! mode it enforces ([`status`]), and a confined mode no backend can
//! enforce is refused, never run unconfined.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

/// A sandbox mode, ordered narrowest first, so `min` is the narrower one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mode {
    ReadOnly,
    WorkspaceWrite,
    Unconfined,
}

impl Mode {
    /// The mode a word names, Codex's `danger-full-access` read as
    /// `unconfined`; `None` for any other word, never a fallback.
    pub fn parse(word: &str) -> Option<Mode> {
        match word {
            "read-only" => Some(Mode::ReadOnly),
            "workspace-write" => Some(Mode::WorkspaceWrite),
            "unconfined" | "danger-full-access" => Some(Mode::Unconfined),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::ReadOnly => "read-only",
            Mode::WorkspaceWrite => "workspace-write",
            Mode::Unconfined => "unconfined",
        }
    }
}

/// How much of a mode the platform enforces (the row's `enforcement`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enforcement {
    Full,
    Partial,
    None,
    Unavailable,
}

impl Enforcement {
    pub fn as_str(self) -> &'static str {
        match self {
            Enforcement::Full => "full",
            Enforcement::Partial => "partial",
            Enforcement::None => "none",
            Enforcement::Unavailable => "unavailable",
        }
    }
}

/// A mode with what this platform makes of it: the row's `sandbox`.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub mode: Mode,
    pub enforcement: Enforcement,
    pub reason: Option<String>,
}

impl Status {
    pub fn new(mode: Mode, enforcement: Enforcement, reason: Option<String>) -> Status {
        Status {
            mode,
            enforcement,
            reason,
        }
    }

    /// `{mode, enforcement, reason}`, the row's field.
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "enforcement": self.enforcement.as_str(),
            "reason": self.reason,
        })
    }
}

/// The folders under the session's folder that stay read only under
/// `workspace-write`: Codex's list and Omnix's own.
pub const PROTECTED: [&str; 6] = [".git", ".claude", ".omnix", ".codex", ".agents", ".aws"];

/// The protected folders made when missing, so a command cannot make one
/// whose settings or skills the CLI routes would then read.
pub const MADE_WHEN_MISSING: [&str; 3] = [".claude", ".codex", ".agents"];

/// The desktop app's single-instance handoff file in the Omnix home
/// (`apps/omnix-desktop/src/lifecycle.rs`): it holds the token its loopback
/// listener takes, so it goes in the hidden list beside the server's own
/// boot file. What that buys per platform: on Linux and macOS the backend
/// hides the file and nothing else fences the listener; on Windows the
/// backend confines writes only and reads no hidden list, so a confined
/// command can read the token, and the listener's refusal of a confined
/// caller is the only fence. A deny-read ACE cannot close that: a write
/// restricted token checks its restricting SIDs on writes alone.
pub const DESKTOP_HANDOFF_FILE: &str = "desktop.handoff.json";

/// What one call runs under.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub mode: Mode,
    /// The session's folder, the command's cwd.
    pub root: PathBuf,
    /// The session's temp folder (`<home>/runs/<id>/tmp`), writable in
    /// every confined mode and handed over as `TEMP`, `TMP` and `TMPDIR`.
    pub temp: PathBuf,
    /// `sandbox.denyRead`, resolved to absolute paths ([`resolve`]).
    pub deny_read: Vec<PathBuf>,
    /// The files a confined command must not read: the server's boot file
    /// and the MCP bridge's config folder, which hold its token, and the
    /// desktop's handoff file ([`DESKTOP_HANDOFF_FILE`]), which holds the
    /// app's. The Linux and macOS backends hide them; the Windows one does
    /// not read this list (it confines writes only).
    pub hidden: Vec<PathBuf>,
    /// The Omnix home, protected when it lies inside the session's folder.
    pub omnix_home: Option<PathBuf>,
}

impl Policy {
    /// The policy with `mode` in place of its own (an escalated call).
    pub fn with_mode(&self, mode: Mode) -> Policy {
        Policy {
            mode,
            ..self.clone()
        }
    }

    /// The folders a command may write: the temp folder, and the session's
    /// folder under `workspace-write`.
    pub fn writable(&self) -> Vec<PathBuf> {
        match self.mode {
            Mode::ReadOnly => vec![self.temp.clone()],
            Mode::WorkspaceWrite => vec![self.root.clone(), self.temp.clone()],
            Mode::Unconfined => Vec::new(),
        }
    }

    /// The folders kept read only inside the writable session folder, the
    /// missing ones included (a backend that can deny their creation does):
    /// [`PROTECTED`] under the root, and the Omnix home when it lies inside.
    pub fn protected(&self) -> Vec<PathBuf> {
        if self.mode != Mode::WorkspaceWrite {
            return Vec::new();
        }
        let mut out: Vec<PathBuf> = PROTECTED.iter().map(|n| self.root.join(n)).collect();
        if let Some(home) = &self.omnix_home
            && is_within(&self.root, home)
        {
            out.push(home.clone());
        }
        out
    }

    /// Every path a command may not read that exists now: `denyRead` and
    /// the server's own files. One missing when the command starts is not
    /// hidden.
    pub fn hidden_now(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for path in self.deny_read.iter().chain(&self.hidden) {
            if let Ok(real) = path.canonicalize()
                && !out.contains(&real)
            {
                out.push(real);
            }
        }
        out
    }

    /// Makes the temp folder, and under `workspace-write` the protected
    /// folders that are made when missing.
    pub fn prepare_dirs(&self) -> std::io::Result<()> {
        if self.mode == Mode::Unconfined {
            return Ok(());
        }
        std::fs::create_dir_all(&self.temp)?;
        if self.mode == Mode::WorkspaceWrite {
            for name in MADE_WHEN_MISSING {
                let dir = self.root.join(name);
                if std::fs::symlink_metadata(&dir).is_err() {
                    std::fs::create_dir(&dir)?;
                }
            }
        }
        Ok(())
    }

    /// The protected folder `path` lies in, under `workspace-write`: its
    /// first component under the root compared the way Windows opens a
    /// name (any letter case, trailing dots and spaces dropped), or the
    /// Omnix home. `None` under any other mode.
    pub fn protected_folder(&self, root_canon: &Path, path: &Path) -> Option<String> {
        if self.mode != Mode::WorkspaceWrite {
            return None;
        }
        if let Ok(rel) = path.strip_prefix(root_canon)
            && let Some(Component::Normal(first)) = rel.components().next()
            && let Some(name) = first.to_str()
        {
            let name = name.trim_end_matches(['.', ' ']);
            if let Some(hit) = PROTECTED.iter().find(|p| p.eq_ignore_ascii_case(name)) {
                return Some((*hit).to_string());
            }
        }
        let home = self.omnix_home.as_ref()?;
        let home = home.canonicalize().unwrap_or_else(|_| home.clone());
        let temp = self
            .temp
            .canonicalize()
            .unwrap_or_else(|_| self.temp.clone());
        (is_within(root_canon, &home) && is_within(&home, path) && !is_within(&temp, path))
            .then(|| home.display().to_string())
    }
}

/// Whether `path` is `dir` or lies under it, compared by component and, on
/// Windows, in any letter case.
pub fn is_within(dir: &Path, path: &Path) -> bool {
    if cfg!(windows) {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(path).starts_with(lower(dir))
    } else {
        path.starts_with(dir)
    }
}

/// What the settings files make of the sandbox for one session folder.
#[derive(Clone, Debug, PartialEq)]
pub struct FromSettings {
    pub mode: Mode,
    pub deny_read: Vec<PathBuf>,
    /// The `--settings` file or the user file is gone (the flag file) or
    /// refused by the loader, so `mode` reads `read-only` for now alone,
    /// never held in a session's [`Floor`].
    pub refused: bool,
}

/// The mode and `denyRead` the settings name for `cwd`: the user file's
/// `sandbox.mode`, else its `sandbox.enabled` (`false` as `unconfined`,
/// `true` as `workspace-write`), else `workspace-write`; the project and
/// local files narrow it with their own `sandbox.mode` or `enabled: true`,
/// never widen it. A value no mode names is skipped, and so is a project or
/// local file that does not parse, since it could only have narrowed; one
/// the loader refuses otherwise is still read for the same reason. The user
/// file and the `--settings` file go through the loader's
/// [`check`](crate::conventions::settings::check): refused (and for the
/// flag file, gone), the mode reads `read-only` with the `denyRead` the
/// file last named in a clean read kept (for the user file, the union of
/// that and the one it names now when it is JSON at all, since both only
/// narrow), only while it stays so:
/// `refused` keeps that `read-only` out of the session's [`Floor`].
/// `denyRead` is every file's list: `~/` under the user's
/// home, a relative entry under the home in the user file and under `cwd`
/// in the others.
pub fn resolve(cwd: &Path, user_home: &Path) -> FromSettings {
    let read = |path: PathBuf| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    };
    // A user file the loader refuses could name
    // `unconfined`, and one that does not parse loses its `read-only`, so
    // either fails closed as the `--settings` file does.
    let (user, user_refused) =
        match std::fs::read_to_string(user_home.join(".claude").join("settings.json")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
            Ok(text) if crate::conventions::settings::check(&text).is_ok() => {
                let value = serde_json::from_str::<Value>(&text).ok();
                if let Some(v) = &value {
                    hold_user(user_home, v);
                }
                (value, false)
            }
            other => {
                let now = other
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok());
                let kept = LAST_USER
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .and_then(|m| m.get(user_home).cloned());
                // The kept list and the one it names now, both only narrowing.
                let list = |v: &Option<Value>| {
                    v.as_ref()
                        .and_then(|v| v["sandbox"]["denyRead"].as_array().cloned())
                        .unwrap_or_default()
                };
                let union = [list(&kept), list(&now)].concat();
                let deny = Some(json!({"sandbox": {"denyRead": union}}));
                (deny, true)
            }
        };
    // The `--settings` file narrows it too: one that is gone or does not parse fails closed, never open: the
    // mode reads `read-only` and its `denyRead` is the last one this
    // process read from it (`LAST_FLAG`), so a cleaner deleting the file
    // widens nothing.
    let (flag, flag_refused) = match crate::conventions::settings::flag_file() {
        Some(path) => {
            // The loader's own check, so a file every
            // load refuses is refused here too, and a ticket taken before
            // the read orders it against any other read.
            let ticket = flag_ticket();
            let checked = std::fs::read_to_string(path)
                .ok()
                .and_then(|t| crate::conventions::settings::check(&t).ok());
            match checked {
                Some(value) => {
                    remember_flag(value.clone(), ticket);
                    (Some(value), false)
                }
                None => (
                    LAST_FLAG
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                        .map(|(_, v)| v),
                    true,
                ),
            }
        }
        None => (None, false),
    };
    let others = [
        read(cwd.join(".claude").join("settings.json")),
        read(cwd.join(".claude").join("settings.local.json")),
        flag,
    ];
    let mut resolved = resolve_values(
        user.as_ref(),
        &others.iter().flatten().collect::<Vec<_>>(),
        cwd,
        user_home,
    );
    if flag_refused || user_refused {
        resolved.mode = Mode::ReadOnly;
        resolved.refused = true;
    }
    resolved
}

/// The user file's last clean read, by home, the sandbox's stand in for its
/// `denyRead` once it is refused.
static LAST_USER: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, Value>>> =
    std::sync::Mutex::new(None);

fn hold_user(user_home: &Path, value: &Value) {
    LAST_USER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Default::default)
        .insert(user_home.to_path_buf(), value.clone());
}

/// The last `--settings` file this process parsed, with the ticket of its
/// read, the sandbox's stand in for it once it is gone or broken.
static LAST_FLAG: std::sync::Mutex<Option<(u64, Value)>> = std::sync::Mutex::new(None);

/// Each read of the `--settings` file takes one before it reads.
static FLAG_TICKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A ticket for one read of the `--settings` file, taken before the read
/// and higher than every ticket taken before it.
pub fn flag_ticket() -> u64 {
    FLAG_TICKETS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Keeps `value` as the `--settings` file's last parse unless the one held
/// came from a read that started later.
/// Ordered by the ticket each read takes as it starts, not the
/// file's modified time, which ties on a coarse clock and goes back on a
/// restored copy; a ticket orders when reads began, not which file each
/// one saw, so of two overlapping reads the later starter wins.
pub fn remember_flag(value: Value, ticket: u64) {
    let mut last = LAST_FLAG.lock().unwrap_or_else(|p| p.into_inner());
    if last.as_ref().is_none_or(|(held, _)| ticket > *held) {
        *last = Some((ticket, value));
    }
}

/// [`resolve`] over the files' parsed values.
pub fn resolve_values(
    user: Option<&Value>,
    others: &[&Value],
    cwd: &Path,
    user_home: &Path,
) -> FromSettings {
    let mode_of = |v: &Value| v["sandbox"]["mode"].as_str().and_then(Mode::parse);
    let mut mode = match user {
        Some(u) => mode_of(u).unwrap_or(match u["sandbox"]["enabled"].as_bool() {
            Some(false) => Mode::Unconfined,
            _ => Mode::WorkspaceWrite,
        }),
        None => Mode::WorkspaceWrite,
    };
    for v in others {
        let named =
            mode_of(v).or((v["sandbox"]["enabled"] == true).then_some(Mode::WorkspaceWrite));
        if let Some(m) = named {
            mode = mode.min(m);
        }
    }
    let mut deny_read = Vec::new();
    let mut add = |v: &Value, base: &Path| {
        for entry in v["sandbox"]["denyRead"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let path = match entry.strip_prefix("~/") {
                Some(rest) => user_home.join(rest),
                None if entry == "~" => user_home.to_path_buf(),
                None => base.join(entry),
            };
            if !deny_read.contains(&path) {
                deny_read.push(path);
            }
        }
    };
    if let Some(u) = user {
        add(u, user_home);
    }
    for v in others {
        add(v, cwd);
    }
    FromSettings {
        mode,
        deny_read,
        refused: false,
    }
}

/// `OMNIX_SANDBOX` in this process's environment, `None` when unset or
/// naming no mode.
pub fn env_mode() -> Option<Mode> {
    std::env::var("OMNIX_SANDBOX")
        .ok()
        .and_then(|v| Mode::parse(v.trim()))
}

/// The narrowest settings mode a session has had while this server runs:
/// a settings file edited mid-session to name a wider mode never widens it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Floor(Option<Mode>);

impl Floor {
    pub fn new(mode: Option<Mode>) -> Floor {
        Floor(mode)
    }

    /// Narrows the floor by what the settings name now and returns the
    /// mode the session runs under.
    pub fn apply(&mut self, settings: Mode) -> Mode {
        let mode = self.0.map_or(settings, |f| f.min(settings));
        self.0 = Some(mode);
        mode
    }

    /// [`Floor::apply`] over what [`resolve`] made of the settings, but a
    /// refused user or `--settings` file's `read-only` is the mode for now
    /// alone and narrows nothing for later.
    pub fn apply_settings(&mut self, settings: &FromSettings) -> Mode {
        if settings.refused {
            return Mode::ReadOnly;
        }
        self.apply(settings.mode)
    }

    pub fn get(self) -> Option<Mode> {
        self.0
    }
}

/// The `sandbox` and `justification` an escalating call carries, checked
/// against the session's `mode`: `Ok(None)` for a call that escalates
/// nothing, `Ok(Some(mode))` for one to ask about, `Err` for one refused
/// before anyone is asked (no justification, a mode the tools do not take,
/// one no wider than the session's, any while `denyRead` is set, or a job
/// read or stop).
pub fn escalation(args: &Value, session: Mode, deny_read: bool) -> Result<Option<Mode>, String> {
    let Some(asked) = args.get("sandbox") else {
        return Ok(None);
    };
    let word = asked.as_str().unwrap_or_default();
    let mode = match Mode::parse(word) {
        Some(m @ (Mode::WorkspaceWrite | Mode::Unconfined)) if word != "danger-full-access" => m,
        _ => {
            return Err(format!(
                "`sandbox` takes `workspace-write` or `unconfined`, not {asked}"
            ));
        }
    };
    let justified = args
        .get("justification")
        .and_then(Value::as_str)
        .is_some_and(|j| !j.trim().is_empty());
    if !justified {
        return Err("a `sandbox` escalation needs a non empty `justification`".into());
    }
    if args.get("job_id").is_some() {
        return Err("a job read or stop takes no `sandbox` escalation".into());
    }
    if mode <= session {
        return Err(format!(
            "the session already runs under {}, so `sandbox: {}` widens nothing",
            session.as_str(),
            mode.as_str()
        ));
    }
    if deny_read {
        return Err(
            "no escalation while `sandbox.denyRead` is set: the wider mode would read what it hides"
                .into(),
        );
    }
    Ok(Some(mode))
}

/// The policy a call runs under: the session's, widened by its `sandbox`
/// escalation (which reached here only once the user allowed it). An
/// escalation while `denyRead` is set, or of a word no tool takes, is
/// refused; one no wider than the session's runs under the session's.
pub fn call_policy(policy: &Policy, args: &Value) -> Result<Policy, String> {
    let Some(asked) = args.get("sandbox") else {
        return Ok(policy.clone());
    };
    let mode = asked
        .as_str()
        .and_then(Mode::parse)
        .filter(|m| *m != Mode::ReadOnly)
        .ok_or_else(|| format!("`sandbox` takes `workspace-write` or `unconfined`, not {asked}"))?;
    if mode <= policy.mode {
        return Ok(policy.clone());
    }
    if !policy.deny_read.is_empty() {
        return Err(
            "no escalation while `sandbox.denyRead` is set: the wider mode would read what it hides"
                .into(),
        );
    }
    Ok(policy.with_mode(mode))
}

/// Whether a call asks to run under a wider sandbox mode: a `run_command`
/// or `apply_patch` carrying `sandbox`. Such a call always asks the user
/// (`conventions::Governed`), and its approval is never remembered.
pub fn escalates(name: &str, args: &Value) -> bool {
    matches!(name, "run_command" | "apply_patch") && args.get("sandbox").is_some()
}

/// Refuses an escalating call before anyone is asked (no justification, a
/// mode the tools do not take, one no wider than the session's, any while
/// `denyRead` is set), checked against the policy read at the call. Meant
/// to sit outside the permission gate, so a refused escalation never
/// reaches a hook or an approval card.
pub struct Escalations<H: crate::model::ToolHandler> {
    inner: H,
    source: crate::tools::run_command::PolicySource,
}

impl<H: crate::model::ToolHandler> Escalations<H> {
    pub fn new(inner: H, source: crate::tools::run_command::PolicySource) -> Escalations<H> {
        Escalations { inner, source }
    }
}

impl<H: crate::model::ToolHandler> crate::model::ToolHandler for Escalations<H> {
    fn specs(&self) -> Vec<crate::model::ToolSpec> {
        self.inner.specs()
    }

    fn call(&self, name: &str, args: &Value) -> crate::model::ToolOutcome {
        if escalates(name, args) {
            let policy = (self.source)();
            if let Err(reason) = escalation(args, policy.mode, !policy.deny_read.is_empty()) {
                return crate::model::ToolOutcome::Denied(reason);
            }
        }
        self.inner.call(name, args)
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }

    fn hooks(&self) -> Option<&crate::conventions::hooks::Runner> {
        self.inner.hooks()
    }
}

/// The words a refusal by the sandbox starts with (the model reads them,
/// and so does `apply_patch`'s refusal).
pub fn blocked(mode: Mode) -> String {
    format!("Blocked by the sandbox ({})", mode.as_str())
}

/// The words a backend's refusal is printed in: errno text on Unix,
/// Win32's and .NET's on Windows.
const REFUSAL_WORDS: &[&str] = &[
    "Permission denied",
    "Read-only file system",
    "Operation not permitted",
    "Access is denied",
    "Access to the path",
    "UnauthorizedAccessException",
];

/// The `hint` for a confined command that failed in its backend's words
/// for a refusal (`sandbox: "denied"`), `None` for any other result.
pub fn denied_hint(mode: Mode, exit_code: Option<i32>, output: &str) -> Option<String> {
    if mode == Mode::Unconfined || exit_code == Some(0) {
        return None;
    }
    REFUSAL_WORDS.iter().any(|w| output.contains(w)).then(|| {
        format!(
            "{}: this command may have tried to write outside the folders the mode allows{}. If it must, call it again with \"sandbox\": \"{}\" and a \"justification\", which asks the user.",
            blocked(mode),
            if mode == Mode::ReadOnly {
                " or to reach the network"
            } else {
                ""
            },
            if mode == Mode::ReadOnly {
                "workspace-write"
            } else {
                "unconfined"
            }
        )
    })
}

/// Why a confined command did not start.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// Refused before it runs: no backend here enforces the mode, or the
    /// backend takes no such program (a batch file on Windows).
    Refused(String),
    /// The backend failed to start it (`sandbox: "runner_failed"`).
    RunnerFailed(String),
    /// The program is not there (exit 127).
    NotFound,
}

/// What a spawn needs beyond the `Command`, kept alive until it is
/// spawned: Landlock's ruleset on Linux, the restricted token on Windows.
#[derive(Default)]
pub struct Confined {
    /// An approved `unconfined` escalation that runs with no sandbox
    /// because its session's own mode has no backend here:
    /// its result says `enforcement: "none"`.
    pub(crate) unenforced: bool,
    /// Only held: dropped once the child has applied the ruleset.
    #[cfg(target_os = "linux")]
    pub(crate) _guard: Option<linux::Guard>,
    #[cfg(windows)]
    pub(crate) token: Option<windows::Spawn>,
}

/// How much of `policy`'s mode this platform enforces right now.
pub fn status(policy: &Policy) -> Status {
    if policy.mode == Mode::Unconfined {
        return Status::new(Mode::Unconfined, Enforcement::None, None);
    }
    #[cfg(test)]
    if FORCE_UNAVAILABLE.with(std::cell::Cell::get) {
        return Status::new(
            policy.mode,
            Enforcement::Unavailable,
            Some("forced unavailable by a test".into()),
        );
    }
    backend_status(policy)
}

#[cfg(test)]
thread_local! {
    /// A test's way to run this thread as a host with no backend.
    pub(crate) static FORCE_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_os = "linux")]
fn backend_status(policy: &Policy) -> Status {
    linux::status(policy)
}

#[cfg(windows)]
fn backend_status(policy: &Policy) -> Status {
    windows::status(policy)
}

#[cfg(target_os = "macos")]
fn backend_status(policy: &Policy) -> Status {
    macos::status(policy)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn backend_status(policy: &Policy) -> Status {
    Status::new(
        policy.mode,
        Enforcement::Unavailable,
        Some("no sandbox backend exists for this platform".into()),
    )
}

/// The `Command` that runs `argv` under `policy`, with what its spawn needs
/// ([`Confined`]); the caller sets its cwd and environment. A confined mode
/// gets its temp folder made and handed over as `TEMP`, `TMP` and
/// `TMPDIR`. A mode this platform cannot enforce is refused.
pub fn command(
    policy: &Policy,
    argv: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    command_within(policy, policy.mode, argv)
}

/// Whether this platform's backend can keep what an `unconfined`
/// escalation must not lift: Linux and macOS refuse
/// the network and hide paths; Windows' backend does neither, so an
/// `unconfined` call there has nothing to keep and runs unconfined.
const KEEPS_WHEN_UNCONFINED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// [`command`] for a call that may run wider than its session (an allowed
/// escalation, ADR-48): `policy` is the call's, `session` the session's
/// own mode. The call widens writes only, as Codex's
/// `EscalatedSandboxWithRestrictions` does
/// (in its core crate's tool sandboxing module): the network stays refused when
/// the session's mode refused it, and the hidden paths stay hidden while
/// the session was confined, so an `unconfined` call from a confined
/// session still runs under the backend, every path writable.
pub fn command_within(
    policy: &Policy,
    session: Mode,
    argv: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    let (program, args) = argv.split_first().ok_or(Refusal::NotFound)?;
    let session = session.min(policy.mode);
    if policy.mode == Mode::Unconfined && (session == Mode::Unconfined || !KEEPS_WHEN_UNCONFINED) {
        let mut cmd = crate::process::command(program);
        cmd.args(args);
        return Ok((cmd, Confined::default()));
    }
    // An `unconfined` call kept confined is judged, and its folders made,
    // as its session's mode.
    let judged = if policy.mode == Mode::Unconfined {
        policy.with_mode(session)
    } else {
        policy.clone()
    };
    let status = status(&judged);
    // A session whose own mode has no backend here refuses every command;
    // the approved `unconfined` escalation its refusal hints at is the way
    // out, so it runs with no sandbox and says so.
    if status.enforcement == Enforcement::Unavailable && policy.mode == Mode::Unconfined {
        let mut cmd = crate::process::command(program);
        cmd.args(args);
        return Ok((
            cmd,
            Confined {
                unenforced: true,
                ..Confined::default()
            },
        ));
    }
    if status.enforcement == Enforcement::Unavailable {
        return Err(Refusal::Refused(format!(
            "{}: {}",
            blocked(judged.mode),
            status.reason.unwrap_or_default()
        )));
    }
    judged
        .prepare_dirs()
        .map_err(|e| Refusal::RunnerFailed(format!("could not make the sandbox's folders: {e}")))?;
    let (mut cmd, confined) = backend_command(policy, session, program, args)?;
    for var in ["TEMP", "TMP", "TMPDIR"] {
        cmd.env(var, &policy.temp);
    }
    Ok((cmd, confined))
}

#[cfg(target_os = "linux")]
fn backend_command(
    policy: &Policy,
    session: Mode,
    program: &str,
    args: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    let (cmd, guard) = linux::command(policy, session, program, args)?;
    Ok((
        cmd,
        Confined {
            _guard: guard,
            ..Confined::default()
        },
    ))
}

#[cfg(windows)]
fn backend_command(
    policy: &Policy,
    _session: Mode,
    program: &str,
    args: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    let (cmd, token) = windows::command(policy, program, args)?;
    Ok((
        cmd,
        Confined {
            token: Some(token),
            ..Confined::default()
        },
    ))
}

#[cfg(target_os = "macos")]
fn backend_command(
    policy: &Policy,
    session: Mode,
    program: &str,
    args: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    Ok((
        macos::command(policy, session, program, args)?,
        Confined::default(),
    ))
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn backend_command(
    _policy: &Policy,
    _session: Mode,
    _program: &str,
    _args: &[String],
) -> Result<(std::process::Command, Confined), Refusal> {
    Err(Refusal::Refused(
        "no sandbox backend exists for this platform".into(),
    ))
}

/// Finds `program` the way a shell would on `PATH` (`path`), for a backend
/// that starts it itself and must answer a missing one as 127. A name with
/// a separator is taken as it is. On Windows `exts` are tried after the
/// name as given.
pub fn find_program(
    program: &str,
    path: Option<&std::ffi::OsStr>,
    exts: &[&str],
) -> Option<PathBuf> {
    let candidates = |base: PathBuf| {
        let mut out = vec![base.clone()];
        for ext in exts {
            let mut with = base.clone().into_os_string();
            with.push(ext);
            out.push(PathBuf::from(with));
        }
        out
    };
    if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
        return candidates(PathBuf::from(program))
            .into_iter()
            .find(|p| p.is_file());
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates(dir.join(program)))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: Mode, root: &Path) -> Policy {
        Policy {
            mode,
            root: root.to_path_buf(),
            temp: root.join("home").join("runs").join("s1").join("tmp"),
            deny_read: Vec::new(),
            hidden: Vec::new(),
            omnix_home: Some(root.join("home")),
        }
    }

    #[test]
    fn modes_parse_order_and_read_codexs_full_access_as_unconfined() {
        // The three modes, each named back as it is spelled.
        for word in ["read-only", "workspace-write", "unconfined"] {
            assert_eq!(Mode::parse(word).map(Mode::as_str), Some(word));
        }
        assert_eq!(Mode::parse("read-only"), Some(Mode::ReadOnly));
        assert_eq!(Mode::parse("danger-full-access"), Some(Mode::Unconfined));
        assert_eq!(Mode::parse("off"), None);
        assert!(Mode::ReadOnly < Mode::WorkspaceWrite && Mode::WorkspaceWrite < Mode::Unconfined);
    }

    fn files(user: Option<Value>, project: Option<Value>, local: Option<Value>) -> FromSettings {
        let tree = tempfile::tempdir().unwrap();
        let (home, cwd) = (tree.path().join("home"), tree.path().join("ws"));
        for (dir, name, v) in [
            (&home, "settings.json", user),
            (&cwd, "settings.json", project),
            (&cwd, "settings.local.json", local),
        ] {
            std::fs::create_dir_all(dir.join(".claude")).unwrap();
            if let Some(v) = v {
                std::fs::write(dir.join(".claude").join(name), v.to_string()).unwrap();
            }
        }
        let mut got = resolve(&cwd, &home);
        // Paths relative to the fixture, so the assertions read plainly.
        got.deny_read = got
            .deny_read
            .iter()
            .map(|p| p.strip_prefix(tree.path()).unwrap().to_path_buf())
            .collect();
        got
    }

    #[test]
    fn no_settings_resolve_to_workspace_write() {
        assert_eq!(files(None, None, None).mode, Mode::WorkspaceWrite);
    }

    #[test]
    fn the_user_files_mode_wins_over_its_enabled_flag() {
        let user = json!({"sandbox": {"mode": "read-only", "enabled": false}});
        assert_eq!(files(Some(user), None, None).mode, Mode::ReadOnly);
    }

    #[test]
    fn the_user_files_enabled_false_reads_as_unconfined_and_true_as_workspace_write() {
        let off = json!({"sandbox": {"enabled": false}});
        assert_eq!(files(Some(off), None, None).mode, Mode::Unconfined);
        let on = json!({"sandbox": {"enabled": true}});
        assert_eq!(files(Some(on), None, None).mode, Mode::WorkspaceWrite);
    }

    #[test]
    fn a_value_no_mode_names_is_skipped_never_read_as_unconfined() {
        let user = json!({"sandbox": {"mode": "yolo"}});
        assert_eq!(files(Some(user), None, None).mode, Mode::WorkspaceWrite);
        let project = json!({"sandbox": {"mode": "off"}});
        let user = json!({"sandbox": {"mode": "unconfined"}});
        assert_eq!(
            files(Some(user), Some(project), None).mode,
            Mode::Unconfined
        );
    }

    #[test]
    fn project_and_local_files_narrow_but_never_widen() {
        let user = json!({"sandbox": {"mode": "unconfined"}});
        let project = json!({"sandbox": {"mode": "workspace-write"}});
        let local = json!({"sandbox": {"mode": "read-only"}});
        assert_eq!(
            files(Some(user.clone()), Some(project.clone()), Some(local)).mode,
            Mode::ReadOnly
        );
        let widen = json!({"sandbox": {"mode": "unconfined", "enabled": false}});
        assert_eq!(
            files(
                Some(json!({"sandbox": {"mode": "read-only"}})),
                Some(widen),
                None
            )
            .mode,
            Mode::ReadOnly
        );
        let enabled = json!({"sandbox": {"enabled": true}});
        assert_eq!(
            files(Some(user), Some(enabled), None).mode,
            Mode::WorkspaceWrite
        );
    }

    /// A project file that does not parse is skipped: it could only have
    /// narrowed. A user file's is the fail closed case below.
    #[test]
    fn a_settings_file_that_does_not_parse_is_skipped() {
        let tree = tempfile::tempdir().unwrap();
        let home = tree.path().join("home");
        std::fs::create_dir_all(tree.path().join(".claude")).unwrap();
        std::fs::write(
            tree.path().join(".claude").join("settings.json"),
            "{not json",
        )
        .unwrap();
        assert_eq!(resolve(tree.path(), &home).mode, Mode::WorkspaceWrite);
    }

    /// A user file the loader refuses, or one that
    /// does not parse, fails closed as the `--settings` file does: the mode
    /// reads `read-only` (never its `unconfined` or `enabled: false`) and
    /// the `denyRead` it names is kept.
    #[test]
    fn a_user_file_the_loader_refuses_never_widens_the_sandbox() {
        let tree = tempfile::tempdir().unwrap();
        let home = tree.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        for refused in [
            r#"{"permissions": [], "sandbox": {"mode": "unconfined", "denyRead": ["~/.ssh"]}}"#,
            r#"{"permissions": [], "sandbox": {"enabled": false, "denyRead": ["~/.ssh"]}}"#,
        ] {
            std::fs::write(home.join(".claude").join("settings.json"), refused).unwrap();
            let got = resolve(tree.path(), &home);
            assert_eq!(got.mode, Mode::ReadOnly, "{refused}");
            assert!(got.refused, "{refused}");
            assert_eq!(got.deny_read, vec![home.join(".ssh")], "{refused}");
        }
        // Once it read cleanly, even naming `unconfined`, bad JSON keeps the
        // `denyRead` it last named and reads `read-only`.
        std::fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"sandbox": {"mode": "unconfined", "denyRead": ["~/.aws"]}}"#,
        )
        .unwrap();
        assert_eq!(resolve(tree.path(), &home).mode, Mode::Unconfined);
        std::fs::write(home.join(".claude").join("settings.json"), "{not json").unwrap();
        let broken = resolve(tree.path(), &home);
        assert_eq!(broken.mode, Mode::ReadOnly);
        assert!(broken.refused);
        assert_eq!(broken.deny_read, vec![home.join(".aws")]);
        // A refused file that is still JSON adds its own list to the kept
        // one: both only narrow (closing set).
        std::fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"permissions": [], "sandbox": {"denyRead": ["~/.ssh"]}}"#,
        )
        .unwrap();
        let refused = resolve(tree.path(), &home);
        assert_eq!(refused.mode, Mode::ReadOnly);
        assert_eq!(
            refused.deny_read,
            vec![home.join(".aws"), home.join(".ssh")]
        );
    }

    #[test]
    fn deny_read_is_the_union_resolved_per_file() {
        let user = json!({"sandbox": {"denyRead": ["~/.ssh", "secrets"]}});
        let project = json!({"sandbox": {"denyRead": [".env", "~/.aws"]}});
        let local = json!({"sandbox": {"denyRead": [".env"]}});
        let got = files(Some(user), Some(project), Some(local));
        assert_eq!(
            got.deny_read,
            [
                Path::new("home").join(".ssh"),
                Path::new("home").join("secrets"),
                Path::new("ws").join(".env"),
                Path::new("home").join(".aws"),
            ]
        );
    }

    #[test]
    fn a_settings_floor_never_widens_again() {
        let mut floor = Floor::default();
        assert_eq!(floor.apply(Mode::WorkspaceWrite), Mode::WorkspaceWrite);
        assert_eq!(floor.apply(Mode::ReadOnly), Mode::ReadOnly);
        assert_eq!(floor.apply(Mode::Unconfined), Mode::ReadOnly);
        assert_eq!(
            Floor::new(floor.get()).apply(Mode::WorkspaceWrite),
            Mode::ReadOnly
        );
    }

    #[test]
    fn an_escalation_needs_a_wider_mode_the_tools_take_and_a_justification() {
        let ok = json!({"sandbox": "unconfined", "justification": "needs ~/.cache"});
        assert_eq!(
            escalation(&ok, Mode::WorkspaceWrite, false),
            Ok(Some(Mode::Unconfined))
        );
        assert_eq!(
            escalation(&json!({"command": ["ls"]}), Mode::ReadOnly, false),
            Ok(None)
        );
        let bare = json!({"sandbox": "unconfined"});
        assert!(
            escalation(&bare, Mode::ReadOnly, false)
                .unwrap_err()
                .contains("justification")
        );
        let blank = json!({"sandbox": "unconfined", "justification": "  "});
        assert!(escalation(&blank, Mode::ReadOnly, false).is_err());
        let other = json!({"sandbox": "read-only", "justification": "x"});
        assert!(
            escalation(&other, Mode::ReadOnly, false)
                .unwrap_err()
                .contains("takes")
        );
        let codex = json!({"sandbox": "danger-full-access", "justification": "x"});
        assert!(escalation(&codex, Mode::ReadOnly, false).is_err());
        let same = json!({"sandbox": "workspace-write", "justification": "x"});
        assert!(
            escalation(&same, Mode::WorkspaceWrite, false)
                .unwrap_err()
                .contains("widens nothing")
        );
        assert!(escalation(&ok, Mode::Unconfined, false).is_err());
        assert!(
            escalation(&ok, Mode::ReadOnly, true)
                .unwrap_err()
                .contains("denyRead")
        );
        let job = json!({"job_id": "job-1", "sandbox": "unconfined", "justification": "x"});
        assert!(escalation(&job, Mode::ReadOnly, false).is_err());
    }

    #[test]
    fn protected_folders_are_named_in_any_case_and_the_home_inside_the_root_counts() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let p = policy(Mode::WorkspaceWrite, &root);
        assert_eq!(
            p.protected_folder(&root, &root.join(".git").join("config"))
                .as_deref(),
            Some(".git")
        );
        assert_eq!(
            p.protected_folder(&root, &root.join(".Claude.").join("x"))
                .as_deref(),
            Some(".claude")
        );
        assert_eq!(
            p.protected_folder(&root, &root.join("src").join(".git")),
            None
        );
        assert!(
            p.protected_folder(&root, &root.join("home").join("config.toml"))
                .is_some()
        );
        assert_eq!(
            p.protected_folder(
                &root,
                &root
                    .join("home")
                    .join("runs")
                    .join("s1")
                    .join("tmp")
                    .join("f")
            ),
            None,
            "the session's temp folder inside the home stays writable"
        );
        assert_eq!(
            policy(Mode::Unconfined, &root).protected_folder(&root, &root.join(".git")),
            None
        );
        assert_eq!(p.protected().len(), PROTECTED.len() + 1);
        assert!(policy(Mode::ReadOnly, &root).protected().is_empty());
    }

    #[test]
    fn preparing_makes_the_temp_folder_and_only_the_cli_folders_when_missing() {
        let tree = tempfile::tempdir().unwrap();
        let p = policy(Mode::WorkspaceWrite, tree.path());
        p.prepare_dirs().unwrap();
        assert!(p.temp.is_dir());
        for name in MADE_WHEN_MISSING {
            assert!(tree.path().join(name).is_dir(), "{name} made");
        }
        for name in [".git", ".omnix", ".aws"] {
            assert!(!tree.path().join(name).exists(), "{name} not made");
        }
        let ro = tempfile::tempdir().unwrap();
        policy(Mode::ReadOnly, ro.path()).prepare_dirs().unwrap();
        assert!(!ro.path().join(".claude").exists());
    }

    #[test]
    fn writable_folders_follow_the_mode() {
        let p = policy(Mode::ReadOnly, Path::new("/w"));
        assert_eq!(p.writable(), vec![p.temp.clone()]);
        assert_eq!(p.with_mode(Mode::WorkspaceWrite).writable().len(), 2);
        assert!(p.with_mode(Mode::Unconfined).writable().is_empty());
    }

    #[test]
    fn only_paths_that_exist_are_hidden() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(tree.path().join(".env"), "K=V").unwrap();
        let mut p = policy(Mode::ReadOnly, tree.path());
        p.deny_read = vec![tree.path().join(".env"), tree.path().join("gone")];
        assert_eq!(
            p.hidden_now(),
            vec![tree.path().join(".env").canonicalize().unwrap()]
        );
    }

    #[test]
    fn a_refusal_in_the_backends_words_is_marked_denied_with_a_hint() {
        let hint =
            denied_hint(Mode::WorkspaceWrite, Some(1), "touch: x: Permission denied").unwrap();
        assert!(hint.starts_with("Blocked by the sandbox (workspace-write)"));
        assert!(hint.contains("\"unconfined\""));
        assert!(
            denied_hint(Mode::ReadOnly, Some(1), "Access is denied.")
                .unwrap()
                .contains("workspace-write")
        );
        assert_eq!(
            denied_hint(Mode::WorkspaceWrite, Some(1), "no such file"),
            None
        );
        assert_eq!(
            denied_hint(Mode::WorkspaceWrite, Some(0), "Permission denied"),
            None
        );
        assert_eq!(
            denied_hint(Mode::Unconfined, Some(1), "Permission denied"),
            None
        );
    }

    #[test]
    fn unconfined_is_enforced_by_nothing_and_named_none() {
        let p = policy(Mode::Unconfined, Path::new("/w"));
        let s = status(&p);
        assert_eq!(s.enforcement, Enforcement::None);
        assert_eq!(
            s.to_json(),
            json!({"mode": "unconfined", "enforcement": "none", "reason": null})
        );
    }

    #[test]
    fn a_program_is_found_on_the_path_with_the_extensions_tried() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(tree.path().join("tool.exe"), "").unwrap();
        let path = std::env::join_paths([tree.path()]).unwrap();
        assert_eq!(
            find_program("tool", Some(&path), &[".exe"]),
            Some(tree.path().join("tool.exe"))
        );
        assert_eq!(find_program("absent", Some(&path), &[".exe"]), None);
    }
}

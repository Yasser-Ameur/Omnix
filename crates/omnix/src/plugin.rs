//! The plugin seam (`docs/omnix.md` 4.17): a
//! plugin is its own Cargo package, possibly in another repository, that
//! depends on this library alone and implements `Plugin`. `apps/omnix`
//! compiles each one in behind a default-on feature and lists it once
//! (`apps/omnix/src/plugins.rs`). The app
//! owns every side effect (HTTP, sessions, threads, files); a plugin reaches
//! them only through the `Ctx` it is handed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::model::{ToolOutcome, ToolSpec};

/// What `GET /plugins` lists for a plugin. `version` is the plugin crate's
/// own (`env!("CARGO_PKG_VERSION")` in the plugin), never the app's.
/// Built with `Manifest::new`, so a field added later breaks no plugin.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Manifest {
    /// Lowercase `[a-z0-9-]`, 1 to 32 characters, and not a reserved word
    /// (`reserved_id`): the route prefix `/plugins/<id>/`, the folder
    /// `<home>/plugins/<id>/`, the tool prefix `<id>_` (dashes as
    /// underscores) and the log kind prefix `<id>.`.
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
}

impl Manifest {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Manifest {
        Manifest {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            description: description.into(),
        }
    }
}

/// One request under `/plugins/<id>/`, already past the token and origin
/// checks. `path` is what follows the prefix, without a leading slash
/// (`greet` for `/plugins/hello/greet?name=Ada`), still percent-encoded:
/// a plugin decodes each segment itself and refuses `.`, `..` and a
/// separator before using one as a name or a file under `Ctx::dir`, since
/// `%2e%2e` and `%2f` arrive as sent. `query`'s values are decoded, its
/// keys are not. Built with `Request::new` (a plugin's own tests), so a
/// field added later breaks no plugin.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    /// A request with no query and no body; set either after.
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: BTreeMap::new(),
            body: Vec::new(),
        }
    }

    /// The body as JSON; an empty body reads as `{}`.
    pub fn json(&self) -> Result<Value, String> {
        if self.body.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&self.body).map_err(|e| format!("bad json: {e}"))
    }
}

/// A plugin's answer. Built with `new`, `json`, `error` or `not_found`, so
/// a field added later breaks no plugin.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, content_type: impl Into<String>, body: Vec<u8>) -> Response {
        Response {
            status,
            content_type: content_type.into(),
            body,
        }
    }

    pub fn json(status: u16, value: Value) -> Response {
        Response {
            status,
            content_type: "application/json".into(),
            body: value.to_string().into_bytes(),
        }
    }

    /// `{error}` with `status`, the shape every host route answers a
    /// refusal with.
    pub fn error(status: u16, message: impl Into<String>) -> Response {
        Response::json(status, json!({"error": message.into()}))
    }

    /// A bodiless 404, as every other route of `omnix serve` answers one.
    pub fn not_found() -> Response {
        Response {
            status: 404,
            content_type: String::new(),
            body: Vec::new(),
        }
    }
}

/// One file of a plugin's desktop bundle, embedded in the plugin crate
/// (`plugin_ui!`), so an out-of-tree plugin needs nothing copied into the
/// desktop app: `omnix serve` hands it out at `/plugins/<id>/ui/<path>`.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    pub path: &'static str,
    pub bytes: &'static [u8],
}

/// Embeds files under a folder of the calling crate as `&'static [Asset]`:
/// `plugin_ui!("ui", ["manifest.json", "plugin.js", "assets/icon.svg"])`.
/// The path is resolved against the plugin's own `CARGO_MANIFEST_DIR`.
#[macro_export]
macro_rules! plugin_ui {
    ($dir:literal, [$($file:literal),* $(,)?]) => {
        &[$($crate::plugin::Asset {
            path: $file,
            bytes: include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/", $dir, "/", $file)),
        }),*]
    };
}

/// The content type a bundle file is served with, by extension.
pub fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "json" => "application/json",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "txt" | "md" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// The session a plugin tool was called from, and its turn's `stop`: set
/// once that turn is stopped. The `Ctx` the call receives is gated by the
/// same `Stop` (`Ctx::with_stop`), so a call blocked in `Host::wait_idle`
/// gives up within 100 ms of the Stop and cannot act after it. Built with
/// `ToolCall::new`, so a field added later breaks no plugin.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolCall {
    pub session: String,
    pub cwd: PathBuf,
    pub stop: Stop,
}

impl ToolCall {
    pub fn new(session: impl Into<String>, cwd: impl Into<PathBuf>, stop: Stop) -> ToolCall {
        ToolCall {
            session: session.into(),
            cwd: cwd.into(),
            stop,
        }
    }
}

/// `POST /sessions`'s body fields, for `Host::create_session`. New fields
/// arrive with defaults, so build one with `..Default::default()`.
#[derive(Debug, Clone, Default)]
pub struct NewSession {
    pub capability: String,
    pub cwd: Option<String>,
    /// Opt-in tools, `run_command` the one that matters.
    pub tools: Vec<String>,
    /// An agent file's path (`.claude/agents/<name>.md`): the session runs
    /// as that agent, the file read afresh at each turn's start, under the
    /// main-thread rules (`docs/omnix.md` 4.17). A turn whose file cannot
    /// be read as an agent fails with an `error` item naming it.
    pub agent: Option<String>,
    /// A cap on the agent's tools, each entry a `tools` entry: the turn is
    /// offered the file's tools intersected with these. `None` caps
    /// nothing; refused without `agent`.
    pub tool_scope: Option<Vec<String>>,
}

/// What `Host::set_session_tools` does with the cap on an agent session's
/// tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeChange {
    /// The cap in force stays as it is.
    Keep,
    /// No cap from then on.
    Clear,
    /// This cap from then on.
    Set(Vec<String>),
}

/// `POST /sessions/{id}/turns`'s optional fields, for `Host::start_turn`,
/// with the route's own rules: `model` a candidate of the session's route,
/// `mode` a known mode (`ask` reads as `default`).
#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub model: Option<String>,
    /// The provider `model` runs on: a candidate of that
    /// provider only, never another provider offering the same id.
    pub provider: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
}

/// What `Host::wait_item` came back with.
#[derive(Debug, Clone, PartialEq)]
pub enum Wait {
    /// The first item at `index` or later that was asked for; `index` is
    /// its place in `Host::session_log`'s list, the header line being 0.
    Found {
        index: usize,
        item: Value,
    },
    /// The session is absent, or was deleted while the wait ran.
    Gone,
    TimedOut,
    /// The `Stop` of the task or turn the `Ctx` belongs to was set.
    Stopped,
}

/// `Host::wait_item`'s match among a session's log items: the first at
/// `after` or later whose kind is one of `kinds`, any kind when `kinds` is
/// empty (never the header, which has none).
pub fn find_item(items: Vec<Value>, after: usize, kinds: &[&str]) -> Option<Wait> {
    items
        .into_iter()
        .enumerate()
        .skip(after)
        .find(|(_, item)| {
            item["item"]
                .as_str()
                .is_some_and(|kind| kinds.is_empty() || kinds.contains(&kind))
        })
        .map(|(index, item)| Wait::Found { index, item })
}

/// What the app lends a plugin: its sessions, through the same checks the
/// HTTP routes run (`apps/omnix/src/plugins.rs` implements it). Every error
/// is a sentence for a person, the route's own. Writing a log item is not
/// here: only `Ctx::log` can, and only a declared kind.
pub trait Host: Send + Sync {
    /// Every session's row, the shape `GET /sessions` returns.
    fn sessions(&self) -> Vec<Value>;
    /// One session's log items (`GET /sessions/{id}`), `None` when absent.
    fn session_log(&self, id: &str) -> Option<Vec<Value>>;
    /// A new top level session, as `POST /sessions` makes one; its id.
    fn create_session(&self, new: &NewSession) -> Result<String, String>;
    fn rename_session(&self, id: &str, title: &str) -> Result<(), String>;
    /// Starts a turn as `POST /sessions/{id}/turns` does and returns at
    /// once; an error while a turn already runs, as the route's 409. The
    /// host aborts the turn when this plugin is disabled while it runs or
    /// waits on a decision, so a stopping plugin leaves none behind.
    fn start_turn(&self, id: &str, text: &str, opts: &TurnOptions) -> Result<(), String>;
    /// Blocks until the session is idle (no turn running, nothing parked)
    /// or `timeout` passes; whether it got there. False at once for a
    /// session that is absent. Through a task's `Ctx` it also gives up
    /// (false) within 100 ms of the task's `Stop` being set.
    fn wait_idle(&self, id: &str, timeout: Duration) -> bool;
    /// Deletes a session and every child agent under it, as `DELETE
    /// /sessions/{id}` without `?force=1` does: a session running a turn
    /// or waiting on a decision is refused with the route's sentence. The
    /// default refuses, so a host built before this method compiles.
    fn delete_session(&self, _id: &str) -> Result<(), String> {
        Err("this host cannot delete a session".into())
    }
    /// Stops the session's turn after its current step, as `POST
    /// /sessions/{id}/abort` does, cancelling a call parked on its approval;
    /// a session with no turn running is left as it is. The default
    /// refuses.
    fn abort_turn(&self, _id: &str) -> Result<(), String> {
        Err("this host cannot abort a turn".into())
    }
    /// Sets the session's opt-in tools (`NewSession::tools`) and, as
    /// `tool_scope` says, the cap on its agent file's tools
    /// (`NewSession::tool_scope`; `ScopeChange::Set` is refused for a
    /// session made without `agent`), from its next turn's start on: a
    /// turn already running, or parked on a decision, keeps the tools it
    /// started with. An absent or deleted session is refused. The default
    /// refuses.
    fn set_session_tools(
        &self,
        _id: &str,
        _tools: Vec<String>,
        _tool_scope: ScopeChange,
    ) -> Result<(), String> {
        Err("this host cannot change a session's tools".into())
    }
    /// Points the session at another agent file (`NewSession::agent`), or
    /// at none with `None`, from its next turn's start on: a turn already
    /// running, or parked on a decision, keeps the file it started with.
    /// For a file that moved (a renamed bot), so the session keeps its
    /// history. An absent or deleted session is refused, and so is `None`
    /// while a cap (`tool_scope`) is in force. The default refuses.
    fn set_session_agent(&self, _id: &str, _agent: Option<String>) -> Result<(), String> {
        Err("this host cannot change a session's agent".into())
    }
    /// Answers the call `tool_call_id` parked on an approval in session
    /// `id`, as `POST /sessions/{id}/decisions` does, for a session this
    /// plugin created or started a turn in through its `Host`. `remember` is never honoured: a remembered answer
    /// stays the user's, on the core card. `turn` is ignored, as the route
    /// ignores it. The `decision` item carries `origin: "plugin:<id>"`. A
    /// session the plugin does not drive, and a hooks trust request, are
    /// refused. The default refuses.
    fn decide(
        &self,
        _id: &str,
        _turn: &str,
        _tool_call_id: &str,
        _allow: bool,
        _remember: bool,
        _note: Option<&str>,
    ) -> Result<(), String> {
        Err("this host cannot decide an approval".into())
    }
    /// Blocks until the session's log holds an item at index `after` or
    /// later of one of `kinds` (`find_item`) and answers the first, `Gone`
    /// for an absent or deleted session, `TimedOut` once `timeout` passed.
    /// Through a task's or a tool call's `Ctx` it answers `Stopped` within
    /// 100 ms of that `Stop`. The default polls `session_log` every 50 ms, so
    /// a host built before this method compiles; the app's waits on the
    /// session's live items instead.
    fn wait_item(&self, id: &str, after: usize, kinds: &[&str], timeout: Duration) -> Wait {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(items) = self.session_log(id) else {
                return Wait::Gone;
            };
            if let Some(found) = find_item(items, after, kinds) {
                return found;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Wait::TimedOut;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
    /// `wait_item` that also answers `Stopped` once `stop` is set: the one
    /// call a task's or tool call's gated `Ctx` makes. The default waits in
    /// slices of at most 100 ms over `wait_item`, an inner wait that ran out
    /// early (a fake that polls once) having the rest of its slice slept out
    /// on `stop`; the app's blocks on the session's live items instead.
    fn wait_item_until(
        &self,
        id: &str,
        after: usize,
        kinds: &[&str],
        timeout: Duration,
        stop: &Stop,
    ) -> Wait {
        let deadline = Instant::now() + timeout;
        loop {
            if stop.is_set() {
                return Wait::Stopped;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let slice = left.min(Duration::from_millis(100));
            let began = Instant::now();
            match self.wait_item(id, after, kinds, slice) {
                Wait::TimedOut => {}
                other => return other,
            }
            if left.is_zero() {
                return Wait::TimedOut;
            }
            let rest = slice.saturating_sub(began.elapsed());
            if !rest.is_zero() {
                stop.wait(rest);
            }
        }
    }
}

/// Appends one item to a session's log and broadcasts it live: the app's,
/// held privately by `Ctx`, so no public path writes an undeclared kind.
pub type Appender = Arc<dyn Fn(&str, &str, Value) -> Result<(), String> + Send + Sync>;

/// A plugin's handle on the app, given to every call the host makes into
/// it: its own folder, its settings, its log kinds and the `Host`. A task's
/// copy (`with_stop`) goes quiet once its `Stop` is set: its log writes,
/// session creations, renames and turns are refused and `wait_idle` gives
/// up, so a task that ignores the stop still cannot act after a disable.
#[derive(Clone)]
pub struct Ctx {
    id: String,
    dir: PathBuf,
    defaults: Value,
    kinds: Vec<String>,
    host: Arc<dyn Host>,
    append: Appender,
    stop: Option<Stop>,
}

impl Ctx {
    pub fn new(
        id: &str,
        dir: PathBuf,
        defaults: Value,
        kinds: Vec<String>,
        host: Arc<dyn Host>,
        append: Appender,
    ) -> Ctx {
        Ctx {
            id: id.to_string(),
            dir,
            defaults,
            kinds,
            host,
            append,
            stop: None,
        }
    }

    /// This context for one run of the plugin's tasks, bound to `stop`.
    pub fn with_stop(&self, stop: Stop) -> Ctx {
        Ctx {
            host: Arc::new(Gated {
                inner: self.host.clone(),
                stop: stop.clone(),
            }),
            stop: Some(stop),
            ..self.clone()
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// `<home>/plugins/<id>/`, created before the plugin first runs.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn host(&self) -> &dyn Host {
        self.host.as_ref()
    }

    /// The plugin's defaults with the stored `settings.json` keys over them.
    pub fn settings(&self) -> Value {
        merged_settings(&self.defaults, &self.dir)
    }

    /// Writes one item of a kind this plugin declared (`Plugin::log_kinds`)
    /// into `session`'s log; any other kind is refused, so a plugin never
    /// writes a `tool.result` or another plugin's item.
    pub fn log(&self, session: &str, kind: &str, data: Value) -> Result<(), String> {
        if !self.kinds.iter().any(|k| k == kind) {
            return Err(format!(
                "`{kind}` is not a log kind the {} plugin declared",
                self.id
            ));
        }
        if self.stop.as_ref().is_some_and(Stop::is_set) {
            return Err(format!("the {} plugin was stopped", self.id));
        }
        (self.append)(session, kind, data)
    }
}

/// `Host` as a task sees it: every act refused once the task's `Stop` is
/// set, and `wait_idle` and `wait_item` cut short by it.
struct Gated {
    inner: Arc<dyn Host>,
    stop: Stop,
}

impl Gated {
    fn live(&self) -> Result<(), String> {
        if self.stop.is_set() {
            Err("the plugin was stopped".into())
        } else {
            Ok(())
        }
    }
}

impl Host for Gated {
    fn sessions(&self) -> Vec<Value> {
        self.inner.sessions()
    }

    fn session_log(&self, id: &str) -> Option<Vec<Value>> {
        self.inner.session_log(id)
    }

    fn create_session(&self, new: &NewSession) -> Result<String, String> {
        self.live()?;
        self.inner.create_session(new)
    }

    fn rename_session(&self, id: &str, title: &str) -> Result<(), String> {
        self.live()?;
        self.inner.rename_session(id, title)
    }

    fn start_turn(&self, id: &str, text: &str, opts: &TurnOptions) -> Result<(), String> {
        self.live()?;
        self.inner.start_turn(id, text, opts)
    }

    fn delete_session(&self, id: &str) -> Result<(), String> {
        self.live()?;
        self.inner.delete_session(id)
    }

    fn abort_turn(&self, id: &str) -> Result<(), String> {
        self.live()?;
        self.inner.abort_turn(id)
    }

    fn set_session_tools(
        &self,
        id: &str,
        tools: Vec<String>,
        tool_scope: ScopeChange,
    ) -> Result<(), String> {
        self.live()?;
        self.inner.set_session_tools(id, tools, tool_scope)
    }

    fn set_session_agent(&self, id: &str, agent: Option<String>) -> Result<(), String> {
        self.live()?;
        self.inner.set_session_agent(id, agent)
    }

    fn decide(
        &self,
        id: &str,
        turn: &str,
        tool_call_id: &str,
        allow: bool,
        remember: bool,
        note: Option<&str>,
    ) -> Result<(), String> {
        self.live()?;
        self.inner
            .decide(id, turn, tool_call_id, allow, remember, note)
    }

    /// One inner wait, ended by this `Ctx`'s `Stop`.
    fn wait_item(&self, id: &str, after: usize, kinds: &[&str], timeout: Duration) -> Wait {
        self.inner
            .wait_item_until(id, after, kinds, timeout, &self.stop)
    }

    /// Waits in slices so a set `Stop` ends it within one. An inner false
    /// that comes before its slice ran out is either a session that is gone
    /// (false at once, as the app's host answers) or a host that breaks the
    /// trait's promise to block, such as a plugin's own test fake, whose
    /// slice is then slept out on the `Stop` so nothing spins.
    fn wait_idle(&self, id: &str, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if self.stop.is_set() {
                return false;
            }
            let slice = left.min(Duration::from_millis(100));
            let began = std::time::Instant::now();
            if self.inner.wait_idle(id, slice) {
                return true;
            }
            if left.is_zero() {
                return false;
            }
            let rest = slice.saturating_sub(began.elapsed());
            if !rest.is_zero() {
                if self.inner.session_log(id).is_none() {
                    return false;
                }
                self.stop.wait(rest);
            }
        }
    }
}

/// `settings.json`'s name under a plugin's folder.
pub const SETTINGS_FILE: &str = "settings.json";

/// `defaults`' keys, then the stored object's keys over them; a missing or
/// unreadable file reads as nothing stored.
pub fn merged_settings(defaults: &Value, dir: &Path) -> Value {
    let stored = std::fs::read_to_string(dir.join(SETTINGS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    merge_settings(defaults, stored.unwrap_or_default())
}

/// `defaults`' keys with `stored`'s over them; anything but an object on
/// either side reads as none.
pub fn merge_settings(defaults: &Value, stored: Value) -> Value {
    let mut out = match defaults {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if let Value::Object(stored) = stored {
        out.extend(stored);
    }
    Value::Object(out)
}

/// Set once when the host stops a plugin's tasks (a disable, or the
/// server shutting down), or when the turn that called a plugin tool is
/// stopped. A task sleeps on `wait` so it wakes the moment the stop lands
/// instead of at its next tick.
#[derive(Clone, Default)]
pub struct Stop {
    state: Arc<(Mutex<bool>, Condvar)>,
    /// A flag set elsewhere, a turn's own abort flag, that reads as set too.
    linked: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stop").field("set", &self.is_set()).finish()
    }
}

impl Stop {
    pub fn new() -> Stop {
        Stop::default()
    }

    /// A stop that also reads as set once `flag` is; its `wait` checks the
    /// flag every 100 ms, since nothing signals it.
    pub fn linked(flag: Arc<AtomicBool>) -> Stop {
        Stop {
            linked: Some(flag),
            ..Stop::default()
        }
    }

    pub fn set(&self) {
        *self.state.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.state.1.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *self.state.0.lock().unwrap_or_else(|p| p.into_inner())
            || self
                .linked
                .as_ref()
                .is_some_and(|f| f.load(Ordering::SeqCst))
    }

    /// Sleeps up to `dur`; true when the stop was set (at once if it
    /// already was), false when the time ran out.
    pub fn wait(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let slice = match self.linked {
                Some(_) => left.min(Duration::from_millis(100)),
                None => left,
            };
            let guard = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
            let (guard, _) = self
                .state
                .1
                .wait_timeout_while(guard, slice, |stopped| !*stopped)
                .unwrap_or_else(|p| p.into_inner());
            drop(guard);
            if self.is_set() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }
}

/// One background task: the host runs it on its own thread and waits for
/// it to return after setting `Stop`.
pub type Task = Box<dyn FnOnce(Ctx, Stop) + Send>;

/// A plugin. Every method but `manifest` has a default, so a plugin
/// implements only the capabilities it has. The host calls these from any
/// thread, a request's or a turn's, never from an async worker, so a call
/// may block.
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> Manifest;

    /// The log item kinds this plugin writes, each `<id>.<name>` with
    /// `<name>` dot-separated words of `[a-z0-9_-]`; any other kind is
    /// dropped at boot. A client renders them with the plugin's UI, or a
    /// generic fallback.
    fn log_kinds(&self) -> Vec<String> {
        Vec::new()
    }

    /// Any request to `/plugins/<id>/<path>` other than the host's own
    /// `ui/`, `settings`, `enable` and `disable`.
    fn handle(&self, _ctx: &Ctx, _req: &Request) -> Response {
        Response::not_found()
    }

    /// Tools for the model, each named `<id>_<name>` in `[a-zA-Z0-9_-]`,
    /// at most 52 characters (64 once `mcp__omnix__` is added), with a
    /// `schema` of `type: object`; any other tool is dropped at boot, since
    /// a provider would refuse every turn it was offered on. Offered on the
    /// own loop behind the ordinary permission gate, and through `omnix
    /// mcp` on the `claude_code` route.
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    /// Runs one of `tools`. It may block, on I/O or on `Host::wait_idle`:
    /// the own loop calls it on the turn's thread, and the `claude_code`
    /// route's `POST /sessions/{id}/tool` on a blocking thread of its own.
    fn call_tool(&self, _ctx: &Ctx, _call: &ToolCall, name: &str, _args: &Value) -> ToolOutcome {
        ToolOutcome::Denied(format!("unknown tool `{name}`"))
    }

    /// The settings object before anything is stored.
    fn default_settings(&self) -> Value {
        json!({})
    }

    /// Checks a settings object (the defaults with the posted keys over
    /// them) before the host stores it; the error is the 400's sentence.
    fn check_settings(&self, _settings: &Value) -> Result<(), String> {
        Ok(())
    }

    /// Background tasks, started when the plugin is enabled (at boot too)
    /// and stopped when it is disabled or the server exits.
    fn tasks(&self) -> Vec<Task> {
        Vec::new()
    }

    /// The desktop bundle, `plugin_ui!(...)`: `manifest.json` plus the
    /// script, style and assets it names. Empty for no UI.
    fn ui(&self) -> &'static [Asset] {
        &[]
    }
}

/// Whether `id` is a valid plugin id (`Manifest::id`).
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The prefix every tool of plugin `id` carries: `my-bot` gives `my_bot_`.
pub fn tool_prefix(id: &str) -> String {
    format!("{}_", id.replace('-', "_"))
}

/// Words no plugin id may be, nor start with before a dash, since the id's
/// prefixes would then reach core names. The log's own kind families
/// first (a plugin `tool` could declare `tool.result`, which the model
/// reads), then the first word of every built-in tool, own loop and `omnix
/// mcp` alike (a plugin `read` could declare `read_file`; `browser-take`
/// could declare `browser_take_screenshot`). Last `sessions`, the
/// desktop sidebar's own tab, whose stored choice a plugin of that id would
/// share.
pub const RESERVED_IDS: &[&str] = &[
    // Log kinds (`docs/omnix.md` 4.10).
    "agent",
    "approval",
    "assistant",
    "checkpoint",
    "compaction",
    "context",
    "decision",
    "error",
    "fork",
    "reasoning",
    "reminder",
    "route",
    "session",
    "text",
    "tool",
    "turn",
    "usage",
    "user",
    // Built-in tools: read_file, list_dir, grep_files, apply_patch,
    // run_command, spawn_agent, recall, remember, skills_list, skill_view,
    // computer, browser_* and the bridge's approve, with `image` held for
    // the planned image tools (`docs/omnix.md` section 6). Then `mcp`: a plugin `mcp` could declare
    // `mcp__github__delete_repo`, which a user's rule or hook for that MCP
    // server would match.
    "apply",
    "approve",
    "browser",
    "computer",
    "grep",
    "image",
    "list",
    "mcp",
    "read",
    "recall",
    "remember",
    "run",
    "skill",
    "skills",
    "spawn",
    // The desktop sidebar's own Sessions tab.
    "sessions",
];

/// Whether `id` is a reserved word or starts with one before a dash.
pub fn reserved_id(id: &str) -> bool {
    RESERVED_IDS.iter().any(|word| {
        id == *word
            || id
                .strip_prefix(word)
                .is_some_and(|rest| rest.starts_with('-'))
    })
}

/// The plugin a log kind would belong to: its head before the first `.`,
/// when that is a valid, unreserved id. `None` for every core kind, dotted
/// (`tool.result`) or not (`usage`, `end`).
pub fn kind_owner(kind: &str) -> Option<&str> {
    let (head, _) = kind.split_once('.')?;
    (valid_id(head) && !reserved_id(head)).then_some(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_wakes_a_waiting_task_at_once() {
        let stop = Stop::new();
        let waiter = {
            let stop = stop.clone();
            std::thread::spawn(move || stop.wait(Duration::from_secs(30)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        stop.set();
        assert!(waiter.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            stop.wait(Duration::from_secs(30)),
            "a set stop never sleeps"
        );
        assert!(!Stop::new().wait(Duration::from_millis(10)));
    }

    #[test]
    fn a_linked_stop_reads_its_flag_and_wakes_a_wait() {
        let flag = Arc::new(AtomicBool::new(false));
        let stop = Stop::linked(flag.clone());
        assert!(!stop.is_set());
        assert!(!stop.wait(Duration::from_millis(10)));
        let waiter = {
            let stop = stop.clone();
            std::thread::spawn(move || stop.wait(Duration::from_secs(30)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        flag.store(true, Ordering::SeqCst);
        assert!(waiter.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(stop.is_set());
    }

    /// A tool call's `Ctx` is gated by its turn's flag: a `wait_idle` on a
    /// session that never goes idle ends soon after the user's Stop.
    #[test]
    fn a_turn_stop_ends_a_tool_calls_wait_idle() {
        let flag = Arc::new(AtomicBool::new(false));
        let ctx = Ctx::new(
            "hello",
            PathBuf::from("."),
            json!({}),
            Vec::new(),
            Arc::new(Busy),
            Arc::new(|_: &str, _: &str, _| Ok(())),
        )
        .with_stop(Stop::linked(flag.clone()));
        let waiter = {
            let ctx = ctx.clone();
            std::thread::spawn(move || ctx.host().wait_idle("s", Duration::from_secs(600)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        flag.store(true, Ordering::SeqCst);
        assert!(!waiter.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            ctx.host()
                .start_turn("s", "hi", &TurnOptions::default())
                .is_err()
        );
    }

    /// A host whose sessions never go idle and whose acts all succeed.
    struct Busy;

    impl Host for Busy {
        fn sessions(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_log(&self, _: &str) -> Option<Vec<Value>> {
            Some(Vec::new())
        }
        fn create_session(&self, _: &NewSession) -> Result<String, String> {
            Ok("s".into())
        }
        fn rename_session(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn start_turn(&self, _: &str, _: &str, _: &TurnOptions) -> Result<(), String> {
            Ok(())
        }
        fn wait_idle(&self, _: &str, timeout: Duration) -> bool {
            std::thread::sleep(timeout);
            false
        }
        fn abort_turn(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_session(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn decide(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
            _: bool,
            _: Option<&str>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_stopped_task_ctx_is_refused_and_its_wait_ends_at_once() {
        let ctx = Ctx::new(
            "hello",
            PathBuf::from("."),
            json!({}),
            vec!["hello.x".into()],
            Arc::new(Busy),
            Arc::new(|_: &str, _: &str, _| Ok(())),
        );
        let stop = Stop::new();
        let task = ctx.with_stop(stop.clone());
        assert!(task.log("s", "hello.x", json!({})).is_ok());
        assert!(
            task.host()
                .start_turn("s", "hi", &TurnOptions::default())
                .is_ok()
        );
        assert_eq!(task.host().abort_turn("s"), Ok(()));
        assert_eq!(task.host().delete_session("s"), Ok(()));
        assert_eq!(task.host().decide("s", "", "c", true, false, None), Ok(()));

        let waiter = {
            let task = task.clone();
            std::thread::spawn(move || task.host().wait_idle("s", Duration::from_secs(600)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        stop.set();
        assert!(!waiter.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));

        assert!(task.log("s", "hello.x", json!({})).is_err());
        assert!(
            task.host()
                .start_turn("s", "hi", &TurnOptions::default())
                .is_err()
        );
        assert!(task.host().create_session(&NewSession::default()).is_err());
        assert!(task.host().rename_session("s", "t").is_err());
        assert_eq!(
            task.host().abort_turn("s"),
            Err("the plugin was stopped".into())
        );
        assert_eq!(
            task.host().delete_session("s"),
            Err("the plugin was stopped".into())
        );
        assert_eq!(
            task.host()
                .set_session_tools("s", Vec::new(), ScopeChange::Keep),
            Err("the plugin was stopped".into())
        );
        assert_eq!(
            task.host().set_session_agent("s", Some("a.md".into())),
            Err("the plugin was stopped".into())
        );
        assert_eq!(
            task.host().decide("s", "", "c", false, false, Some("no")),
            Err("the plugin was stopped".into())
        );
        assert!(
            ctx.log("s", "hello.x", json!({})).is_ok(),
            "the plugin's own ctx stays live"
        );
    }

    /// A host whose `wait_idle` answers false at once, as the app's does
    /// for a session that is absent or deleted, counting its calls.
    struct AtOnce {
        exists: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Host for AtOnce {
        fn sessions(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_log(&self, _: &str) -> Option<Vec<Value>> {
            self.exists.then(Vec::new)
        }
        fn create_session(&self, _: &NewSession) -> Result<String, String> {
            Err("none".into())
        }
        fn rename_session(&self, _: &str, _: &str) -> Result<(), String> {
            Err("none".into())
        }
        fn start_turn(&self, _: &str, _: &str, _: &TurnOptions) -> Result<(), String> {
            Err("none".into())
        }
        fn wait_idle(&self, _: &str, _: Duration) -> bool {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }
    }

    /// A deleted session ends a task's wait at once, and a host that never
    /// blocks is polled once a slice, not spun on for the whole timeout.
    #[test]
    fn a_task_wait_on_a_host_that_answers_at_once_never_spins() {
        for exists in [false, true] {
            let host = Arc::new(AtOnce {
                exists,
                calls: Default::default(),
            });
            let ctx = Ctx::new(
                "hello",
                PathBuf::from("."),
                json!({}),
                Vec::new(),
                host.clone(),
                Arc::new(|_: &str, _: &str, _| Ok(())),
            );
            let task = ctx.with_stop(Stop::new());
            let started = std::time::Instant::now();
            assert!(!task.host().wait_idle("s", Duration::from_millis(500)));
            let calls = host.calls.load(std::sync::atomic::Ordering::SeqCst);
            if exists {
                assert!(started.elapsed() >= Duration::from_millis(400));
                assert!(calls <= 10, "{calls} calls in 500 ms");
            } else {
                assert!(started.elapsed() < Duration::from_millis(100));
                assert_eq!(calls, 1);
            }
        }
    }

    /// The default `wait_item` finds a stored item and times out on a
    /// missing one; through a task's `Ctx` the same wait ends `Stopped`
    /// soon after the `Stop`, and a deleted session is `Gone`.
    #[test]
    fn a_wait_item_finds_times_out_and_stops_with_its_task() {
        for exists in [true, false] {
            let host = Arc::new(Logged { exists });
            let ctx = Ctx::new(
                "hello",
                PathBuf::from("."),
                json!({}),
                Vec::new(),
                host.clone(),
                Arc::new(|_: &str, _: &str, _| Ok(())),
            );
            let long = Duration::from_secs(600);
            if !exists {
                assert_eq!(host.wait_item("s", 0, &[], long), Wait::Gone);
                assert_eq!(ctx.host().wait_item("s", 0, &[], long), Wait::Gone);
                continue;
            }
            assert_eq!(
                host.wait_item("s", 1, &["user"], long),
                Wait::Found {
                    index: 2,
                    item: json!({"item": "user", "data": {}})
                }
            );
            assert_eq!(
                host.wait_item("s", 3, &["user"], Duration::from_millis(120)),
                Wait::TimedOut
            );
            let stop = Stop::new();
            let task = ctx.with_stop(stop.clone());
            let waiter = std::thread::spawn(move || task.host().wait_item("s", 3, &[], long));
            std::thread::sleep(Duration::from_millis(50));
            let started = Instant::now();
            stop.set();
            assert_eq!(waiter.join().unwrap(), Wait::Stopped);
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    /// A host whose one session holds a header, a `session` item and a
    /// `user` item, or none at all.
    struct Logged {
        exists: bool,
    }

    impl Host for Logged {
        fn sessions(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_log(&self, _: &str) -> Option<Vec<Value>> {
            self.exists.then(|| {
                vec![
                    json!({"v": 1}),
                    json!({"item": "session", "data": {}}),
                    json!({"item": "user", "data": {}}),
                ]
            })
        }
        fn create_session(&self, _: &NewSession) -> Result<String, String> {
            Err("none".into())
        }
        fn rename_session(&self, _: &str, _: &str) -> Result<(), String> {
            Err("none".into())
        }
        fn start_turn(&self, _: &str, _: &str, _: &TurnOptions) -> Result<(), String> {
            Err("none".into())
        }
        fn wait_idle(&self, _: &str, _: Duration) -> bool {
            false
        }
    }

    #[test]
    fn ids_and_prefixes() {
        assert!(valid_id("hello"));
        assert!(valid_id("omnix-bots"));
        assert!(!valid_id(""));
        assert!(!valid_id("Hello"));
        assert!(!valid_id("a/b"));
        assert!(!valid_id(".."));
        assert!(!valid_id(&"a".repeat(33)));
        assert_eq!(tool_prefix("omnix-bots"), "omnix_bots_");
    }

    #[test]
    fn core_words_are_reserved_as_ids_and_as_their_dashed_heads() {
        for id in [
            "tool",
            "turn",
            "read",
            "spawn",
            "browser-take",
            "image-x",
            "mcp",
            "sessions",
        ] {
            assert!(reserved_id(id), "{id}");
        }
        for id in ["hello", "omnix-bots", "reader", "tools", "my-tool"] {
            assert!(!reserved_id(id), "{id}");
        }
    }

    #[test]
    fn only_a_dotted_kind_under_a_plugin_id_is_a_plugins() {
        assert_eq!(kind_owner("omnix-bots.dm"), Some("omnix-bots"));
        for core in [
            "end",
            "usage",
            "tool.result",
            "turn.done",
            "checkpoint.files",
            "tool-x.y",
            "Bots.x",
            ".x",
        ] {
            assert_eq!(kind_owner(core), None, "{core}");
        }
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(content_type("manifest.json"), "application/json");
        assert!(content_type("plugin.js").starts_with("text/javascript"));
        assert!(content_type("a/b.CSS").starts_with("text/css"));
        assert_eq!(content_type("assets/icon.svg"), "image/svg+xml");
        assert_eq!(content_type("blob"), "application/octet-stream");
    }

    #[test]
    fn stored_settings_win_over_defaults_and_a_bad_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let defaults = json!({"greeting": "Hello", "loud": false});
        assert_eq!(merged_settings(&defaults, dir.path()), defaults);
        std::fs::write(dir.path().join(SETTINGS_FILE), r#"{"greeting": "Hi"}"#).unwrap();
        assert_eq!(
            merged_settings(&defaults, dir.path()),
            json!({"greeting": "Hi", "loud": false})
        );
        std::fs::write(dir.path().join(SETTINGS_FILE), "not json").unwrap();
        assert_eq!(merged_settings(&defaults, dir.path()), defaults);
    }
}

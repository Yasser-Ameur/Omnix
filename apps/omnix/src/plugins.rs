//! The plugin host (`docs/omnix.md` 4.17):
//! the one list of compiled-in plugins, the one the binary hands
//! `run_with_plugins`, and everything `omnix serve` does with them. A
//! plugin's routes under `/plugins/<id>/`, its embedded desktop bundle, its
//! settings under `<home>/plugins/<id>/`, its tools on every new turn (own
//! loop and `omnix mcp` alike), its log items and its background tasks all
//! go through here, and all of them stop answering the moment it is
//! disabled. `serve.rs`, `turn.rs` and `mcp.rs` each call in at one place.
//!
//! Plugin code may come from another repository, so every call into it is
//! fenced: a panic in it is caught here and never takes a turn, a lock or
//! the server down with it.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use omnix::log;
use omnix::model::{ToolHandler, ToolOutcome, ToolSpec};
use omnix::plugin::{
    self, Appender, Ctx, Host, Manifest, NewSession, Plugin, Request, Response, ScopeChange, Stop,
    Task, ToolCall, TurnOptions, Wait,
};
use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::serve::ServeState;
use crate::session::{LogEvent, Sessions};

/// The plugins the binary handed `run_with_plugins`, set once before any
/// command runs.
static COMPILED: OnceLock<Vec<Arc<dyn Plugin>>> = OnceLock::new();

/// Records the binary's plugins; `lib.rs`'s `run_with_plugins` calls it
/// first, once per process.
pub fn install(plugins: Vec<Arc<dyn Plugin>>) {
    let _ = COMPILED.set(plugins);
}

/// Every plugin this binary carries, in the order `GET /plugins` lists
/// them: the list its `main` passed, none when nothing was installed.
fn compiled() -> Vec<Arc<dyn Plugin>> {
    COMPILED.get().cloned().unwrap_or_default()
}

/// `<home>/plugins/state.json`: `{"disabled": [ids]}`. A plugin is enabled
/// unless listed, so a newly compiled-in one starts on.
const STATE_FILE: &str = "state.json";
/// How long a disable or the shutdown waits for a plugin's tasks to return.
const STOP_WAIT: Duration = Duration::from_secs(10);

pub struct Registry {
    home: PathBuf,
    entries: Vec<Entry>,
    /// Set by `shutdown`: no task starts after it.
    closed: AtomicBool,
    /// Held across a toggle's save and its flip, so `state.json` and the
    /// flags never disagree.
    saving: Mutex<()>,
    /// How long a disable waits for the tasks it stopped; `STOP_WAIT`
    /// outside tests.
    stop_wait: Duration,
    /// The server's sessions, whose turn abort flags a plugin tool call
    /// sees as its `ToolCall::stop`; `None` in a unit test without them.
    sessions: Option<Sessions>,
    /// The server, for `POST /plugins/{id}/decide`; `None` in a unit test
    /// without one, where that route is a 404.
    state: Option<Arc<ServeState>>,
}

struct Entry {
    plugin: Arc<dyn Plugin>,
    manifest: Manifest,
    kinds: Vec<String>,
    tools: Vec<ToolSpec>,
    /// `default_settings`, read once at boot; `Ctx::settings` merges over
    /// the same value.
    defaults: Value,
    ctx: Ctx,
    state: Mutex<State>,
    /// Held across a settings post's read, merge and write, so two posts
    /// never lose each other's keys.
    settings: Mutex<()>,
    /// Whether the plugin may start a turn: false from its disable until an
    /// enable starts it again. Its `AppHost::start_turn` holds it across
    /// the start and the starter's record, and the disable across its
    /// sweep, so no turn it starts escapes that sweep.
    open: Arc<Mutex<bool>>,
    /// Held for the whole of a `set_enabled`, so an enable and a disable
    /// of this plugin never interleave.
    toggle: Mutex<()>,
}

impl Entry {
    /// The entry's state; a poisoned lock is taken as it stands, since no
    /// plugin code ever runs under it.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Default)]
struct State {
    enabled: bool,
    /// The current run's tasks, and after a disable the stopped run's until
    /// every one has returned: a new run never starts beside an old one.
    running: Option<(Stop, Vec<JoinHandle<()>>)>,
}

impl State {
    /// Whether a stopped run still has a task alive; once none has, the
    /// run is joined and cleared.
    fn still_stopping(&mut self) -> bool {
        match &self.running {
            Some((stop, handles)) if stop.is_set() => {
                if handles.iter().any(|h| !h.is_finished()) {
                    return true;
                }
                if let Some((_, handles)) = self.running.take() {
                    for h in handles {
                        let _ = h.join();
                    }
                }
                false
            }
            _ => false,
        }
    }
}

static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();

/// The running server's registry; `None` outside `omnix serve` (a unit
/// test, `omnix run`), where no plugin is offered.
pub fn registry() -> Option<Arc<Registry>> {
    REGISTRY.get().cloned()
}

/// Runs plugin code, turning a panic into `None` and a stderr line naming
/// the plugin and what it was doing.
fn fenced<T>(id: &str, what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            eprintln!("omnix serve: plugin `{id}` panicked in {what}");
            None
        }
    }
}

/// Builds the registry over the compiled-in list, starts every enabled
/// plugin's tasks and installs it for the rest of the process.
pub fn boot(state: &Arc<ServeState>) -> Arc<Registry> {
    let append: Appender = {
        let host = AppHost::unowned(state);
        Arc::new(move |id: &str, kind: &str, data: Value| host.append(id, kind, data))
    };
    let host = |id: &str, open: Arc<Mutex<bool>>| -> Arc<dyn Host> {
        Arc::new(AppHost {
            state: state.clone(),
            plugin: id.to_string(),
            open,
        })
    };
    let mut reg = Registry::new(&state.home, compiled(), &host, append);
    reg.sessions = Some(state.sessions.clone());
    reg.state = Some(state.clone());
    let reg = Arc::new(reg);
    // Installed first, so a task that starts a turn at boot already sees
    // every plugin tool offered.
    let _ = REGISTRY.set(reg.clone());
    for entry in &reg.entries {
        if entry.state().enabled {
            reg.start_tasks(entry);
        }
    }
    reg
}

/// Stops every plugin's tasks, all signalled first, then each waited for;
/// `omnix serve`'s shutdown calls this before the process exits.
pub fn shutdown() {
    let Some(reg) = registry() else { return };
    reg.closed.store(true, Ordering::SeqCst);
    let running: Vec<_> = reg
        .entries
        .iter()
        .filter_map(|e| e.state().running.take())
        .collect();
    for (stop, _) in &running {
        stop.set();
    }
    let deadline = Instant::now() + STOP_WAIT;
    for (_, handles) in running {
        join_by(handles, deadline);
    }
}

/// A tool name every provider takes, `^[a-zA-Z0-9_-]{1,64}$`, counted
/// with the `mcp__omnix__` prefix the claude_code route adds. One bad
/// name would otherwise fail every turn of every session with a 400.
fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && "mcp__omnix__".len() + name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What follows `<id>.` in a log kind: dot-separated words of
/// `[a-z0-9_-]`. The kind goes out as an SSE `event:` line, so a newline
/// or any other character in it could forge a core event.
fn valid_kind_tail(tail: &str) -> bool {
    tail.split('.').all(|w| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    })
}

/// Builds a plugin's `Host` from its id and its `Entry::open`.
type HostFor<'a> = dyn Fn(&str, Arc<Mutex<bool>>) -> Arc<dyn Host> + 'a;

/// What `Registry::new` reads off one plugin before it is listed.
struct Declared {
    manifest: Manifest,
    tools: Vec<ToolSpec>,
    kinds: Vec<String>,
    defaults: Value,
}

impl Registry {
    fn new(
        home: &Path,
        plugins: Vec<Arc<dyn Plugin>>,
        host: &HostFor<'_>,
        append: Appender,
    ) -> Registry {
        let disabled = read_disabled(home);
        let mut declared: Vec<(Arc<dyn Plugin>, Declared)> = Vec::new();
        for plugin in plugins {
            let Some(manifest) = fenced("?", "manifest", || plugin.manifest()) else {
                continue;
            };
            let id = manifest.id.clone();
            let refused = if !plugin::valid_id(&id) {
                Some("its id is not 1 to 32 of [a-z0-9-]")
            } else if plugin::reserved_id(&id) {
                Some("its id is a reserved word")
            } else if declared.iter().any(|(_, d)| d.manifest.id == id) {
                Some("its id is taken")
            } else {
                None
            };
            if let Some(why) = refused {
                eprintln!("omnix serve: plugin `{id}` skipped: {why}");
                continue;
            }
            let read = fenced(&id, "its declarations", || {
                (
                    plugin.tools(),
                    plugin.log_kinds(),
                    plugin.default_settings(),
                )
            });
            let Some((tools, kinds, defaults)) = read else {
                continue;
            };
            declared.push((
                plugin,
                Declared {
                    manifest,
                    tools,
                    kinds,
                    defaults,
                },
            ));
        }

        // Each tool belongs to the plugin whose prefix is the longest that
        // matches it, so `omnix` can never take `omnix_bots_x` from
        // `omnix-bots`, whichever is listed first.
        let prefixes: Vec<String> = declared
            .iter()
            .map(|(_, d)| plugin::tool_prefix(&d.manifest.id))
            .collect();
        let entries = declared
            .into_iter()
            .map(|(plugin, d)| {
                let id = d.manifest.id.clone();
                let own = plugin::tool_prefix(&id);
                let mut tools: Vec<ToolSpec> = Vec::new();
                for tool in d.tools {
                    let n = &tool.name;
                    let why = if !n.starts_with(&own) || n.len() == own.len() {
                        Some("it lacks the plugin's prefix")
                    } else if !valid_tool_name(n) {
                        Some("it is not 1 to 52 of [a-zA-Z0-9_-]")
                    } else if tool.schema.get("type").and_then(Value::as_str) != Some("object") {
                        Some("its schema is not an object schema")
                    } else if prefixes
                        .iter()
                        .any(|p| p.len() > own.len() && n.starts_with(p.as_str()))
                    {
                        Some("another plugin's prefix covers it")
                    } else if tools.iter().any(|t| &t.name == n) {
                        Some("it is declared twice")
                    } else {
                        None
                    };
                    match why {
                        Some(why) => eprintln!("omnix serve: plugin `{id}`: `{n}` dropped, {why}"),
                        None => tools.push(tool),
                    }
                }
                let kind_prefix = format!("{id}.");
                let mut kinds: Vec<String> = Vec::new();
                for kind in d.kinds {
                    let tail = kind.strip_prefix(&kind_prefix);
                    if tail.is_some_and(valid_kind_tail) && !kinds.contains(&kind) {
                        kinds.push(kind);
                    } else {
                        eprintln!(
                            "omnix serve: plugin `{id}`: log kind {kind:?} dropped, it lacks the plugin's prefix, holds a character outside [a-z0-9_-.] or repeats"
                        );
                    }
                }
                let dir = home.join("plugins").join(&id);
                let _ = std::fs::create_dir_all(&dir);
                let open = Arc::new(Mutex::new(!disabled.contains(&id)));
                let ctx = Ctx::new(
                    &id,
                    dir,
                    d.defaults.clone(),
                    kinds.clone(),
                    host(&id, open.clone()),
                    append.clone(),
                );
                Entry {
                    state: Mutex::new(State {
                        enabled: !disabled.contains(&id),
                        running: None,
                    }),
                    plugin,
                    manifest: d.manifest,
                    kinds,
                    tools,
                    defaults: d.defaults,
                    ctx,
                    settings: Mutex::new(()),
                    open,
                    toggle: Mutex::new(()),
                }
            })
            .collect();
        Registry {
            home: home.to_path_buf(),
            entries,
            closed: AtomicBool::new(false),
            saving: Mutex::new(()),
            stop_wait: STOP_WAIT,
            sessions: None,
            state: None,
        }
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.manifest.id == id)
    }

    fn row(&self, e: &Entry) -> Value {
        let manifest =
            asset(e, "manifest.json").and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
        json!({
            "id": e.manifest.id,
            "name": e.manifest.name,
            "version": e.manifest.version,
            "description": e.manifest.description,
            "enabled": e.state().enabled,
            "ui": manifest,
            "log_kinds": e.kinds,
            "tools": e.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.schema,
            })).collect::<Vec<_>>(),
        })
    }

    /// Enables or disables `e`. The new state is saved first and applied
    /// only once saved, so a failed save changes nothing (500); a disable
    /// returns once its tasks stopped (or `stop_wait` passed), and an enable
    /// while a stopped task is still alive is a 409 that changes nothing.
    fn set_enabled(&self, e: &Entry, enabled: bool) -> Result<(), (u16, String)> {
        let _toggle = e.toggle.lock().unwrap_or_else(|p| p.into_inner());
        {
            let _saving = self.saving.lock().unwrap_or_else(|p| p.into_inner());
            if enabled && e.state().still_stopping() {
                return Err((
                    409,
                    format!(
                        "the {} plugin's tasks from before its disable are still stopping",
                        e.manifest.name
                    ),
                ));
            }
            let disabled: Vec<&str> = self
                .entries
                .iter()
                .filter(|x| {
                    if std::ptr::eq(*x, e) {
                        !enabled
                    } else {
                        !x.state().enabled
                    }
                })
                .map(|x| x.manifest.id.as_str())
                .collect();
            // An id this build does not carry stays listed, so a plugin
            // turned off stays off through a build without it.
            let absent = read_disabled(&self.home)
                .into_iter()
                .filter(|id| self.entry(id).is_none());
            let disabled: Vec<String> = disabled
                .into_iter()
                .map(String::from)
                .chain(absent)
                .collect();
            write_atomic(
                &self.home.join("plugins").join(STATE_FILE),
                &json!({"disabled": disabled}).to_string(),
            )
            .map_err(|err| (500, format!("could not save the plugin state: {err}")))?;
            let mut state = e.state();
            state.enabled = enabled;
            if let (false, Some((stop, _))) = (enabled, &state.running) {
                stop.set();
            }
            drop(state);
            *e.open.lock().unwrap_or_else(|p| p.into_inner()) = enabled;
        }
        if enabled {
            self.start_tasks(e);
            return Ok(());
        }
        // The turns the plugin started through its `Host` end with it, so
        // a stopping plugin, whose `Ctx` refuses every act, leaves none
        // running whose end it would never read; it starts none after.
        {
            let open = e.open.lock().unwrap_or_else(|p| p.into_inner());
            if let (false, Some(sessions)) = (*open, &self.sessions) {
                for (id, turn) in sessions.started_by(&e.manifest.id) {
                    crate::serve::abort_started_turn(sessions, &self.home, &id, &turn);
                }
            }
        }
        let deadline = Instant::now() + self.stop_wait;
        while e.state().still_stopping() {
            if Instant::now() >= deadline {
                eprintln!(
                    "omnix serve: plugin `{}`: a task did not stop in time; it is refused every act and blocks a re-enable until it returns",
                    e.manifest.id
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Starts `e`'s tasks unless they run already, it is disabled, or the
    /// server is shutting down. The plugin hands its tasks over outside
    /// the state lock; they start under it, so two enables never start
    /// them twice.
    fn start_tasks(&self, e: &Entry) {
        let id = &e.manifest.id;
        let tasks: Vec<Task> = fenced(id, "tasks", || e.plugin.tasks()).unwrap_or_default();
        let mut state = e.state();
        if state.running.is_some() || !state.enabled || self.closed.load(Ordering::SeqCst) {
            return;
        }
        let stop = Stop::new();
        let handles = tasks
            .into_iter()
            .map(|task| {
                let (ctx, stop) = (e.ctx.with_stop(stop.clone()), stop.clone());
                std::thread::spawn(move || task(ctx, stop))
            })
            .collect();
        state.running = Some((stop, handles));
    }
}

/// Joins each handle that finishes by `deadline`; one still running then
/// is left detached and named, never waited on forever.
fn join_by(handles: Vec<JoinHandle<()>>, deadline: Instant) {
    for handle in handles {
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            eprintln!("omnix serve: a plugin task did not stop in time");
        }
    }
}

fn read_disabled(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join("plugins").join(STATE_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v["disabled"].as_array().map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// Writes through a uniquely named temporary file and a rename, removing
/// the temporary file when either step fails.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", crate::ids::new_run_id()));
    let written = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn asset(e: &Entry, path: &str) -> Option<&'static [u8]> {
    fenced(&e.manifest.id, "ui", || e.plugin.ui())?
        .iter()
        .find(|a| a.path == path)
        .map(|a| a.bytes)
}

/// Every request under `/plugins`, past the token and origin checks.
/// Blocking: a plugin's handler may do I/O, so `serve.rs` runs this off the
/// async workers, whose join turns a panic in the handler into a 500.
///
/// The enabled check and the dispatch do not share a lock: a request or a
/// tool call already past the check when a disable lands still finishes,
/// and only the next one meets the 404. Holding a lock across a plugin's
/// handler would let one slow request hold up the disable instead.
pub fn handle(
    reg: &Registry,
    method: &str,
    segments: &[&str],
    query: BTreeMap<String, String>,
    body: Vec<u8>,
) -> Response {
    let (id, rest) = match segments {
        ["plugins"] if method == "GET" => {
            return Response::json(
                200,
                json!(reg.entries.iter().map(|e| reg.row(e)).collect::<Vec<_>>()),
            );
        }
        ["plugins", id, rest @ ..] => (*id, rest),
        _ => return Response::not_found(),
    };
    let Some(e) = reg.entry(id) else {
        return Response::not_found();
    };
    let enabled = e.state().enabled;
    match (method, rest) {
        ("POST", ["enable"]) | ("POST", ["disable"]) => {
            let on = rest == ["enable"];
            match reg.set_enabled(e, on) {
                Ok(()) => Response::json(200, json!({"id": id, "enabled": on})),
                Err((status, err)) => Response::error(status, err),
            }
        }
        ("GET", ["settings"]) => Response::json(200, e.ctx.settings()),
        ("POST", ["settings"]) => post_settings(e, &body),
        ("POST", ["decide"]) if enabled => post_decide(reg, e, &body),
        ("GET", ["owns", session]) if enabled => get_owns(reg, e, session),
        // The host's own names never reach the plugin, whatever the method.
        (_, ["enable" | "disable" | "settings" | "decide"]) | (_, ["owns", ..]) => {
            Response::not_found()
        }
        _ if !enabled => Response::not_found(),
        ("GET", ["ui", file @ ..]) if !file.is_empty() => {
            let path = file.join("/");
            match asset(e, &path) {
                Some(bytes) => Response::new(200, plugin::content_type(&path), bytes.to_vec()),
                None => Response::not_found(),
            }
        }
        (_, ["ui", ..]) => Response::not_found(),
        _ => {
            let mut req = Request::new(method, rest.join("/"));
            req.query = query;
            req.body = body;
            checked(&e.manifest.name, e.plugin.handle(&e.ctx, &req))
        }
    }
}

/// A plugin's answer as the host lets it reach the wire. 401 is the token
/// check's alone (a client drops its connection on one), and a status
/// outside 200..=599 would write a bad or an upgrade status line, so both
/// become a 502 naming the plugin; a content type holding a control
/// character would split the headers, so it goes out as plain bytes.
fn checked(name: &str, mut r: Response) -> Response {
    if r.status == 401 || !(200..=599).contains(&r.status) {
        return Response::error(
            502,
            format!("the {name} plugin answered with status {}", r.status),
        );
    }
    if r.content_type.chars().any(char::is_control) {
        r.content_type = "application/octet-stream".into();
    }
    r
}

/// `POST /plugins/{id}/decide`, the desktop bundle's `api.decide`: `{session,
/// turn?, tool_call_id, allow, note?}` through the plugin's own
/// `AppHost::decide_as`, so the route and `Host::decide` run one check and one
/// path. `remember` is never read. Whether the plugin drives `session` by the
/// decide route's rule (`Sessions::drives`, a child agent at any depth
/// included), so the desktop opens a session for a bundle only when it is the
/// bundle's own. 204 or 403; 404 for an id that is not a run id, which is
/// checked before any log is read.
fn get_owns(reg: &Registry, e: &Entry, session: &str) -> Response {
    let Some(state) = &reg.state else {
        return Response::not_found();
    };
    if !crate::ids::is_run_id(session) {
        return Response::not_found();
    }
    if state.sessions.drives(&e.manifest.id, session) {
        Response::new(204, "", Vec::new())
    } else {
        Response::error(
            403,
            format!(
                "the {} plugin neither created this session nor started a turn in it",
                e.manifest.id
            ),
        )
    }
}

fn post_decide(reg: &Registry, e: &Entry, body: &[u8]) -> Response {
    let Some(state) = &reg.state else {
        return Response::not_found();
    };
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) else {
        return Response::error(400, "the body must be a JSON object");
    };
    let (Some(session), Some(call)) = (
        body.get("session").and_then(Value::as_str),
        body.get("tool_call_id").and_then(Value::as_str),
    ) else {
        return Response::error(400, "session and tool_call_id are required");
    };
    let host = AppHost {
        state: state.clone(),
        plugin: e.manifest.id.clone(),
        open: e.open.clone(),
    };
    let allow = body.get("allow").and_then(Value::as_bool).unwrap_or(false);
    let note = body.get("note").and_then(Value::as_str);
    match host.decide_as(session, call, allow, note) {
        Ok(()) => Response::new(204, "", Vec::new()),
        Err((404, _)) => Response::not_found(),
        Err((status, error)) => Response::error(status, error),
    }
}

/// Merges the posted keys over the stored ones, so a panel may post only
/// the key it edits, and stores the result once the plugin accepts it with
/// its defaults under it; answers the effective settings. Posts to one
/// plugin are serialised, and its check is fenced like every call in.
fn post_settings(e: &Entry, body: &[u8]) -> Response {
    let posted = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Response::error(400, "settings must be a JSON object"),
        Err(_) => return Response::error(400, "bad json"),
    };
    let _one_at_a_time = e.settings.lock().unwrap_or_else(|p| p.into_inner());
    let path = e.ctx.dir().join(plugin::SETTINGS_FILE);
    let mut stored = match std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    stored.extend(posted);
    let merged = plugin::merge_settings(&e.defaults, Value::Object(stored.clone()));
    match fenced(&e.manifest.id, "check_settings", || {
        e.plugin.check_settings(&merged)
    }) {
        Some(Ok(())) => {}
        Some(Err(reason)) => return Response::error(400, reason),
        None => {
            return Response::error(
                500,
                format!(
                    "the {} plugin failed checking its settings",
                    e.manifest.name
                ),
            );
        }
    }
    match write_atomic(&path, &Value::Object(stored).to_string()) {
        Ok(()) => Response::json(200, merged),
        Err(err) => Response::error(500, format!("could not store the settings: {err}")),
    }
}

/// The enabled plugins' tools for one session's turn, with that session
/// as the caller. `turn.rs` folds this in behind its permission gate, so a
/// plugin tool asks, obeys rules and fires hooks under its own name like
/// any other non-reader.
pub fn session_tools(session: &str, cwd: &Path) -> PluginTools {
    tools_in(registry(), session, cwd)
}

/// `session_tools` over `reg`. A call's `stop` is the session's turn abort
/// flag, so a blocking plugin tool sees the user's Stop.
fn tools_in(reg: Option<Arc<Registry>>, session: &str, cwd: &Path) -> PluginTools {
    let stop = reg
        .as_ref()
        .and_then(|r| r.sessions.as_ref())
        .map_or_else(Stop::new, |s| Stop::linked(s.stop_flag(session)));
    let specs = reg.as_ref().map_or_else(Vec::new, |r| {
        r.entries
            .iter()
            .filter(|e| e.state().enabled)
            .flat_map(|e| e.tools.clone())
            .collect()
    });
    PluginTools {
        reg,
        specs,
        call: ToolCall::new(session, cwd, stop),
    }
}

pub struct PluginTools {
    reg: Option<Arc<Registry>>,
    specs: Vec<ToolSpec>,
    call: ToolCall,
}

impl ToolHandler for PluginTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        let owner = self.reg.as_ref().and_then(|r| {
            r.entries
                .iter()
                .find(|e| e.tools.iter().any(|t| t.name == name))
        });
        let Some(e) = owner else {
            return ToolOutcome::Denied(format!("unknown tool `{name}`"));
        };
        if !e.state().enabled {
            return ToolOutcome::Denied(format!("the {} plugin is disabled", e.manifest.name));
        }
        // Gated by the turn's Stop, as a task's Ctx is by its own.
        let ctx = e.ctx.with_stop(self.call.stop.clone());
        fenced(&e.manifest.id, name, || {
            e.plugin.call_tool(&ctx, &self.call, name, args)
        })
        .unwrap_or_else(|| ToolOutcome::Denied(format!("the {} plugin failed", e.manifest.name)))
    }
}

/// Whether `scope` keeps an MCP tool, which runs the agent inline
/// (`turn.rs`'s `configure_claude_code`), over an agent file with a block
/// an inline definition cannot carry (`agents::UNCARRIED_INLINE`); a `*`
/// scope caps nothing. A file that cannot be read is left to its first
/// turn, which fails on it.
fn refuses_inline(path: &str, scope: Option<&[String]>) -> bool {
    scope.is_some_and(|scope| {
        !scope.iter().any(|e| e.trim() == "*")
            && omnix::conventions::agents::keeps_an_mcp_server(scope)
            && omnix::conventions::agents::load(Path::new(path))
                .is_some_and(|a| !a.uncarried().is_empty())
    })
}

/// Held across `set_session_tools`' and `set_session_agent`'s read, check
/// and append, so two changes never both pass against a log neither
/// wrote yet (an agent set to none beside a new cap). One lock for every
/// session: these calls are rare and quick.
static SETTING: Mutex<()> = Mutex::new(());

/// `Host` over the server's own state, one per plugin: `rename_session`
/// and `start_turn` run the routes' own checks (`serve::check_title`,
/// `serve::start_turn`) and answer with the routes' own sentences.
struct AppHost {
    state: Arc<ServeState>,
    /// The plugin this host serves, recorded as the starter of each turn
    /// it starts, which its disable aborts (`Sessions::started_by`).
    plugin: String,
    /// The plugin's `Entry::open`.
    open: Arc<Mutex<bool>>,
}

impl AppHost {
    /// A host no plugin owns, always open: the appender's, and tests'.
    fn unowned(state: &Arc<ServeState>) -> AppHost {
        AppHost {
            state: state.clone(),
            plugin: String::new(),
            open: Arc::new(Mutex::new(true)),
        }
    }

    fn live(&self, id: &str) -> Option<PathBuf> {
        let dir = self.state.home.join("runs").join(id);
        (crate::ids::is_run_id(id)
            && !self.state.sessions.is_deleted(id)
            && dir.join(log::FILE_NAME).is_file())
        .then_some(dir)
    }

    /// `Host::decide` and `POST /plugins/{id}/decide` alike: the session
    /// must be live and one this plugin created or started a turn in
    /// (`Sessions::drives`), then the decisions route's own path runs, as
    /// `plugin:<id>` and never remembered, on a thread of its own with its
    /// own runtime, since a plugin calls in from any thread. An error is
    /// the route's status and sentence.
    fn decide_as(
        &self,
        id: &str,
        tool_call_id: &str,
        allow: bool,
        note: Option<&str>,
    ) -> Result<(), (u16, String)> {
        if self.live(id).is_none() {
            return Err((404, "no such session".into()));
        }
        if !*self.open.lock().unwrap_or_else(|p| p.into_inner()) {
            return Err((404, format!("the {} plugin is disabled", self.plugin)));
        }
        if !self.state.sessions.drives(&self.plugin, id) {
            return Err((
                403,
                format!(
                    "the {} plugin neither created this session nor started a turn in it",
                    self.plugin
                ),
            ));
        }
        // A mod's `decider: "person"` park is a plugin's to
        // answer only in a session that plugin created (or whose lineage root it
        // created), never in the user's own one it merely started a turn in.
        let items = self
            .live(id)
            .map(|dir| log::read(&dir).unwrap_or_default())
            .unwrap_or_default();
        let person = items.iter().rev().any(|i| {
            i["item"] == "approval.needed"
                && i["data"]["tool_call_id"] == tool_call_id
                && i["data"]["decider"] == "person"
        });
        // A child agent's park is its root's: the plugin that created the
        // root of the `parent` chain decides it, a fork never being one.
        let root = crate::turn::tree_root(&self.state.home, id);
        let created = self.live(&root).is_some_and(|dir| {
            log::read(&dir)
                .unwrap_or_default()
                .iter()
                .any(|i| i["item"] == "session" && i["data"]["plugin"] == self.plugin.as_str())
        });
        if person && !created {
            return Err((
                403,
                format!(
                    "a mod asks a person to decide this call, and the {} plugin did not create this session",
                    self.plugin
                ),
            ));
        }
        let decision = crate::serve::Decide {
            tool_call_id: tool_call_id.to_string(),
            allow,
            remember: false,
            note: note.map(str::to_string),
            decided_by: Some(format!("plugin:{}", self.plugin)),
            open: Some(self.open.clone()),
        };
        let (state, id) = (self.state.clone(), id.to_string());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| (500, format!("could not decide: {e}")))?;
            rt.block_on(crate::serve::decide_for_plugin(&state, &id, decision))
        })
        .join()
        .map_err(|_| (500, "could not decide".to_string()))?
    }

    /// The one writer behind every `Ctx::log`, which checks the kind first.
    /// The deleted check and the write share the tombstone's lock, and the
    /// write never creates the log, so a delete racing it cannot leave a
    /// ghost folder behind.
    fn append(&self, id: &str, kind: &str, data: Value) -> Result<(), String> {
        let dir = self.live(id).ok_or("no such session")?;
        // Sent under the log's writer lock, so a stream sees the session's
        // items in `seq` order; the sender is taken
        // before any lock.
        let tx = self.state.sessions.sender(id);
        self.state
            .sessions
            .unless_deleted(id, || {
                log::append_existing_then(&dir, kind, data.clone(), |seq| {
                    let kind = kind.to_string();
                    let _ = tx.send(LogEvent { kind, data, seq });
                })
            })
            .ok_or("no such session")?
            .map_err(|e| format!("{e:#}"))?;
        Ok(())
    }
}

impl Host for AppHost {
    fn sessions(&self) -> Vec<Value> {
        self.state.sessions.list_rows()
    }

    /// The array `GET /sessions/{id}` returns (`log::read_coalesced`), in
    /// which a plugin's `Wait` index counts.
    fn session_log(&self, id: &str) -> Option<Vec<Value>> {
        log::read_coalesced(&self.live(id)?).ok()
    }

    /// A session with `agent` runs as that file (`turn.rs`'s `main_agent`);
    /// a `tool_scope` without one is refused, since it would cap nothing
    /// the CLI route runs.
    fn create_session(&self, new: &NewSession) -> Result<String, String> {
        let tools: Vec<&str> = new.tools.iter().map(String::as_str).collect();
        let sessions = &self.state.sessions;
        let made = match (&new.agent, &new.tool_scope) {
            (None, Some(_)) => return Err("a tool_scope needs an agent".into()),
            (None, None) => sessions.create_plugin_session(
                &self.plugin,
                &new.capability,
                new.cwd.as_deref(),
                &tools,
                None,
            ),
            (Some(path), scope) if refuses_inline(path, scope.as_deref()) => {
                return Err(omnix::conventions::agents::UNCARRIED_INLINE.into());
            }
            (Some(path), _)
                if omnix::conventions::agents::load(Path::new(path))
                    .is_some_and(|a| a.names_omnix_server()) =>
            {
                return Err(omnix::conventions::agents::OMNIX_SERVER.into());
            }
            (Some(path), scope) => sessions.create_plugin_session(
                &self.plugin,
                &new.capability,
                new.cwd.as_deref(),
                &tools,
                Some(json!({"path": path, "tool_scope": scope})),
            ),
        };
        let id = made.map_err(|_| "could not create session".to_string())?;
        sessions.mark_driven(&self.plugin, &id);
        Ok(id)
    }

    fn rename_session(&self, id: &str, title: &str) -> Result<(), String> {
        let title = title.trim();
        if self.live(id).is_none() {
            return Err("no such session".into());
        }
        crate::serve::check_title(title)?;
        match self.state.sessions.rename(id, title) {
            Ok(()) => Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || self.state.sessions.is_deleted(id) =>
            {
                Err("no such session".into())
            }
            Err(e) => Err(format!("rename: {e}")),
        }
    }

    fn start_turn(&self, id: &str, text: &str, opts: &TurnOptions) -> Result<(), String> {
        if self.live(id).is_none() {
            return Err("no such session".into());
        }
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if !*open {
            return Err(format!("the {} plugin is disabled", self.plugin));
        }
        // A plugin starting a turn the moment it reads the last `turn.done`
        // waits for that turn's end as the route does (`await_turn_end`), on
        // a thread of its own with its own runtime, since a plugin calls in
        // from any thread, an async worker's blocking pool among them.
        if self.state.sessions.ending(id) {
            let (state, waited) = (self.state.clone(), id.to_string());
            let _ = std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(crate::serve::await_turn_end(&state, &waited));
                }
            })
            .join();
        }
        crate::serve::start_turn(
            &self.state,
            id,
            text.to_string(),
            opts.clone(),
            Vec::new(),
            Some(&self.plugin),
            &crate::remote::Principal::Loopback,
        )
        .map(|_| self.state.sessions.mark_driven(&self.plugin, id))
        .map_err(|(status, error)| match error {
            Some(e) => e,
            None if status == 404 => "no such session".into(),
            None => format!("refused with status {status}"),
        })
    }

    /// The route's own delete (`serve::delete_family`), unforced, run on a
    /// thread of its own with its own runtime, since a plugin calls in from
    /// any thread, an async worker's blocking pool among them.
    fn delete_session(&self, id: &str) -> Result<(), String> {
        if self.live(id).is_none() {
            return Err("no such session".into());
        }
        let (state, id) = (self.state.clone(), id.to_string());
        let deleted = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("could not delete the session: {e}"))?;
            rt.block_on(crate::serve::delete_family(state, id, false))
                .map_err(|refusal| match refusal {
                    Some(refusal) => crate::serve::refusal_sentence(refusal).to_string(),
                    None => "no such session".to_string(),
                })
        })
        .join()
        .map_err(|_| "could not delete the session".to_string())?;
        deleted.map(|_| ())
    }

    /// Logs a `session.tools` item, which `turn.rs` reads from the next
    /// turn's start on (`tools_override`). `ScopeChange::Keep` writes the
    /// cap in force for that next turn: the latest `session.tools` item's,
    /// else the `session` item's.
    fn set_session_tools(
        &self,
        id: &str,
        tools: Vec<String>,
        tool_scope: ScopeChange,
    ) -> Result<(), String> {
        let _one = SETTING.lock().unwrap_or_else(|p| p.into_inner());
        let dir = self.live(id).ok_or("no such session")?;
        let items = crate::turn::read_retried(&dir)
            .map_err(|e| format!("the session's log could not be read: {e:#}"))?;
        let (path, in_force) = crate::turn::next_turn_agent(&items);
        let path = path.as_deref();
        let tool_scope = match tool_scope {
            ScopeChange::Set(_) if path.is_none() => {
                return Err("a tool_scope needs an agent".into());
            }
            ScopeChange::Set(scope) if path.is_some_and(|p| refuses_inline(p, Some(&scope))) => {
                return Err(omnix::conventions::agents::UNCARRIED_INLINE.into());
            }
            ScopeChange::Set(scope) => json!(scope),
            ScopeChange::Clear => Value::Null,
            ScopeChange::Keep => in_force,
        };
        self.append(
            id,
            "session.tools",
            json!({"tools": tools, "tool_scope": tool_scope}),
        )
    }

    /// Logs a `session.agent` item `{path}`, which `turn.rs`'s
    /// `agent_path` reads from the next turn's start on, after the checks
    /// `create_session` runs on a file, against the cap in force.
    fn set_session_agent(&self, id: &str, agent: Option<String>) -> Result<(), String> {
        let _one = SETTING.lock().unwrap_or_else(|p| p.into_inner());
        let dir = self.live(id).ok_or("no such session")?;
        let items = crate::turn::read_retried(&dir)
            .map_err(|e| format!("the session's log could not be read: {e:#}"))?;
        let session = items.iter().find(|i| i["item"] == "session");
        if session.is_some_and(|s| !s["data"]["parent"].is_null()) {
            return Err("a child agent's file cannot be changed".into());
        }
        // As `turn.rs`'s `session_scope` reads it: `*` caps nothing.
        let scope: Option<Vec<String>> =
            serde_json::from_value::<Option<Vec<String>>>(crate::turn::next_turn_agent(&items).1)
                .unwrap_or(None)
                .filter(|scope| !scope.iter().any(|e| e.trim() == "*"));
        match &agent {
            None if scope.is_some() => {
                return Err("a tool_scope needs an agent: clear it first".into());
            }
            Some(path) if refuses_inline(path, scope.as_deref()) => {
                return Err(omnix::conventions::agents::UNCARRIED_INLINE.into());
            }
            Some(path)
                if omnix::conventions::agents::load(Path::new(path))
                    .is_some_and(|a| a.names_omnix_server()) =>
            {
                return Err(omnix::conventions::agents::OMNIX_SERVER.into());
            }
            _ => {}
        }
        self.append(id, "session.agent", json!({"path": agent}))
    }

    /// `decide_as`; `turn` is ignored as the route ignores it, and so is
    /// `remember`: a remembered answer stays the user's.
    fn decide(
        &self,
        id: &str,
        _turn: &str,
        tool_call_id: &str,
        allow: bool,
        _remember: bool,
        note: Option<&str>,
    ) -> Result<(), String> {
        self.decide_as(id, tool_call_id, allow, note)
            .map_err(|(_, error)| error)
    }

    fn abort_turn(&self, id: &str) -> Result<(), String> {
        if self.live(id).is_none() || !crate::serve::abort_turn(&self.state, id) {
            return Err("no such session".into());
        }
        Ok(())
    }

    fn wait_item(&self, id: &str, after: usize, kinds: &[&str], timeout: Duration) -> Wait {
        self.wait_item_until(id, after, kinds, timeout, &Stop::new())
    }

    /// Subscribes to the session's live items before its one read of the
    /// log, so nothing appended after that read is missed, then blocks on
    /// them (`wait_on`) on a thread of its own with its own runtime, since a
    /// plugin calls in from any thread, a runtime's blocking pool among them.
    fn wait_item_until(
        &self,
        id: &str,
        after: usize,
        kinds: &[&str],
        timeout: Duration,
        stop: &Stop,
    ) -> Wait {
        let deadline = Instant::now() + timeout;
        if self.live(id).is_none() {
            return Wait::Gone;
        }
        let rx = self.state.sessions.sender(id).subscribe();
        let dir = self.state.home.join("runs").join(id);
        let (sessions, id) = (self.state.sessions.clone(), id.to_string());
        let kinds: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            else {
                return Wait::TimedOut;
            };
            wait_on(
                &rt,
                rx,
                &|offset| log::read_from(&dir, offset),
                &|| sessions.is_deleted(&id),
                after,
                &kinds,
                deadline,
                &stop,
            )
        })
        .join()
        .unwrap_or(Wait::TimedOut)
    }

    fn wait_idle(&self, id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match self.state.sessions.wait_state(id, "idle") {
                Some(true) => return true,
                None => return false,
                Some(false) if Instant::now() >= deadline => return false,
                Some(false) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

/// `AppHost::wait_item_until` past its subscription: `read` from byte 0
/// once (retried 50 ms apart while it fails), then blocks on `rx` in
/// receives of at most 100 ms, checking `stop` and `gone` between them,
/// filtering by kind here, and reading on from where the last read stopped
/// only when a wanted kind arrived (it is on disk before it is sent) or the
/// receiver lagged past items unseen. Reading on by offset never sees an
/// item twice, so an index is counted, never guessed: counted in the array
/// `session_log` and `GET /sessions/{id}` return, where a run of
/// `text.delta` or `reasoning` rows is one item (`log::merged_ends`), so a
/// row joining the run before it keeps that item's index.
#[allow(clippy::too_many_arguments)]
fn wait_on(
    rt: &tokio::runtime::Runtime,
    mut rx: broadcast::Receiver<LogEvent>,
    read: &dyn Fn(u64) -> anyhow::Result<(Vec<Value>, u64, usize)>,
    gone: &dyn Fn() -> bool,
    after: usize,
    kinds: &[String],
    deadline: Instant,
    stop: &Stop,
) -> Wait {
    let wanted = |kind: &str| kinds.is_empty() || kinds.iter().any(|k| k == kind);
    let mut seen = 0usize;
    // The kind of the run of deltas the last item read belongs to.
    let mut open: Option<&'static str> = None;
    let mut offset = 0u64;
    let mut pending = true;
    let mut warned = false;
    loop {
        if pending {
            match read(offset) {
                Ok((items, end, skipped)) => {
                    // A line that never parses is passed over, said once.
                    if skipped > 0 && !warned {
                        warned = true;
                        eprintln!(
                            "omnix serve: wait_item skipped {skipped} unreadable line(s) of a session log"
                        );
                    }
                    pending = false;
                    offset = end;
                    let mut rows = items.into_iter().peekable();
                    while let Some(item) = rows.next() {
                        let merges = log::run_kind(&item);
                        let index = if merges.is_some() && merges == open {
                            seen - 1
                        } else {
                            seen += 1;
                            seen - 1
                        };
                        open = merges;
                        if index >= after && item["item"].as_str().is_some_and(wanted) {
                            // A delta answers as the merged item the
                            // client's array holds at that index: its run
                            // as far as this read reaches.
                            let Some(kind) = merges else {
                                return Wait::Found { index, item };
                            };
                            let mut text = item["data"]["text"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                            let mut seq = item["seq"].clone();
                            while let Some(next) = rows.next_if(|n| log::run_kind(n) == Some(kind))
                            {
                                text.push_str(next["data"]["text"].as_str().unwrap_or_default());
                                seq = next["seq"].clone();
                            }
                            let data = if kind == "text.delta" {
                                json!({"text": text})
                            } else {
                                json!({})
                            };
                            let item = json!({"item": kind, "data": data, "seq": seq});
                            return Wait::Found { index, item };
                        }
                    }
                }
                // A read racing an append on Windows: read again shortly.
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        if stop.is_set() {
            return Wait::Stopped;
        }
        if gone() {
            return Wait::Gone;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Wait::TimedOut;
        }
        if pending {
            continue;
        }
        let slice = left.min(Duration::from_millis(100));
        // Built inside the runtime, whose timer the timeout needs.
        match rt.block_on(async { tokio::time::timeout(slice, rx.recv()).await }) {
            Err(_) => {}
            Ok(Ok(event)) => pending = wanted(&event.kind),
            Ok(Err(RecvError::Lagged(_))) => pending = true,
            Ok(Err(RecvError::Closed)) => return Wait::Gone,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: String::new(),
            schema: json!({"type": "object"}),
            strict: false,
            parallel_safe: true,
        }
    }

    fn manifest(id: &str) -> Manifest {
        Manifest::new(id, id, "0", "")
    }

    /// A plugin declaring whatever tools and kinds a test hands it.
    struct Declares {
        id: &'static str,
        tools: Vec<&'static str>,
        kinds: Vec<&'static str>,
    }

    impl Plugin for Declares {
        fn manifest(&self) -> Manifest {
            manifest(self.id)
        }
        fn log_kinds(&self) -> Vec<String> {
            self.kinds.iter().map(|k| k.to_string()).collect()
        }
        fn tools(&self) -> Vec<ToolSpec> {
            self.tools.iter().map(|n| spec(n)).collect()
        }
        fn call_tool(&self, _: &Ctx, _: &ToolCall, name: &str, _: &Value) -> ToolOutcome {
            ToolOutcome::Ok(json!({"by": self.id, "tool": name}))
        }
        fn default_settings(&self) -> Value {
            json!({"a": 1, "b": 2})
        }
    }

    fn declares(
        id: &'static str,
        tools: &[&'static str],
        kinds: &[&'static str],
    ) -> Arc<dyn Plugin> {
        Arc::new(Declares {
            id,
            tools: tools.to_vec(),
            kinds: kinds.to_vec(),
        })
    }

    struct NoHost;

    impl Host for NoHost {
        fn sessions(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_log(&self, _: &str) -> Option<Vec<Value>> {
            None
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

    fn registry_of(home: &Path, plugins: Vec<Arc<dyn Plugin>>) -> Registry {
        Registry::new(
            home,
            plugins,
            &|_, _| Arc::new(NoHost),
            Arc::new(|_: &str, _: &str, _| Ok(())),
        )
    }

    fn ids(reg: &Registry) -> Vec<&str> {
        reg.entries.iter().map(|e| e.manifest.id.as_str()).collect()
    }

    fn tools_of<'a>(reg: &'a Registry, id: &str) -> Vec<&'a str> {
        reg.entry(id)
            .unwrap()
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect()
    }

    fn tools_for(reg: Registry) -> PluginTools {
        let reg = Arc::new(reg);
        let specs = reg.entries.iter().flat_map(|e| e.tools.clone()).collect();
        PluginTools {
            reg: Some(reg),
            specs,
            call: ToolCall::new("s", ".", Stop::new()),
        }
    }

    /// A plugin whose tool reports what its call sees of the turn's Stop.
    struct Watcher;

    impl Plugin for Watcher {
        fn manifest(&self) -> Manifest {
            manifest("watcher")
        }
        fn tools(&self) -> Vec<ToolSpec> {
            vec![spec("watcher_look")]
        }
        fn call_tool(&self, ctx: &Ctx, call: &ToolCall, _: &str, _: &Value) -> ToolOutcome {
            let host = ctx.host().create_session(&NewSession::default()).err();
            ToolOutcome::Ok(json!({"stop": call.stop.is_set(), "host": host}))
        }
    }

    #[test]
    fn a_plugin_tool_call_sees_its_sessions_turn_stop() {
        let home = tempfile::tempdir().unwrap();
        let mut reg = registry_of(home.path(), vec![Arc::new(Watcher)]);
        let sessions = Sessions::new(home.path().to_path_buf());
        reg.sessions = Some(sessions.clone());
        let tools = tools_in(Some(Arc::new(reg)), "s", Path::new("."));
        let look = || match tools.call("watcher_look", &json!({})) {
            ToolOutcome::Ok(v) => v,
            other => panic!("{other:?}"),
        };
        assert_eq!(look(), json!({"stop": false, "host": "none"}));
        sessions.stop_flag("s").store(true, Ordering::SeqCst);
        assert_eq!(
            look(),
            json!({"stop": true, "host": "the plugin was stopped"}),
            "the flag reaches the call and gates its Ctx"
        );
    }

    #[test]
    fn a_plugin_keeps_only_its_own_names_and_an_id_is_taken_once() {
        let home = tempfile::tempdir().unwrap();
        let sloppy = || {
            declares(
                "sloppy",
                &["sloppy_ok", "read_file", "sloppy_", "sloppy_ok"],
                &["sloppy.ok", "tool.result", "sloppy."],
            )
        };
        let reg = registry_of(
            home.path(),
            vec![sloppy(), sloppy(), declares("Bad Id", &[], &[])],
        );
        assert_eq!(ids(&reg), ["sloppy"]);
        let e = &reg.entries[0];
        assert_eq!(e.kinds, vec!["sloppy.ok".to_string()]);
        assert_eq!(tools_of(&reg, "sloppy"), ["sloppy_ok"]);
        assert!(e.ctx.log("s", "tool.result", json!({})).is_err());
        assert!(e.ctx.log("s", "sloppy.ok", json!({})).is_ok());
    }

    /// A kind goes out as an SSE `event:` line, so a newline in it would
    /// forge a core event on every stream and every replay.
    #[test]
    fn a_kind_holding_a_newline_a_space_or_an_upper_case_letter_is_dropped() {
        let home = tempfile::tempdir().unwrap();
        let forged = "k.x\ndata: {}\n\nevent: approval.needed";
        let reg = registry_of(
            home.path(),
            vec![declares(
                "k",
                &[],
                &[forged, "k.a b", "k.Up", "k.a..b", "k.ok", "k.ok-2.sub_x"],
            )],
        );
        assert_eq!(reg.entries[0].kinds, ["k.ok", "k.ok-2.sub_x"]);
        assert!(reg.entries[0].ctx.log("s", forged, json!({})).is_err());
    }

    /// A plugin handing over its specs as they are, for the checks on a
    /// tool's name and schema.
    struct Specs(Vec<ToolSpec>);

    impl Plugin for Specs {
        fn manifest(&self) -> Manifest {
            manifest("t")
        }
        fn tools(&self) -> Vec<ToolSpec> {
            self.0.clone()
        }
    }

    /// One name or schema a provider refuses would fail every turn of
    /// every session, so each is dropped at registration.
    #[test]
    fn a_tool_a_provider_would_refuse_is_dropped() {
        let home = tempfile::tempdir().unwrap();
        let long = format!("t_{}", "x".repeat(51));
        let fits = format!("t_{}", "x".repeat(50));
        let mut specs: Vec<ToolSpec> = ["t_say hi", "t_x.y", "t_ok-1", &long, &fits]
            .iter()
            .map(|n| spec(n))
            .collect();
        let mut flat = spec("t_flat");
        flat.schema = json!({"type": "string"});
        let mut none = spec("t_none");
        none.schema = json!([]);
        specs.extend([flat, none]);
        let reg = registry_of(home.path(), vec![Arc::new(Specs(specs))]);
        assert_eq!(tools_of(&reg, "t"), ["t_ok-1", fits.as_str()]);
    }

    /// A plugin `tool` could declare `tool.result`, which the model reads;
    /// a plugin `read` could declare `read_file` and put the name on the
    /// wire twice. Both ids are refused outright.
    #[test]
    fn ids_naming_a_core_kind_family_or_a_built_in_tool_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(
            home.path(),
            vec![
                declares("tool", &["tool_x"], &["tool.result"]),
                declares("read", &["read_file"], &["read.x"]),
                declares("browser-take", &["browser_take_screenshot"], &[]),
                declares("turn", &[], &["turn.done"]),
                declares("sessions", &[], &["sessions.x"]),
                declares("hello", &["hello_echo"], &["hello.echoed"]),
            ],
        );
        assert_eq!(ids(&reg), ["hello"]);
    }

    /// `omnix` (prefix `omnix_`) cannot take `omnix_bots_x` from
    /// `omnix-bots` (prefix `omnix_bots_`), whichever is listed first.
    #[test]
    fn the_longest_prefix_owns_a_tool_between_two_plugins() {
        for order in [["omnix", "omnix-bots"], ["omnix-bots", "omnix"]] {
            let home = tempfile::tempdir().unwrap();
            let plugins = order
                .iter()
                .map(|id| match *id {
                    "omnix" => declares("omnix", &["omnix_bots_x", "omnix_y"], &[]),
                    _ => declares("omnix-bots", &["omnix_bots_x"], &[]),
                })
                .collect();
            let reg = registry_of(home.path(), plugins);
            assert_eq!(tools_of(&reg, "omnix"), ["omnix_y"], "{order:?}");
            assert_eq!(tools_of(&reg, "omnix-bots"), ["omnix_bots_x"], "{order:?}");
            match tools_for(reg).call("omnix_bots_x", &json!({})) {
                ToolOutcome::Ok(v) => assert_eq!(v["by"], "omnix-bots"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// `Ctx::log` is the only writer a plugin holds: an undeclared kind
    /// never reaches the app's appender. `Host` has no append at all.
    #[test]
    fn an_undeclared_kind_never_reaches_the_appender() {
        let home = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let reg = Registry::new(
            home.path(),
            vec![declares("hello", &[], &["hello.echoed"])],
            &|_, _| Arc::new(NoHost),
            Arc::new(move |_: &str, _: &str, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        );
        let ctx = &reg.entries[0].ctx;
        for kind in ["tool.result", "turn.done", "hello", "other.kind"] {
            assert!(ctx.log("s", kind, json!({})).is_err(), "{kind}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        ctx.log("s", "hello.echoed", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Panics everywhere a host calls in after boot.
    struct Panicky;

    impl Plugin for Panicky {
        fn manifest(&self) -> Manifest {
            manifest("panicky")
        }
        fn tools(&self) -> Vec<ToolSpec> {
            vec![spec("panicky_boom")]
        }
        fn call_tool(&self, _: &Ctx, _: &ToolCall, _: &str, _: &Value) -> ToolOutcome {
            panic!("call_tool")
        }
        fn tasks(&self) -> Vec<Task> {
            panic!("tasks")
        }
    }

    /// Panics while it is being registered.
    struct PanicsAtBoot;

    impl Plugin for PanicsAtBoot {
        fn manifest(&self) -> Manifest {
            manifest("atboot")
        }
        fn tools(&self) -> Vec<ToolSpec> {
            panic!("tools")
        }
    }

    #[test]
    fn a_panicking_plugin_is_contained() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(
            home.path(),
            vec![
                Arc::new(PanicsAtBoot),
                Arc::new(Panicky),
                declares("hello", &["hello_echo"], &[]),
            ],
        );
        assert_eq!(
            ids(&reg),
            ["panicky", "hello"],
            "a boot panic skips the plugin"
        );

        // tasks() panics on every start, at boot and on enable: no task,
        // no poisoned state, and the toggle still answers.
        let e = reg.entry("panicky").unwrap();
        reg.start_tasks(e);
        reg.set_enabled(e, false).unwrap();
        reg.set_enabled(e, true).unwrap();
        assert!(e.state().enabled);
        assert!(
            e.state()
                .running
                .as_ref()
                .is_some_and(|(_, h)| h.is_empty())
        );

        // call_tool panics: a refusal, twice over, and the other plugin's
        // tool still answers after it.
        let tools = tools_for(reg);
        for _ in 0..2 {
            match tools.call("panicky_boom", &json!({})) {
                ToolOutcome::Denied(why) => assert!(why.contains("failed"), "{why}"),
                other => panic!("{other:?}"),
            }
        }
        assert!(matches!(
            tools.call("hello_echo", &json!({})),
            ToolOutcome::Ok(_)
        ));
    }

    /// Its one task ignores `Stop` and logs until `release` is set; each
    /// run's task is numbered, and counts the writes refused to it.
    struct Stubborn {
        release: Arc<AtomicBool>,
        runs: Arc<AtomicUsize>,
        refused: Arc<AtomicUsize>,
    }

    impl Plugin for Stubborn {
        fn manifest(&self) -> Manifest {
            manifest("stubborn")
        }
        fn log_kinds(&self) -> Vec<String> {
            vec!["stubborn.tick".into()]
        }
        fn tasks(&self) -> Vec<Task> {
            let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
            let (release, refused) = (self.release.clone(), self.refused.clone());
            vec![Box::new(move |ctx: Ctx, _stop: Stop| {
                while !release.load(Ordering::SeqCst) {
                    if ctx.log("s", "stubborn.tick", json!({"run": run})).is_err() {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })]
        }
    }

    /// A task that never looks at its `Stop`: the disable still silences
    /// it, the enable is a 409 until it returns, and after that exactly one
    /// run writes.
    #[test]
    fn a_task_that_ignores_stop_is_silenced_and_never_runs_twice() {
        let home = tempfile::tempdir().unwrap();
        let written = Arc::new(Mutex::new(Vec::<u64>::new()));
        let (release, runs, refused) = Default::default();
        let plugin = Arc::new(Stubborn {
            release: Arc::clone(&release),
            runs: Arc::clone(&runs),
            refused: Arc::clone(&refused),
        });
        let sink = written.clone();
        let mut reg = Registry::new(
            home.path(),
            vec![plugin],
            &|_, _| Arc::new(NoHost),
            Arc::new(move |_: &str, _: &str, data: Value| {
                sink.lock().unwrap().push(data["run"].as_u64().unwrap());
                Ok(())
            }),
        );
        reg.stop_wait = Duration::from_millis(100);
        let e = reg.entry("stubborn").unwrap();
        reg.start_tasks(e);
        std::thread::sleep(Duration::from_millis(30));

        reg.set_enabled(e, false).unwrap();
        let seen = written.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            written.lock().unwrap().len(),
            seen,
            "the stale run still wrote"
        );
        assert!(refused.load(Ordering::SeqCst) > 0);

        let (status, why) = reg.set_enabled(e, true).unwrap_err();
        assert_eq!(status, 409, "{why}");
        assert!(!e.state().enabled);
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "no second run beside the first"
        );

        release.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while e.state().still_stopping() {
            assert!(Instant::now() < deadline, "the stale task never returned");
            std::thread::sleep(Duration::from_millis(5));
        }
        release.store(false, Ordering::SeqCst);
        reg.set_enabled(e, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while written.lock().unwrap().len() < seen + 5 {
            assert!(Instant::now() < deadline, "the new run never wrote");
            std::thread::sleep(Duration::from_millis(5));
        }
        let after: Vec<u64> = written.lock().unwrap()[seen..].to_vec();
        assert!(after.iter().all(|run| *run == 2), "{after:?}");
        release.store(true, Ordering::SeqCst);
        reg.set_enabled(e, false).unwrap();
    }

    #[test]
    fn a_failed_save_leaves_the_plugin_as_it_was_and_no_temporary_file() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![declares("hello", &[], &[])]);
        let e = reg.entry("hello").unwrap();
        // A folder where state.json belongs: the rename over it fails.
        std::fs::create_dir_all(home.path().join("plugins").join(STATE_FILE)).unwrap();
        assert!(reg.set_enabled(e, false).is_err());
        assert!(e.state().enabled, "the flag stays as it was");
        let left: Vec<_> = std::fs::read_dir(home.path().join("plugins"))
            .unwrap()
            .filter_map(|d| d.ok())
            .filter(|d| d.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_toggle_keeps_a_disabled_id_this_build_lacks() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("plugins").join(STATE_FILE);
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, r#"{"disabled": ["bots"]}"#).unwrap();
        let reg = registry_of(home.path(), vec![declares("hello", &[], &[])]);
        let e = reg.entry("hello").unwrap();
        reg.set_enabled(e, false).unwrap();
        assert_eq!(read_disabled(home.path()), ["hello", "bots"]);
        reg.set_enabled(e, true).unwrap();
        assert_eq!(read_disabled(home.path()), ["bots"]);
    }

    #[test]
    fn posted_settings_merge_over_the_stored_ones() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![declares("hello", &[], &[])]);
        let q = BTreeMap::new;
        let post = |body: Value| {
            handle(
                &reg,
                "POST",
                &["plugins", "hello", "settings"],
                q(),
                body.to_string().into_bytes(),
            )
        };
        assert_eq!(post(json!({"a": 10})).status, 200);
        let answered = post(json!({"b": 20}));
        assert_eq!(answered.status, 200);
        let merged: Value = serde_json::from_slice(&answered.body).unwrap();
        assert_eq!(merged, json!({"a": 10, "b": 20}));
        let stored =
            std::fs::read_to_string(home.path().join("plugins/hello/settings.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            json!({"a": 10, "b": 20})
        );
    }

    /// A plugin task writing into an idle session while it is deleted:
    /// whichever lands first, `runs/<id>` stays gone.
    #[test]
    fn a_plugin_write_racing_a_delete_never_brings_the_folder_back() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let host = Arc::new(AppHost::unowned(&state));
        for round in 0..300 {
            let id = state
                .sessions
                .create_session("work", None, &[], None, "session", None, None)
                .unwrap();
            let writer = {
                let (host, id) = (host.clone(), id.clone());
                std::thread::spawn(move || {
                    for n in 0..100_000 {
                        if host.append(&id, "hello.x", json!({"n": n})).is_err() {
                            return;
                        }
                    }
                })
            };
            std::thread::sleep(Duration::from_millis(1 + round % 3));
            state
                .sessions
                .tombstone(std::slice::from_ref(&id), crate::session::Force::Turns)
                .unwrap();
            state.sessions.remove_folder(&id);
            writer.join().unwrap();
            assert!(
                !home.path().join("runs").join(&id).exists(),
                "round {round}: the folder came back"
            );
        }
    }

    /// A session with a log, its host, and a runtime for `wait_on`.
    fn waiting_session() -> (tempfile::TempDir, Arc<ServeState>, AppHost, String) {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let host = AppHost::unowned(&state);
        let id = state
            .sessions
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        (home, state, host, id)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    /// A receiver that lagged past the item it waits for reads on from its
    /// last offset and finds it: here the wanted item lands after the first
    /// read (a snapshot taken before it) and is dropped from the channel
    /// under a flood.
    #[test]
    fn a_lagged_wait_finds_its_item_by_reading_on_from_its_offset() {
        let (_home, state, host, id) = waiting_session();
        let dir = state.home.join("runs").join(&id);
        let rx = state.sessions.sender(&id).subscribe();
        let snapshot = log::read_from(&dir, 0).unwrap();
        assert_eq!(snapshot.2, 0);
        let after = snapshot.0.len();
        host.append(&id, "hello.wanted", json!({})).unwrap();
        // More than the channel holds: the wanted item is dropped unseen.
        for n in 0..1100 {
            host.append(&id, "hello.noise", json!({"n": n})).unwrap();
        }
        let read = |offset: u64| match offset {
            0 => Ok(snapshot.clone()),
            _ => log::read_from(&dir, offset),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            wait_on(
                &runtime(),
                rx,
                &read,
                &|| false,
                after,
                &["hello.wanted".to_string()],
                deadline,
                &Stop::new()
            ),
            Wait::Found {
                index: after,
                item: json!({"item": "hello.wanted", "data": {}, "seq": 2})
            }
        );
    }

    /// A wait's index is the item's index in the array
    /// `session_log` (and `GET /sessions/{id}`) returns, where a run of
    /// deltas is one item.
    #[test]
    fn a_wait_index_counts_a_run_of_deltas_as_one_item() {
        let (_home, state, host, id) = waiting_session();
        let dir = state.home.join("runs").join(&id);
        for text in ["a", "b", "c"] {
            log::append_item(&dir, "text.delta", json!({"text": text})).unwrap();
        }
        host.append(&id, "hello.wanted", json!({})).unwrap();
        let seen = host.session_log(&id).unwrap();
        let want = seen
            .iter()
            .position(|i| i["item"] == "hello.wanted")
            .unwrap();
        let rx = state.sessions.sender(&id).subscribe();
        let read = |offset: u64| log::read_from(&dir, offset);
        let deadline = Instant::now() + Duration::from_secs(5);
        let found = wait_on(
            &runtime(),
            rx,
            &read,
            &|| false,
            0,
            &["hello.wanted".to_string()],
            deadline,
            &Stop::new(),
        );
        let Wait::Found { index, item } = found else {
            panic!("{found:?}");
        };
        assert_eq!(index, want, "the index the client's array gives it");
        assert_eq!(item["item"], seen[want]["item"]);
        assert_eq!(item["seq"], seen[want]["seq"]);

        // A wait on the delta kind answers the merged item at its index.
        let rx = state.sessions.sender(&id).subscribe();
        let found = wait_on(
            &runtime(),
            rx,
            &read,
            &|| false,
            0,
            &["text.delta".to_string()],
            deadline,
            &Stop::new(),
        );
        let run = seen.iter().position(|i| i["item"] == "text.delta").unwrap();
        assert_eq!(
            found,
            Wait::Found {
                index: run,
                item: seen[run].clone()
            }
        );
    }

    /// A whole line that never parses is passed over: the wait reads on past
    /// it and finds the item after it, never rereading the same offset.
    #[test]
    fn a_wait_moves_past_a_line_that_never_parses() {
        let (_home, state, host, id) = waiting_session();
        let dir = state.home.join("runs").join(&id);
        let rx = state.sessions.sender(&id).subscribe();
        let after = host.session_log(&id).unwrap().len();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not json").unwrap();
        std::io::Write::write_all(&mut f, &[10]).unwrap();
        drop(f);
        host.append(&id, "hello.wanted", json!({})).unwrap();
        let reads = Mutex::new(0usize);
        let read = |offset: u64| {
            *reads.lock().unwrap() += 1;
            log::read_from(&dir, offset)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            wait_on(
                &runtime(),
                rx,
                &read,
                &|| false,
                after,
                &["hello.wanted".to_string()],
                deadline,
                &Stop::new(),
            ),
            Wait::Found {
                index: after,
                item: json!({"item": "hello.wanted", "data": {}, "seq": 2})
            }
        );
        assert_eq!(*reads.lock().unwrap(), 1);
    }

    /// A turn and a plugin writing one session at once,
    /// a thousand items, reach a subscriber in `seq` order with no gap, as
    /// each is sent under the log's writer lock.
    #[test]
    fn a_turn_and_a_plugin_writing_at_once_broadcast_in_seq_order() {
        let (_home, state, _host, id) = waiting_session();
        let dir = state.home.join("runs").join(&id);
        let mut rx = state.sessions.sender(&id).subscribe();
        let first = log::last_seq(&dir) + 1;
        let turn = {
            let (dir, sessions, id) = (dir.clone(), state.sessions.clone(), id.clone());
            std::thread::spawn(move || {
                for n in 0..500 {
                    crate::turn::record(&dir, &sessions, &id, "text.delta", json!({"n": n}));
                }
            })
        };
        let plugin = {
            let (host, id) = (AppHost::unowned(&state), id.clone());
            std::thread::spawn(move || {
                for n in 0..500 {
                    host.append(&id, "hello.noise", json!({"n": n})).unwrap();
                }
            })
        };
        turn.join().unwrap();
        plugin.join().unwrap();
        let mut seqs = Vec::new();
        while let Ok(event) = rx.try_recv() {
            seqs.push(event.seq);
        }
        let want: Vec<u64> = (first..first + 1000).collect();
        assert_eq!(seqs, want);
    }

    /// A wait reads the log from its start once, and after that reads on
    /// only from where it stopped, once a wanted kind arrives: the noise
    /// before it costs no read.
    #[test]
    fn a_wait_reads_the_log_once_and_then_only_what_was_appended() {
        let (_home, state, host, id) = waiting_session();
        let dir = state.home.join("runs").join(&id);
        let rx = state.sessions.sender(&id).subscribe();
        let after = host.session_log(&id).unwrap().len();
        let reads = Mutex::new(Vec::<u64>::new());
        let read = |offset: u64| {
            reads.lock().unwrap().push(offset);
            log::read_from(&dir, offset)
        };
        let writer = {
            let (host, id) = (AppHost::unowned(&state), id.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                for n in 0..20 {
                    host.append(&id, "hello.noise", json!({"n": n})).unwrap();
                }
                host.append(&id, "hello.wanted", json!({})).unwrap();
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let found = wait_on(
            &runtime(),
            rx,
            &read,
            &|| false,
            after,
            &["hello.wanted".to_string()],
            deadline,
            &Stop::new(),
        );
        writer.join().unwrap();
        assert_eq!(
            found,
            Wait::Found {
                index: after + 20,
                item: json!({"item": "hello.wanted", "data": {}, "seq": 22})
            }
        );
        let reads = reads.lock().unwrap();
        assert_eq!(reads.iter().filter(|o| **o == 0).count(), 1, "{reads:?}");
        assert_eq!(reads.len(), 2, "one read on, at the wanted item: {reads:?}");
    }

    #[test]
    fn concurrent_settings_posts_keep_every_key() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![declares("hello", &[], &[])]);
        std::thread::scope(|scope| {
            for who in ["x", "y", "z"] {
                let reg = &reg;
                scope.spawn(move || {
                    for n in 0..40 {
                        let body = json!({format!("{who}{n}"): n}).to_string();
                        let answered = handle(
                            reg,
                            "POST",
                            &["plugins", "hello", "settings"],
                            BTreeMap::new(),
                            body.into_bytes(),
                        );
                        assert_eq!(answered.status, 200);
                    }
                });
            }
        });
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join("plugins/hello/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored.as_object().unwrap().len(), 120);
    }

    /// Its settings check panics.
    struct BadCheck;

    impl Plugin for BadCheck {
        fn manifest(&self) -> Manifest {
            manifest("badcheck")
        }
        fn check_settings(&self, _: &Value) -> Result<(), String> {
            panic!("check_settings")
        }
    }

    #[test]
    fn a_panicking_settings_check_is_a_500_and_stores_nothing() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![Arc::new(BadCheck)]);
        let answered = handle(
            &reg,
            "POST",
            &["plugins", "badcheck", "settings"],
            BTreeMap::new(),
            br#"{"a": 1}"#.to_vec(),
        );
        assert_eq!(answered.status, 500);
        assert!(!home.path().join("plugins/badcheck/settings.json").exists());
    }

    #[test]
    fn an_unknown_plugin_and_a_non_object_setting_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![declares("sloppy", &[], &[])]);
        let q = BTreeMap::new;
        assert_eq!(
            handle(&reg, "GET", &["plugins", "nope", "x"], q(), vec![]).status,
            404
        );
        assert_eq!(
            handle(
                &reg,
                "POST",
                &["plugins", "sloppy", "settings"],
                q(),
                b"[1]".to_vec()
            )
            .status,
            400
        );
        assert_eq!(
            handle(&reg, "GET", &["plugins", "sloppy", "ui"], q(), vec![]).status,
            404
        );
    }

    /// A plugin answering 200 to every request that reaches it.
    struct Answers;

    impl Plugin for Answers {
        fn manifest(&self) -> Manifest {
            manifest("answers")
        }
        fn handle(&self, _: &Ctx, _: &Request) -> Response {
            Response::json(200, json!({}))
        }
    }

    /// `enable`, `disable`, `settings` and `ui/` are the host's under every
    /// method, so a plugin never answers one of them in the host's place.
    #[test]
    fn the_host_names_never_reach_the_plugin_whatever_the_method() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![Arc::new(Answers)]);
        let at = |method: &str, rest: &[&str]| {
            let segments: Vec<&str> = ["plugins", "answers"].iter().chain(rest).copied().collect();
            handle(&reg, method, &segments, BTreeMap::new(), vec![]).status
        };
        assert_eq!(at("GET", &["own"]), 200);
        for (method, rest) in [
            ("GET", &["enable"][..]),
            ("PUT", &["disable"]),
            ("PUT", &["settings"]),
            ("POST", &["ui", "plugin.js"]),
            ("GET", &["ui"]),
        ] {
            assert_eq!(at(method, rest), 404, "{method} {rest:?}");
        }
    }

    /// A plugin answering the status its path names, with the content type
    /// its `ct` query names.
    struct Statuses;

    impl Plugin for Statuses {
        fn manifest(&self) -> Manifest {
            manifest("statuses")
        }
        fn handle(&self, _: &Ctx, req: &Request) -> Response {
            Response::new(
                req.path.parse().unwrap(),
                req.query.get("ct").cloned().unwrap_or_default(),
                b"x".to_vec(),
            )
        }
    }

    /// 401 is the token check's, a status outside 200..=599 writes a bad
    /// status line, and a control character in the type splits the headers:
    /// none of the three reaches the wire as the plugin chose it.
    #[test]
    fn a_plugin_status_or_content_type_the_wire_cannot_carry_is_replaced() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_of(home.path(), vec![Arc::new(Statuses)]);
        let at = |status: &str, ct: &str| {
            let query = BTreeMap::from([("ct".to_string(), ct.to_string())]);
            handle(&reg, "GET", &["plugins", "statuses", status], query, vec![])
        };
        for status in ["401", "0", "101", "199", "600", "1000"] {
            let r = at(status, "text/plain");
            assert_eq!(r.status, 502, "{status}");
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            assert!(
                body["error"].as_str().unwrap().contains("statuses"),
                "{body}"
            );
        }
        for status in ["200", "403", "404", "503"] {
            assert_eq!(
                at(status, "text/plain").status,
                status.parse::<u16>().unwrap()
            );
        }
        let split = at("200", "text/plain\r\nSet-Cookie: a=b");
        assert_eq!(split.content_type, "application/octet-stream");
        assert_eq!(at("200", "text/plain").content_type, "text/plain");
    }

    /// Every change is checked against what the next turn will start with:
    /// a turn open in the log (here a crash's; a running one reads alike)
    /// counts as ended, so an agent set to none meanwhile refuses a new
    /// cap; a `*` cap caps nothing, so it lets the agent go.
    #[test]
    fn a_change_is_checked_against_the_next_turns_agent_and_cap() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let host = AppHost::unowned(&state);
        let id = state
            .sessions
            .create_agent_session(
                "work",
                None,
                &[],
                json!({"path": "bot.md", "tool_scope": null}),
            )
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        log::append_item(&dir, "user", json!({"text": "cut short by a crash"})).unwrap();
        let cap = |scope: &str| ScopeChange::Set(vec![scope.to_string()]);

        assert_eq!(host.set_session_agent(&id, None), Ok(()));
        assert_eq!(
            host.set_session_tools(&id, Vec::new(), cap("Read")),
            Err("a tool_scope needs an agent".into())
        );
        assert_eq!(host.set_session_agent(&id, Some("bot.md".into())), Ok(()));
        assert_eq!(host.set_session_tools(&id, Vec::new(), cap("Read")), Ok(()));
        assert!(host.set_session_agent(&id, None).is_err());
        assert_eq!(host.set_session_tools(&id, Vec::new(), cap("*")), Ok(()));
        assert_eq!(host.set_session_agent(&id, None), Ok(()));
    }

    /// A plugin whose tool waits for the test, then starts a turn in its
    /// calling session.
    struct Late {
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Plugin for Late {
        fn manifest(&self) -> Manifest {
            manifest("late")
        }
        fn tools(&self) -> Vec<ToolSpec> {
            vec![spec("late_go")]
        }
        fn call_tool(&self, ctx: &Ctx, call: &ToolCall, _: &str, _: &Value) -> ToolOutcome {
            let _ = self.entered.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv();
            match ctx
                .host()
                .start_turn(&call.session, "hi", &TurnOptions::default())
            {
                Ok(()) => ToolOutcome::Ok(json!({})),
                Err(e) => ToolOutcome::Denied(e),
            }
        }
    }

    /// A tool call past the enabled check when its plugin is disabled may
    /// still try to start a turn: the host refuses it, so no turn escapes
    /// the disable's sweep.
    #[test]
    fn a_turn_a_tool_call_starts_after_its_plugins_disable_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let plugin: Arc<dyn Plugin> = Arc::new(Late {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        });
        let host = |id: &str, open: Arc<Mutex<bool>>| -> Arc<dyn Host> {
            Arc::new(AppHost {
                state: state.clone(),
                plugin: id.to_string(),
                open,
            })
        };
        let mut reg = Registry::new(
            home.path(),
            vec![plugin],
            &host,
            Arc::new(|_: &str, _: &str, _| Ok(())),
        );
        reg.sessions = Some(state.sessions.clone());
        let reg = Arc::new(reg);
        let id = state
            .sessions
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        let tools = tools_in(Some(reg.clone()), &id, Path::new("."));
        let call = std::thread::spawn(move || tools.call("late_go", &json!({})));

        entered.recv().unwrap();
        reg.set_enabled(reg.entry("late").unwrap(), false).unwrap();
        release.send(()).unwrap();
        match call.join().unwrap() {
            ToolOutcome::Denied(e) => assert_eq!(e, "the late plugin is disabled"),
            other => panic!("{other:?}"),
        }
        assert!(!state.sessions.is_running(&id));
    }

    /// A plugin starting a turn the moment it reads the last `turn.done`,
    /// before that turn's thread ended it, waits for the end and starts,
    /// as `POST .../turns` does.
    #[test]
    fn a_plugin_turn_started_on_a_logged_turn_done_waits_for_the_end() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let host = AppHost {
            state: state.clone(),
            plugin: "late".to_string(),
            open: Arc::new(Mutex::new(true)),
        };
        let id = state
            .sessions
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        state.sessions.mark_ending(&id);
        let (sessions, ended) = (state.sessions.clone(), id.clone());
        let owner = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            sessions.finish_turn(&ended);
        });
        assert_eq!(
            host.start_turn(&id, "next", &TurnOptions::default()),
            Ok(())
        );
        owner.join().unwrap();
    }

    /// A decide waiting for its park when its plugin is disabled answers
    /// 404 and resumes nothing: the gate is read again after the wait and
    /// held across the resume, as `start_turn` holds it.
    #[test]
    fn a_decide_waiting_on_its_park_is_refused_once_its_plugin_is_disabled() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let open = Arc::new(Mutex::new(true));
        let host = AppHost {
            state: state.clone(),
            plugin: "p".to_string(),
            open: open.clone(),
        };
        let id = state
            .sessions
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        state.sessions.mark_driven("p", &id);
        assert!(state.sessions.try_start_turn(&id));
        let dir = state.home.join("runs").join(&id);
        log::append_item(&dir, "approval.needed", json!({"tool_call_id": "c1"})).unwrap();
        let waiting = std::thread::spawn(move || host.decide_as(&id, "c1", true, None));
        std::thread::sleep(Duration::from_millis(300));
        *open.lock().unwrap() = false;
        let started = Instant::now();
        assert_eq!(
            waiting.join().unwrap().map_err(|(status, _)| status),
            Err(404)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let items = log::read(&dir).unwrap();
        assert!(!items.iter().any(|i| i["item"] == "decision"), "{items:?}");
    }

    /// A child agent's park under a session one plugin drives is refused
    /// to every other plugin with a 403, as `POST /plugins/{id}/decide`
    /// answers it.
    #[test]
    fn another_plugin_never_decides_a_child_of_a_session_it_did_not_drive() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let s = &state.sessions;
        let root = s
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        let child = s
            .create_session("work", None, &[], Some(&root), "agent", None, None)
            .unwrap();
        s.mark_driven("p", &root);
        let other = AppHost {
            state: state.clone(),
            plugin: "q".to_string(),
            open: Arc::new(Mutex::new(true)),
        };
        assert_eq!(
            other
                .decide_as(&child, "c1", true, None)
                .map_err(|(status, _)| status),
            Err(403)
        );
    }

    /// A child agent at any depth under a session a plugin drives is
    /// driven by it too, and a session outside that lineage is not.
    #[test]
    fn a_plugin_drives_every_descendant_of_a_session_it_drives() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let s = &state.sessions;
        let root = s
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        let child = s
            .create_session("work", None, &[], Some(&root), "agent", None, None)
            .unwrap();
        let grandchild = s
            .create_session("work", None, &[], Some(&child), "agent", None, None)
            .unwrap();
        let other = s
            .create_session("work", None, &[], None, "session", None, None)
            .unwrap();
        s.mark_driven("p", &root);
        assert!(s.drives("p", &grandchild));
        assert!(s.drives("p", &child));
        assert!(!s.drives("q", &grandchild), "another plugin's");
        assert!(!s.drives("p", &other), "outside the lineage");
        s.mark_driven("p", &child);
        let sibling = s
            .create_session("work", None, &[], Some(&other), "agent", None, None)
            .unwrap();
        assert!(!s.drives("p", &sibling));
    }

    /// An enable and a disable of one plugin never interleave: whichever
    /// runs last decides, and the plugin's turn gate always agrees with it.
    #[test]
    fn an_enable_racing_a_disable_leaves_the_gate_agreeing_with_the_state() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_of(home.path(), vec![declares("hello", &[], &[])]));
        let e = reg.entry("hello").unwrap();
        for round in 0..200 {
            let first = round % 2 == 0;
            std::thread::scope(|scope| {
                scope.spawn(|| reg.set_enabled(e, first));
                scope.spawn(|| reg.set_enabled(e, !first));
            });
            let enabled = e.state().enabled;
            assert_eq!(*e.open.lock().unwrap(), enabled, "round {round}");
        }
    }

    /// An agent set to none and a cap set at once never both stand.
    #[test]
    fn an_agent_and_a_cap_set_at_once_never_leave_a_cap_without_an_agent() {
        let home = tempfile::tempdir().unwrap();
        let state = crate::serve::delete_tests::state(home.path());
        let host = AppHost::unowned(&state);
        let id = state
            .sessions
            .create_agent_session(
                "work",
                None,
                &[],
                json!({"path": "bot.md", "tool_scope": null}),
            )
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        for round in 0..50 {
            std::thread::scope(|scope| {
                scope.spawn(|| host.set_session_agent(&id, None));
                scope.spawn(|| {
                    host.set_session_tools(&id, Vec::new(), ScopeChange::Set(vec!["Read".into()]))
                });
            });
            let items = log::read(&dir).unwrap();
            let (path, scope) = crate::turn::next_turn_agent(&items);
            assert!(path.is_some() || scope.is_null(), "round {round}");
            host.set_session_tools(&id, Vec::new(), ScopeChange::Clear)
                .unwrap();
            host.set_session_agent(&id, Some("bot.md".into())).unwrap();
        }
    }
}

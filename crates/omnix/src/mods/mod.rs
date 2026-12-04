//! Mods (`docs/omnix.md` 4.18, ADR-49): Claude Code's function hook
//! modules, run in Omnix unchanged wherever Omnix raises the event.
//!
//! A mod is a folder with `.claude-plugin/plugin.json`, `hooks/hooks.json`
//! naming one module, and the module exporting `register(on, options)`.
//! Every loaded mod runs on one dedicated thread (`Host::start`), each in its
//! own QuickJS runtime (`runtime`), its TypeScript and JSX transpiled in
//! process (`transpile`). The loop and the hook runner post a dispatch to
//! that thread and wait (`Host::dispatch`); the hooks run as an ordered chain
//! (`chain`), the `user` tier in front of the settings hooks, each hook
//! `($, e, next)` with `e` frozen and `next(e)` running the hooks beneath and
//! then the engine. No mod code runs under a host lock, and none on the
//! caller's thread.

pub mod chain;
pub mod events;
pub mod loader;
mod ops;
mod runtime;
pub mod test;
pub mod tools;
pub mod transpile;
pub mod types;
pub mod ui;
pub mod validate;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::{Value, json};

pub use chain::ModInfo;
pub use ops::{BUILT_IN_COMMANDS, ProcessRun, process_run};

/// A command's `presentation` for a client of `surface`, `columns` wide:
/// `isFullscreen` on a terminal, and always `columns`, as Claude Code's
/// `CommandPresentation` requires: a terminal's own (80 when it sent none,
/// the width its drawings get), 80 elsewhere.
pub(crate) fn presentation(surface: &str, columns: Option<u64>) -> serde_json::Value {
    let columns = columns.filter(|_| surface == "terminal").unwrap_or(80);
    serde_json::json!({"isFullscreen": surface == "terminal", "columns": columns})
}

/// A dispatch's hook budget: a hook's own code, `$.clock` waits included,
/// with the clock stopped while a `next` or another `$` call is in flight.
pub const BUDGET: Duration = Duration::from_secs(10);
/// A `.catch` handler's budget.
pub const CATCH_BUDGET: Duration = Duration::from_secs(1);

/// Where a dispatch belongs: the session it is raised for (none for a
/// server wide one, a timer's), and that session's folder, which picks the
/// project scope's mods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    /// The session's id; `None` for a server wide dispatch.
    pub session: Option<String>,
    /// The session's folder.
    pub cwd: Option<PathBuf>,
}

impl Scope {
    /// The scope of session `id` in `cwd`.
    pub fn session(id: impl Into<String>, cwd: impl Into<PathBuf>) -> Scope {
        Scope {
            session: Some(id.into()),
            cwd: Some(cwd.into()),
        }
    }
}

/// One line the engine reports (`docs/omnix.md` 4.18's reporting lines):
/// always to the process's stderr (`<home>/logs/serve.log` for a server the
/// desktop started, the terminal for one started by hand), and to the
/// session's transcript as a dim notice when `transcript` is set, which is
/// while a `--mod-dir` is loaded.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// The mod the line is about (`mods` for the engine itself).
    pub r#mod: String,
    /// The session the dispatch belonged to, when one did.
    pub session: Option<String>,
    /// The line as written.
    pub line: String,
    /// Whether it also goes to the session's transcript.
    pub transcript: bool,
}

/// Where the engine's notices go.
pub type NoticeSink = Arc<dyn Fn(&Notice) + Send + Sync>;

/// What the mods thread starts with.
#[derive(Clone)]
pub struct Config {
    /// `--mod-dir` and `OMNIX_MOD_DIRS`: each a mod folder, or a folder of
    /// them, loaded first and hot reloaded.
    pub dev_dirs: Vec<PathBuf>,
    /// Omnix's home: user scope mods under `<home>/mods/<name>/`, their
    /// `state.json` toggle and each mod's `$.store` file.
    pub home: Option<PathBuf>,
    /// Where every report line goes.
    pub notices: NoticeSink,
    /// A hook's budget per dispatch (`BUDGET`), also any other entry's.
    pub budget: Duration,
    /// A `.catch` handler's (`CATCH_BUDGET`).
    pub catch_budget: Duration,
    /// Whether loaded folders are polled for changes every 500 ms.
    pub reload: bool,
    /// The server's own answers to the calls on `$` only it can make
    /// (`Ops`); `None` rejects them.
    pub ops: Option<Arc<dyn Ops>>,
    /// Where the `mod.*` frames go (`GET /events`): `{event, data,
    /// surface}`, `surface` naming the one surface a `mod.ui` frame is for.
    pub frames: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

/// The calls on `$` a host answers with its sessions (`events::HOST_OPS`):
/// part of the `session` noun, `tool.list`, the call forms of `tool.call`,
/// `tool.check`, `prompt.submit` and `agent.spawn`, `turn.abort`,
/// `model.complete`, `agent.list`, `settings.read` and `process.run`. Each
/// runs on a worker thread of its own, never the mods thread, with `scope`
/// the session the dispatch belongs to; a dispatch it raises is known to lie
/// beneath the call, so the calling hook is skipped there.
pub trait Ops: Send + Sync {
    fn call(&self, op: &str, e: &Value, scope: &Scope) -> Result<Value, String>;
}

impl Config {
    /// The defaults with `dev_dirs` and `home`, notices to stderr.
    pub fn new(dev_dirs: Vec<PathBuf>, home: Option<PathBuf>) -> Config {
        Config {
            dev_dirs,
            home,
            notices: Arc::new(|n: &Notice| eprintln!("{}", n.line)),
            budget: BUDGET,
            catch_budget: CATCH_BUDGET,
            reload: true,
            ops: None,
            frames: None,
        }
    }
}

/// The project mods of a folder (`<cwd>/.claude/mods/<name>/`) and their
/// trust hash.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectMods {
    /// The folder, the trust store's key.
    pub root: String,
    /// The sha256 over every project mod's manifest and module files.
    pub hash: String,
    /// `{name, version, path}` each, for the trust card.
    pub mods: Vec<Value>,
}

/// `path` resolved through every link and `..`, without Windows' verbatim
/// prefix on a drive path: one folder is one trust key however a session,
/// `omnix run` or `omnix mods trust` spelled it (`C:/x` and `C:\\x` alike).
pub fn plain_canonical(path: &std::path::Path) -> PathBuf {
    let Ok(found) = std::fs::canonicalize(path) else {
        return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    };
    plain(found)
}

/// `path` without Windows' verbatim prefix on a drive path (`\\?\C:\x` is
/// `C:\x`); a verbatim UNC path, or any other, is kept.
pub fn plain(path: PathBuf) -> PathBuf {
    let stripped = match path.to_string_lossy().strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => Some(PathBuf::from(rest)),
        _ => None,
    };
    stripped.unwrap_or(path)
}

/// The project mods of `cwd`, `None` when it has none.
pub fn project_mods(cwd: &std::path::Path) -> Option<ProjectMods> {
    use sha2::{Digest, Sha256};
    let folders = loader::scan(&cwd.join(".claude").join("mods"));
    if folders.is_empty() {
        return None;
    }
    let mut digest = Sha256::new();
    let mut mods = Vec::new();
    for folder in &folders {
        let manifest = loader::read_manifest(folder).unwrap_or_default();
        digest.update(
            folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        digest.update([0]);
        // Exactly what a module can load; a folder too large to read whole
        // gets a hash no trust ever matches (fail closed).
        let files = loader::hashed_files(folder).unwrap_or_else(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            digest.update(format!("over the cap {nanos}"));
            Vec::new()
        });
        for path in files {
            let rel = path
                .strip_prefix(folder)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            digest.update(rel.as_bytes());
            digest.update([0]);
            digest.update(std::fs::read(&path).unwrap_or_default());
            digest.update([0]);
        }
        mods.push(json!({
            "name": manifest.name,
            "version": manifest.version,
            "path": folder.to_string_lossy(),
        }));
    }
    let hash = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(ProjectMods {
        root: plain_canonical(cwd).display().to_string(),
        hash,
        mods,
    })
}

/// The dev folders `OMNIX_MOD_DIRS` names (the platform's path list).
pub fn env_mod_dirs() -> Vec<PathBuf> {
    std::env::var_os("OMNIX_MOD_DIRS")
        .map(|v| {
            std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// A message to the mods thread.
pub(crate) enum Msg {
    Dispatch {
        event: String,
        e: Value,
        scope: Scope,
        cause: Option<u64>,
        core: CoreSpec,
        reply: Sender<Reply>,
    },
    /// A caller's answer to `Reply::Core`.
    CoreDone {
        id: u64,
        result: Result<Value, String>,
    },
    /// A worker's answer to a call on `$` the engine sent off the thread.
    OpDone {
        id: u64,
        result: Result<Value, String>,
    },
    /// Work on the engine itself (list, reload, enable, disable).
    Admin(Box<dyn FnOnce(&mut chain::Engine) + Send>),
    Shutdown,
}

/// Who answers a dispatch once every hook passed it on.
pub(crate) enum CoreSpec {
    /// The engine answers this value.
    Fixed(Value),
    /// The caller computes it on its own thread (`Reply::Core`).
    Caller,
}

/// The mods thread's answer to a dispatch's caller.
pub(crate) enum Reply {
    /// Run the core on `e` and answer with `Msg::CoreDone { id }`.
    Core {
        id: u64,
        e: Value,
    },
    Done(Result<Value, String>),
}

thread_local! {
    /// The dispatch or op this thread is running the core of, so a
    /// dispatch it raises is known to lie beneath it (re-entry, the calling
    /// hook skipped).
    static CAUSE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` as the core of `cause`.
pub(crate) fn with_cause<R>(cause: u64, f: impl FnOnce() -> R) -> R {
    let previous = CAUSE.with(|c| c.replace(Some(cause)));
    let out = f();
    CAUSE.with(|c| c.set(previous));
    out
}

/// What every thread can read without the mods thread: which loaded mods
/// hook which events, so a call no mod hooks never waits on the thread.
#[derive(Default)]
pub(crate) struct Shared {
    pub summaries: RwLock<Vec<chain::Summary>>,
    /// The sessions `session.start` fired for, until they end.
    pub started: Mutex<Vec<Scope>>,
    /// What the mods registered with `$.tool.register` and
    /// `$.command.register`.
    pub tools: RwLock<Vec<Registered>>,
    pub commands: RwLock<Vec<Registered>>,
    /// The clients connected to `GET /events`, by connection.
    pub clients: Mutex<BTreeMap<u64, ui::Client>>,
    /// `tool.describe`'s answers, kept per session and tool.
    pub described: Mutex<std::collections::HashMap<(String, String), String>>,
    /// When the mods thread last went round its loop, in milliseconds since
    /// `EPOCH`: a caller waiting longer than `SILENT` past it stops
    /// waiting.
    pub beat: std::sync::atomic::AtomicU64,
}

/// A tool or command a mod registered: its own name and its spec as given.
#[derive(Debug, Clone, PartialEq)]
pub struct Registered {
    pub r#mod: String,
    pub name: String,
    pub spec: Value,
}

impl Registered {
    /// The name the model calls a registered tool by, `mcp__<mod>__<name>`.
    pub fn tool_name(&self) -> String {
        format!("mcp__{}__{}", self.r#mod, self.name)
    }
}

/// The environment `$.env.set` gave each session's children: session id to
/// name to value (`None` removes the name).
type SessionEnv =
    Mutex<std::collections::HashMap<String, std::collections::BTreeMap<String, Option<String>>>>;

static SESSION_ENV: std::sync::OnceLock<SessionEnv> = std::sync::OnceLock::new();

/// The variables `$.env.set` set (or removed, `None`) for the children
/// session `id` starts from now on (`tools::run_command`, `$.process.run`).
pub fn session_env(id: &str) -> Vec<(String, Option<String>)> {
    SESSION_ENV
        .get()
        .and_then(|m| {
            m.lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(id)
                .map(|vars| vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        })
        .unwrap_or_default()
}

pub(crate) fn set_session_env(id: &str, name: &str, value: Option<String>) {
    SESSION_ENV
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(id.to_string())
        .or_default()
        .insert(name.to_string(), value);
}

static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn now_ms() -> u64 {
    EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// How long the mods thread may go without turning its loop before a
/// caller takes it for gone and goes on without the hooks.
const SILENT: Duration = Duration::from_secs(30);

impl Shared {
    /// The mods thread went round its loop.
    pub fn beat(&self) {
        self.beat
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the thread has been silent past `SILENT`.
    fn silent(&self) -> bool {
        let last = self.beat.load(std::sync::atomic::Ordering::Relaxed);
        now_ms().saturating_sub(last) > SILENT.as_millis() as u64
    }
}

/// What a session's events reach: the mod set and the session's scope
/// (`conventions::hooks::Runner::with_mods`).
#[derive(Clone)]
pub struct Link {
    pub host: Arc<Host>,
    pub scope: Scope,
}

/// Each home's mod set (`install`).
type Registry = Mutex<Vec<(PathBuf, Arc<Host>)>>;

static REGISTRY: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();

/// Makes `host` the mod set of the server or run whose home is `home`, so
/// every runner built for it reaches the mods (`for_home`).
pub fn install(home: &std::path::Path, host: Arc<Host>) {
    let mut list = REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    list.retain(|(h, _)| h != home);
    list.push((home.to_path_buf(), host));
}

/// The mod set installed for `home`, if any.
pub fn for_home(home: &std::path::Path) -> Option<Arc<Host>> {
    REGISTRY
        .get()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(h, _)| h == home)
        .map(|(_, host)| host.clone())
}

/// What a caller's wait came to.
enum Waited {
    Reply(Reply),
    Stopped,
    Silent,
}

thread_local! {
    /// The set the mods thread on this thread beats for (`run_thread`).
    static BEATING: std::cell::RefCell<Option<Arc<Shared>>> = const { std::cell::RefCell::new(None) };
}

/// Beats the heartbeat of the mods thread running here, if any: every
/// entry into a runtime does, so a load spending many entries is never
/// taken for a silent thread.
pub(crate) fn beat_now() {
    BEATING.with(|b| {
        if let Some(shared) = b.borrow().as_ref() {
            shared.beat();
        }
    });
}

/// How many times a minute the mods thread starts again after a panic
/// before it stays down.
const RESTARTS: usize = 3;
const RESTART_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// The mods thread: the engine's loop, and on a panic a fresh engine over
/// the same messages, every mod loaded again, the fault reported once;
/// `$.state` carried over. Past `RESTARTS` a minute, or on a panic while
/// loading, it gives up: one line, then an engine with no mod.
fn run_thread(
    config: Config,
    shared: Arc<Shared>,
    (tx, rx): (Sender<Msg>, Receiver<Msg>),
    ready: Sender<()>,
) {
    BEATING.with(|b| *b.borrow_mut() = Some(shared.clone()));
    let mut ready = Some(ready);
    // When each panic struck, so a mod that panics at every load stops
    // the restarts (`RESTARTS` a minute) rather than spin.
    let mut panics: std::collections::VecDeque<std::time::Instant> = Default::default();
    // `$.state` lives for the server: a restart takes the failed engine's.
    let mut state: Option<ops::State> = None;
    // After giving up: an engine with no mod, so the routes still answer.
    let mut given_up = false;
    loop {
        let notices = config.notices.clone();
        let mut fresh = config.clone();
        if given_up {
            fresh.dev_dirs.clear();
            fresh.home = None;
        }
        let mut engine = chain::Engine::new(fresh, shared.clone(), tx.clone());
        if let Some(kept) = state.take() {
            engine.keep_state(kept);
        }
        let loading = std::cell::Cell::new(true);
        let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            engine.load_all();
            loading.set(false);
            engine.run(&rx, ready.take());
            engine.stopped()
        }));
        state = Some(engine.take_state());
        drop(engine);
        // A load that panicked never got to say it was ready.
        if let Some(r) = ready.take() {
            let _ = r.send(());
        }
        match turn {
            Ok(_) => return,
            Err(_) if given_up => return,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "no message".into());
                let now = std::time::Instant::now();
                panics.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
                panics.push_back(now);
                // A panic while loading would only strike again: no retry.
                if panics.len() > RESTARTS || loading.get() {
                    given_up = true;
                    // Stays down: nothing hooks any more, so no caller
                    // waits on a thread that is gone.
                    shared
                        .summaries
                        .write()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear();
                    shared
                        .tools
                        .write()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear();
                    shared
                        .commands
                        .write()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear();
                    let when = if loading.get() {
                        "while loading".to_string()
                    } else {
                        format!("{} times in a minute", panics.len())
                    };
                    notices(&Notice {
                        r#mod: "mods".into(),
                        session: None,
                        line: format!(
                            "mods: the mods thread failed {when} (panic: {message}); every mod stays off until the server starts again"
                        ),
                        transcript: true,
                    });
                    continue;
                }
                // The summaries stand: a dispatch meanwhile queues behind
                // the fresh engine's load, never past the hooks.
                notices(&Notice {
                    r#mod: "mods".into(),
                    session: None,
                    line: format!(
                        "mods: the mods thread failed (panic: {message}); every mod loads again"
                    ),
                    transcript: true,
                });
            }
        }
    }
}

/// The handle to a running mod set. Cloned through an `Arc`; dropping the
/// last one stops the thread.
pub struct Host {
    tx: Mutex<Sender<Msg>>,
    shared: Arc<Shared>,
    thread: std::thread::ThreadId,
    notices: NoticeSink,
}

impl Host {
    /// Loads every mod `config` names and starts the mods thread.
    pub fn start(config: Config) -> Arc<Host> {
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let engine_shared = shared.clone();
        let notices = config.notices.clone();
        let (ready, loaded) = mpsc::channel();
        shared.beat();
        let engine_tx = tx.clone();
        let handle = std::thread::Builder::new()
            .name("omnix-mods".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || run_thread(config, engine_shared, (engine_tx, rx), ready))
            .expect("the mods thread starts");
        // Every mod's admission has run before the first dispatch.
        let _ = loaded.recv_timeout(Duration::from_secs(60));
        Arc::new(Host {
            thread: handle.thread().id(),
            tx: Mutex::new(tx),
            shared,
            notices,
        })
    }

    fn send(&self, msg: Msg) -> bool {
        self.tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(msg)
            .is_ok()
    }

    /// Whether a mod that applies to `scope` hooks `event`.
    pub fn hooks(&self, event: &str, scope: &Scope) -> bool {
        self.shared
            .summaries
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|s| s.applies(scope) && s.hooks(event))
    }

    /// Raises `event` with `e` for `scope` and waits for the chain's answer.
    /// The engine's own answer, once every hook passed `e` on, is `core`
    /// run on this thread with what the hooks passed. When no mod hooks the
    /// event, `core` runs on `e` at once and the mods thread is never asked.
    pub fn dispatch(
        &self,
        event: &str,
        e: Value,
        scope: &Scope,
        core: &mut dyn FnMut(Value) -> Value,
    ) -> Result<Value, String> {
        if !self.hooks(event, scope) {
            return Ok(core(e));
        }
        if std::thread::current().id() == self.thread {
            return Err("a dispatch from the mods thread itself".into());
        }
        let (reply, rx) = mpsc::channel();
        let cause = CAUSE.with(std::cell::Cell::get);
        if !self.send(Msg::Dispatch {
            event: event.to_string(),
            e: e.clone(),
            scope: scope.clone(),
            cause,
            core: CoreSpec::Caller,
            reply,
        }) {
            return Ok(core(e));
        }
        let mut ran = false;
        loop {
            match self.wait(&rx) {
                Waited::Reply(Reply::Core { id, e }) => {
                    let result = with_cause(id, || core(e));
                    ran = true;
                    self.send(Msg::CoreDone {
                        id,
                        result: Ok(result),
                    });
                }
                Waited::Reply(Reply::Done(result)) => return result,
                Waited::Stopped => return Err("the mods thread stopped".into()),
                // A thread silent past `SILENT` is taken for gone: the call
                // goes on without its hooks, once, and says so.
                Waited::Silent if !ran => {
                    self.say_silent(event, scope);
                    return Ok(core(e));
                }
                Waited::Silent => {
                    self.say_silent(event, scope);
                    return Err("the mods thread stopped answering".into());
                }
            }
        }
    }

    /// The next reply, or why none will come: the thread stopped, or it has
    /// gone silent past `SILENT` (a busy thread beats at least every 250 ms
    /// and no mod code runs past its budget, so silence is a fault).
    fn wait(&self, rx: &Receiver<Reply>) -> Waited {
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(reply) => return Waited::Reply(reply),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Waited::Stopped,
                Err(mpsc::RecvTimeoutError::Timeout) if self.shared.silent() => {
                    return Waited::Silent;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn say_silent(&self, event: &str, scope: &Scope) {
        (self.notices)(&Notice {
            r#mod: "mods".into(),
            session: scope.session.clone(),
            line: format!(
                "mods: {event} ran without its hooks: the mods thread did not answer for {} s",
                SILENT.as_secs()
            ),
            transcript: true,
        });
    }

    /// Forgets session `id` (it was deleted or the server is stopping), so a
    /// reload raises no `session.start` for it.
    pub fn session_end(&self, id: &str) {
        self.shared
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|s| s.session.as_deref() != Some(id));
    }

    /// `dispatch` for an event the engine answers with `answer` itself (an
    /// observe only event, such as `turn.start`).
    pub fn observe(&self, event: &str, e: Value, scope: &Scope, answer: Value) -> Value {
        if !self.hooks(event, scope) {
            return answer;
        }
        let (reply, rx) = mpsc::channel();
        let cause = CAUSE.with(std::cell::Cell::get);
        if !self.send(Msg::Dispatch {
            event: event.to_string(),
            e,
            scope: scope.clone(),
            cause,
            core: CoreSpec::Fixed(answer.clone()),
            reply,
        }) {
            return answer;
        }
        loop {
            match self.wait(&rx) {
                Waited::Reply(Reply::Done(Ok(v))) => return v,
                Waited::Reply(Reply::Done(Err(_))) | Waited::Stopped => return answer,
                Waited::Silent => {
                    self.say_silent(event, scope);
                    return answer;
                }
                Waited::Reply(Reply::Core { id, e }) => {
                    self.send(Msg::CoreDone { id, result: Ok(e) });
                }
            }
        }
    }

    /// `session.start` for `scope`'s session, once per session in this
    /// process, before its first prompt: `{ cwd, surface, isInteractive }`,
    /// observed.
    pub fn session_start(&self, scope: &Scope, surface: &str, interactive: bool) {
        {
            let mut started = self
                .shared
                .started
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if started.contains(scope) {
                return;
            }
            started.push(scope.clone());
        }
        let cwd = scope.cwd.as_ref().map(|c| c.to_string_lossy().into_owned());
        let e = json!({"cwd": cwd, "surface": surface, "isInteractive": interactive});
        self.observe("session.start", e, scope, json!({"cwd": cwd}));
        // Its band and prompt hint draw on every connected client.
        self.later(|engine| engine.redraw_all(false));
    }

    /// The surface a session starting now is on (`session.start`'s
    /// `surface`): the terminal when only terminals are connected to `GET
    /// /events`, else the desktop.
    pub fn client_surface(&self) -> &'static str {
        chain::Engine::client_surface(&self.shared)
    }

    /// A client connected to `GET /events` on `surface` (a terminal
    /// `columns` wide): its id, and the frames it starts from (`mod.list`,
    /// every status, every drawing of its surface). Every site it shows is
    /// drawn for it if it is not yet.
    pub fn ui_connect(&self, surface: &str, columns: Option<u64>) -> (u64, Vec<Value>) {
        // One count for every thread: two clients never share an id.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.shared
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id,
                ui::Client {
                    surface: surface.to_string(),
                    columns,
                },
            );
        let surface = surface.to_string();
        let mut frames = vec![json!({"event": "mod.client", "data": {"id": id}})];
        frames.extend(
            self.admin(move |engine| engine.ui_connect(&surface, columns))
                .unwrap_or_default(),
        );
        (id, frames)
    }

    /// Client `id` left; drawings at a width no client draws at go.
    pub fn ui_disconnect(&self, id: u64) {
        self.shared
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.later(|engine| engine.prune_widths());
    }

    /// Client `id` is `columns` wide now (a terminal resized): what it
    /// shows is drawn at that width and sent to it alone. `false` for a
    /// client not connected.
    pub fn ui_resize(&self, id: u64, columns: u64) -> bool {
        let surface = {
            let mut clients = self
                .shared
                .clients
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            client.columns = Some(columns);
            client.surface.clone()
        };
        self.later(move |engine| engine.ui_resized(id, &surface, Some(columns)));
        true
    }

    /// Whether `frame` (a `Config::frames` frame) goes to client `id`: a
    /// frame for one client to that client alone, one for a surface to its
    /// clients, a terminal's drawing to the terminals of its width.
    pub fn frame_is_for(&self, id: u64, frame: &Value) -> bool {
        if let Some(to) = frame["client"].as_u64() {
            return to == id;
        }
        let clients = self
            .shared
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(client) = clients.get(&id) else {
            return false;
        };
        if frame["surface"]
            .as_str()
            .is_some_and(|s| s != client.surface)
        {
            return false;
        }
        if frame["event"] == "mod.ui" && client.surface == "terminal" {
            return frame["data"]["columns"].as_u64() == Some(client.columns.unwrap_or(80));
        }
        true
    }

    /// The frames client `id` starts again from (after its stream lagged).
    pub fn ui_snapshot(&self, id: u64) -> Vec<Value> {
        let Some(client) = self
            .shared
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .cloned()
        else {
            return Vec::new();
        };
        self.admin(move |engine| engine.snapshot(&client.surface, client.columns))
            .unwrap_or_default()
    }

    /// A turn announced render site `component` for `request` (a tool
    /// call's `ToolUse` or `ToolResult`, a notice's `InfoNotice`): drawn on
    /// every connected client by any mod that hooks `ui.render`.
    pub fn render_site(&self, component: &str, request: &str, scope: &Scope, props: Value) {
        if !self.hooks("ui.render", scope) {
            return;
        }
        let (component, request, session) = (
            component.to_string(),
            request.to_string(),
            scope.session.clone(),
        );
        self.later(move |engine| engine.render_site(&component, &request, props, session));
    }

    /// `POST /mods/{name}/ui/{kind}` (`press`, `input`, `select`): runs the
    /// handler `body.element` names in mod `name`'s drawing for
    /// `body.requestId`, through every mod's `ui.<kind>` hook. `Err` with
    /// the status and the reason when nothing holds it or a hook refused.
    pub fn ui_event(&self, name: &str, kind: &str, body: Value) -> Result<Value, (u16, String)> {
        let (tx, rx) = mpsc::channel::<Result<Value, String>>();
        let (name, kind) = (name.to_string(), kind.to_string());
        let started = self
            .admin(move |engine| {
                let done = chain::Done::Then(Box::new(move |_, result| {
                    let _ = tx.send(result);
                }));
                if kind == "close" {
                    engine.ui_person_close(&name, &body, done)
                } else {
                    engine.ui_event(&name, &kind, &body, done)
                }
            })
            .unwrap_or_else(|| Err((503, "the mods thread stopped".into())));
        started?;
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(Ok(answer)) => {
                    return match answer.get("deny").and_then(Value::as_str) {
                        Some(reason) => Err((403, reason.to_string())),
                        None => Ok(answer.get("value").cloned().unwrap_or(Value::Null)),
                    };
                }
                Ok(Err(reason)) => return Err((500, reason)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err((503, "the mods thread stopped".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.shared.silent() => {
                    return Err((503, "the mods thread did not answer".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Runs `f` on the mods thread, not waiting for it.
    fn later(&self, f: impl FnOnce(&mut chain::Engine) + Send + 'static) {
        self.send(Msg::Admin(Box::new(f)));
    }

    /// `prompt.submit` for a prompt the person sent: `Ok` with the text
    /// the turn runs on and the context strings hooks added, or `Err` with
    /// the reason a hook dropped it.
    pub fn prompt_submit(
        &self,
        scope: &Scope,
        text: &str,
        turn_id: Option<&str>,
    ) -> Result<(String, Vec<String>), String> {
        let mut e = json!({"text": text, "wait": false, "origin": {"kind": "person"}});
        if let Some(turn) = turn_id {
            e["turnId"] = json!(turn);
        }
        let mut core = |e: Value| {
            let mut answer = json!({"text": e["text"]});
            if let Some(context) = e.get("context") {
                answer["context"] = context.clone();
            }
            answer
        };
        let answer = match self.dispatch("prompt.submit", e, scope, &mut core) {
            Ok(answer) => answer,
            Err(_) => return Ok((text.to_string(), Vec::new())),
        };
        if let Some(reason) = answer.get("drop").and_then(Value::as_str) {
            return Err(reason.to_string());
        }
        let text = answer
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or(text)
            .to_string();
        let context = answer
            .get("context")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok((text, context))
    }

    /// `turn.start`, observed.
    pub fn turn_start(&self, scope: &Scope, text: &str, turn_id: &str) {
        let e = json!({"text": text, "turnId": turn_id});
        self.observe("turn.start", e, scope, json!({"turnId": turn_id}));
        if let Some(id) = scope.session.clone() {
            self.later(move |engine| engine.set_working(&id, true));
        }
    }

    /// `turn.complete` with `e` (`{ answer, durationMs, isAborted, turnId,
    /// usage?, reason }`): the text a hook answered when it differs from the
    /// answer, which is shown beneath it (the transcript is never
    /// rewritten).
    pub fn turn_complete(&self, scope: &Scope, e: Value) -> Option<String> {
        let answer = e["answer"].clone();
        let mut fixed = json!({"text": answer});
        if let Some(usage) = e.get("usage") {
            fixed["usage"] = usage.clone();
        }
        let out = self.observe("turn.complete", e, scope, fixed);
        if let Some(id) = scope.session.clone() {
            self.later(move |engine| engine.set_working(&id, false));
        }
        out.get("text")
            .and_then(Value::as_str)
            .filter(|t| Some(*t) != answer.as_str())
            .map(str::to_string)
    }

    /// The tools the mods registered, each as the model is offered it.
    pub fn tools(&self) -> Vec<crate::model::ToolSpec> {
        self.shared
            .tools
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|t| crate::model::ToolSpec {
                name: t.tool_name(),
                description: t.spec["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(2048)
                    .collect(),
                schema: match t.spec.get("inputSchema") {
                    Some(schema @ Value::Object(_)) => schema.clone(),
                    _ => json!({"type": "object"}),
                },
                strict: false,
                parallel_safe: false,
            })
            .collect()
    }

    /// The commands the mods registered, `{name, description,
    /// argumentHint?, mod}` each, as a `command.describe` hook left them
    /// (one it hid is left out).
    pub fn commands(&self, scope: &Scope) -> Vec<Value> {
        let list = self
            .shared
            .commands
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        list.into_iter()
            .filter_map(|c| {
                let hint = c.spec.get("argumentHint").cloned().unwrap_or(Value::Null);
                let e = json!({
                    "command": c.name,
                    "description": c.spec["description"],
                    "argumentHint": hint,
                });
                let fixed = json!({
                    "description": c.spec["description"],
                    "argumentHint": hint,
                    "isHidden": false,
                });
                let described = self.observe("command.describe", e, scope, fixed);
                if described["isHidden"] == json!(true) {
                    return None;
                }
                let mut row = json!({
                    "name": c.name,
                    "description": described.get("description").filter(|d| d.is_string()).unwrap_or(&c.spec["description"]),
                    "mod": c.r#mod,
                });
                match described.get("argumentHint").filter(|h| h.is_string()) {
                    Some(h) => row["argumentHint"] = h.clone(),
                    None if hint.is_string() => row["argumentHint"] = hint,
                    None => {}
                }
                Some(row)
            })
            .collect()
    }

    /// `/<name> <args>` run for `scope`'s session through every mod's
    /// `command.run` hook, from a client of `surface`, a terminal `columns`
    /// wide: the text a hook answered, or why it did not run.
    /// `presentation` says where, as a drawing's
    /// `viewport` does.
    pub fn command_run_from(
        &self,
        scope: &Scope,
        name: &str,
        args: &str,
        surface: &str,
        columns: Option<u64>,
    ) -> Result<String, String> {
        let known = self
            .shared
            .commands
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|c| c.name == name);
        if !known {
            return Err(format!("no mod registered /{name}"));
        }
        let e = json!({
            "command": name,
            "args": args,
            "origin": {"kind": "person"},
            "presentation": presentation(surface, columns),
        });
        let answer = self.observe(
            "command.run",
            e,
            scope,
            json!({"text": format!("/{name} ran, and no mod answered it")}),
        );
        Ok(answer["text"].as_str().unwrap_or_default().to_string())
    }

    /// Enables (`true`) or disables mod `name`, kept in `<home>/mods/
    /// state.json`; its row after, or `None` for an unknown name.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Option<ModInfo> {
        let own = name.to_string();
        let row = self
            .admin(move |engine| engine.set_enabled(&own, enabled))
            .flatten()?;
        if !enabled {
            return Some(row);
        }
        // An enabled mod's `session.start` hooks register its commands and
        // tools: the row answers once they ran (5 s at most).
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < until {
            let own = name.to_string();
            if !self.admin(move |engine| engine.busy(&own)).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.mods()
            .into_iter()
            .find(|m| m.name == name)
            .or(Some(row))
    }

    /// Loads the project mods of `cwd` (`<cwd>/.claude/mods/<name>/`), or
    /// reloads one whose files changed; the caller has checked their trust.
    pub fn load_project(&self, cwd: &std::path::Path) {
        let cwd = cwd.to_path_buf();
        let _ = self.admin(move |engine| engine.load_project(&cwd));
    }

    /// Tool `tool`'s description (Claude Code's name) as every mod's
    /// `tool.describe` hook left it, asked once per session.
    pub fn describe_tool(&self, scope: &Scope, tool: &str, description: &str) -> String {
        let key = (scope.session.clone().unwrap_or_default(), tool.to_string());
        if let Some(kept) = self
            .shared
            .described
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
        {
            return kept.clone();
        }
        let answer = self.observe(
            "tool.describe",
            json!({"tool": tool, "description": description}),
            scope,
            json!({"description": description}),
        );
        let text: String = answer["description"]
            .as_str()
            .unwrap_or(description)
            .chars()
            .take(2048)
            .collect();
        self.shared
            .described
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, text.clone());
        text
    }

    /// The system prompt after every mod's `prompt.compose` hook: one
    /// `shared` section holding `system` goes in; the sections that come
    /// back are joined in order.
    pub fn compose(&self, scope: &Scope, model: Option<&str>, system: &str) -> String {
        let sections = json!([{"id": "system", "text": system, "scope": "shared"}]);
        let answer = self.observe(
            "prompt.compose",
            json!({"model": model, "sections": sections}),
            scope,
            json!({"sections": sections}),
        );
        answer["sections"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|s| s["text"].as_str())
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_else(|| system.to_string())
    }

    /// Whether `agent` is offered to the model (`agent.offer`, a hook's
    /// `{isOffered: false}` hiding it from the listing and the spawn).
    pub fn offers_agent(&self, scope: &Scope, agent: &str, description: &str) -> bool {
        let e = json!({"agent": agent, "description": description, "source": "settings", "provider": "omnix"});
        self.observe("agent.offer", e, scope, json!({"isOffered": true}))["isOffered"]
            != json!(false)
    }

    /// `session.end` for `scope`'s session (`{reason, sessionId, resume}`),
    /// observed, then forgets it.
    pub fn session_ended(&self, scope: &Scope, reason: &str) {
        let id = scope.session.clone().unwrap_or_default();
        let e = json!({"reason": reason, "sessionId": id, "resume": false});
        self.observe("session.end", e, scope, json!({"sessionId": id}));
        self.session_end(&id);
    }

    /// Runs `f` on the engine and waits for its answer.
    pub(crate) fn admin<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut chain::Engine) -> R + Send + 'static,
    ) -> Option<R> {
        let (tx, rx) = mpsc::channel();
        if !self.send(Msg::Admin(Box::new(move |engine| {
            let _ = tx.send(f(engine));
        }))) {
            return None;
        }
        // As a dispatch waits: a wedged thread is given up on, never
        // waited on for good.
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(answer) => return Some(answer),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) if self.shared.silent() => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Every mod this set knows, loaded or not.
    pub fn mods(&self) -> Vec<ModInfo> {
        self.admin(|engine| engine.infos()).unwrap_or_default()
    }

    /// Reloads the mod `name` now, whatever its files say.
    pub fn reload(&self, name: &str) -> Result<(), String> {
        let name = name.to_string();
        self.admin(move |engine| engine.reload_named(&name))
            .unwrap_or_else(|| Err("the mods thread stopped".into()))
    }

    /// Waits until the mods thread has taken every message sent before
    /// this call (a test's barrier).
    pub fn settle(&self) {
        let _ = self.admin(|_| ());
    }

    /// Stops the mods thread.
    pub fn shutdown(&self) {
        self.send(Msg::Shutdown);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.send(Msg::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verbatim_drive_path_is_spelt_plain_and_a_verbatim_unc_path_kept() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\w\sub")),
            PathBuf::from(r"C:\w\sub")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\UNC\srv\share")),
            PathBuf::from(r"\\?\UNC\srv\share")
        );
        assert_eq!(plain(PathBuf::from("/w/sub")), PathBuf::from("/w/sub"));
    }

    #[test]
    fn a_panic_on_the_mods_thread_is_reported_and_the_mods_load_again() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().join("boom");
        std::fs::create_dir_all(m.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(m.join("hooks")).unwrap();
        std::fs::write(m.join(".claude-plugin/plugin.json"), r#"{"name": "boom"}"#).unwrap();
        std::fs::write(
            m.join("hooks/hooks.json"),
            r#"{"modules": ["./register.ts"]}"#,
        )
        .unwrap();
        std::fs::write(
            m.join("hooks/register.ts"),
            "export const register = on => { on('tool.call', { command: 'boom' }, ($, e, next) => { console.log('omnix-test-panic'); return next(e) }); on('tool.call', { command: 'ls' }, ($, e) => ({ deny: 'alive' })) }",
        )
        .unwrap();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = lines.clone();
        let mut config = Config::new(vec![dir.path().to_path_buf()], None);
        config.reload = false;
        config.notices = Arc::new(move |n: &Notice| sink.lock().unwrap().push(n.line.clone()));
        let host = Host::start(config);
        let scope = Scope::session("s", std::env::temp_dir());
        let boom = json!({"tool": "Bash", "tool_use_id": "t", "command": "boom"});
        let out = host.dispatch("tool.call", boom, &scope, &mut |_| json!({"result": "ran"}));
        assert!(out.is_err(), "{out:?}");
        let ls = json!({"tool": "Bash", "tool_use_id": "t", "command": "ls"});
        let out = host.dispatch("tool.call", ls, &scope, &mut |_| json!({"result": "ran"}));
        assert_eq!(out.unwrap(), json!({"deny": "alive"}));
        let lines = lines.lock().unwrap();
        assert!(
            lines.iter().any(|l| l.starts_with(
                "mods: the mods thread failed (panic: a test asked the mods thread to panic)"
            )),
            "{lines:?}"
        );
    }

    /// A mod folder `boom` under `dir` whose module is `module`.
    fn boom(dir: &std::path::Path, module: &str) {
        let m = dir.join("boom");
        std::fs::create_dir_all(m.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(m.join("hooks")).unwrap();
        std::fs::write(m.join(".claude-plugin/plugin.json"), r#"{"name": "boom"}"#).unwrap();
        std::fs::write(
            m.join("hooks/hooks.json"),
            r#"{"modules": ["./register.ts"]}"#,
        )
        .unwrap();
        std::fs::write(m.join("hooks/register.ts"), module).unwrap();
    }

    fn host_over(dir: &std::path::Path) -> (Arc<Host>, Arc<Mutex<Vec<String>>>) {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = lines.clone();
        let mut config = Config::new(vec![dir.to_path_buf()], None);
        config.reload = false;
        config.notices = Arc::new(move |n: &Notice| sink.lock().unwrap().push(n.line.clone()));
        (Host::start(config), lines)
    }

    #[test]
    fn a_panic_while_loading_gives_up_at_once_and_start_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        boom(
            dir.path(),
            "export const register = on => { on('tool.call', ($, e) => ({ deny: 'alive' })) }",
        );
        let manifest = dir.path().join("boom/.claude-plugin/plugin.json");
        std::fs::write(manifest, r#"{"name": "omnix-test-load-panic"}"#).unwrap();
        let started = std::time::Instant::now();
        let (host, lines) = host_over(dir.path());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "start waited {:?}",
            started.elapsed()
        );
        host.settle();
        let lines = lines.lock().unwrap().clone();
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("failed while loading"))
                .count(),
            1,
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.ends_with("every mod loads again")),
            "{lines:?}"
        );
        assert!(
            host.mods().is_empty(),
            "the routes do not answer after giving up"
        );
        let scope = Scope::session("s", std::env::temp_dir());
        let ls = json!({"tool": "Bash", "tool_use_id": "t", "command": "ls"});
        let out = host.dispatch("tool.call", ls, &scope, &mut |_| json!({"result": "ran"}));
        assert_eq!(out.unwrap(), json!({"result": "ran"}));
    }

    #[test]
    fn three_panics_a_minute_are_restarted_and_the_fourth_gives_up_keeping_state() {
        let dir = tempfile::tempdir().unwrap();
        boom(
            dir.path(),
            r#"import { atom, read, update } from 'claude-code'
const n = atom({ plugin: 'boom', key: 'n' } as const, 0)
export const register = on => {
  on('tool.call', { command: 'boom' }, ($, e, next) => { console.log('omnix-test-panic'); return next(e) })
  on('tool.call', { command: 'count' }, async ($, e) => ({ result: await update($, n, x => x + 1) }))
}"#,
        );
        let (host, lines) = host_over(dir.path());
        let scope = Scope::session("s", std::env::temp_dir());
        let call = |command: &str| {
            let e = json!({"tool": "Bash", "tool_use_id": "t", "command": command});
            host.dispatch("tool.call", e, &scope, &mut |_| json!({"result": "core"}))
        };
        assert_eq!(call("count").unwrap(), json!({"result": 1}));
        for round in 0..RESTARTS {
            assert!(call("boom").is_err());
            assert_eq!(
                call("count").unwrap(),
                json!({"result": round + 2}),
                "$.state did not survive restart {round}"
            );
        }
        assert!(call("boom").is_err());
        host.settle();
        let lines = lines.lock().unwrap().clone();
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.ends_with("every mod loads again"))
                .count(),
            RESTARTS,
            "{lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("4 times in a minute"))
                .count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            call("count").unwrap(),
            json!({"result": "core"}),
            "a mod still ran"
        );
    }
}

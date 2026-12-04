//! The mods thread (`docs/omnix.md` 4.18): every loaded mod, and the chain
//! a dispatch runs through them.
//!
//! A dispatch's links are the registrations whose pattern names its event,
//! in load order (`--mod-dir` mods, then the project's, then the user's,
//! each scope's folders by name, a mod's registrations in the order it made
//! them, first outermost), then the core: the caller's own answer, or the
//! engine's. A hook is `($, e, next)`; `next(e)` runs the links beneath it.
//! A hook that throws, answers a wrong shape or overruns its budget is
//! skipped and the chain goes on without it (fail open), unless its
//! registration's `.catch` answers in its place.
//!
//! Everything here runs on the one thread as an event loop: a hook's
//! promise, a `next` and a call on `$` each settle later, as a message or a
//! piece of `runtime::Work`, so a hook waiting on a ten minute command
//! never holds another session's dispatch.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{Value, json};

use super::events;
use super::loader::{self, Manifest};
use super::ops;
use super::runtime::{self, Caller, Env, EnvSpec, Kept, Reg, Work};
use super::validate;
use super::{Config, CoreSpec, Msg, Notice, Reply, Scope, Shared};

/// Where a mod was loaded from, the order it loads in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// `--mod-dir` or `OMNIX_MOD_DIRS`, loaded first.
    Dev,
    /// `<cwd>/.claude/mods/<name>/`, once trusted.
    Project,
    /// `<home>/mods/<name>/`.
    User,
}

/// What any thread may read about a loaded mod (`Shared`).
#[derive(Debug, Clone)]
pub struct Summary {
    pub name: String,
    pub kind: Kind,
    /// The project folder a project mod belongs to.
    pub project: Option<PathBuf>,
    /// Enabled and loaded.
    pub live: bool,
    /// The event patterns its registrations name.
    pub patterns: Vec<String>,
}

impl Summary {
    /// Whether the mod runs for a dispatch in `scope`: a dev or user mod
    /// always, a project mod only for a session in its folder.
    pub fn applies(&self, scope: &Scope) -> bool {
        self.live
            && match (&self.project, &scope.cwd) {
                (None, _) => true,
                (Some(project), Some(cwd)) => same_folder(project, cwd),
                (Some(_), None) => false,
            }
    }

    /// Whether one of its registrations names `event`.
    pub fn hooks(&self, event: &str) -> bool {
        self.patterns
            .iter()
            .any(|p| events::pattern_matches(p, event))
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let a = loader::normalize(a);
    let b = loader::normalize(b);
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `GET /mods`'s row for one mod.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModInfo {
    /// The manifest's `name` (the folder's name when it does not read).
    pub name: String,
    /// The manifest's `version`, when it gives one.
    pub version: Option<String>,
    /// The manifest's `description`, when it gives one.
    pub description: Option<String>,
    /// Where it was found: `dev` (`--mod-dir`, `OMNIX_MOD_DIRS`), `project`
    /// or `user`.
    pub scope: Kind,
    /// Not turned off in `<home>/mods/state.json`.
    pub enabled: bool,
    /// Running now.
    pub loaded: bool,
    /// Why it did not load, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Its folder.
    pub root: PathBuf,
    /// The project folder a `project` mod belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// What it registered with `$.command.register`: `{name, description,
    /// argumentHint?}` each.
    pub commands: Vec<Value>,
    /// What it registered with `$.tool.register`, as the model calls each.
    pub tools: Vec<String>,
    /// The panes it opened, `{id, title, isShown}` each.
    pub panes: Vec<Value>,
}

/// Which registrations a dispatch's chain takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Select {
    All,
    /// Every environment's but this one's (a mod's admission).
    Except(u64),
    /// This environment's alone (a reload's `session.start`, a load's
    /// `engine.create`).
    Only(u64),
    /// None: the core alone (a call form the host raises itself).
    Nothing,
}

/// One mod the thread knows. Field order is drop order: every value kept
/// from its environment goes before the environment.
pub(crate) struct Mod {
    regs: Vec<Reg>,
    /// Promises of this environment still waiting: resolve, reject, and
    /// who awaits them.
    tokens: HashMap<u64, (Kept, Kept, Caller)>,
    pub(crate) env: Option<Env>,
    pub name: String,
    pub root: PathBuf,
    pub kind: Kind,
    pub project: Option<PathBuf>,
    pub manifest: Manifest,
    pub enabled: bool,
    pub error: Option<String>,
    stamps: BTreeMap<PathBuf, SystemTime>,
}

impl Mod {
    pub(crate) fn env_id(&self) -> Option<u64> {
        self.env.as_ref().map(|e| e.id)
    }

    fn live(&self) -> bool {
        self.enabled && self.env.is_some()
    }

    /// Drops the environment and everything kept from it, in that order's
    /// reverse: the kept values first.
    fn unload(&mut self) {
        if let Some(env) = self.env.as_ref() {
            let id = env.id;
            runtime::retain_work(|w| match w {
                Work::Op { env, .. }
                | Work::Next { env, .. }
                | Work::Timer { env, .. }
                | Work::CancelTimer { env, .. } => *env != id,
                _ => true,
            });
        }
        self.tokens.clear();
        self.regs.clear();
        self.env = None;
    }

    fn summary(&self) -> Summary {
        Summary {
            name: self.name.clone(),
            kind: self.kind,
            project: self.project.clone(),
            live: self.live(),
            patterns: self.regs.iter().map(|r| r.pattern.clone()).collect(),
        }
    }
}

impl Drop for Mod {
    fn drop(&mut self) {
        self.unload();
    }
}

/// A registration: its environment's id and its index there.
type RegKey = (u64, usize);

/// Who is waiting for a chain's answer from some link on.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Cont {
    /// The dispatch's own end.
    Final(u64),
    /// The promise `next` returned to invocation `inv`.
    Next { inv: u64, token: u64 },
}

/// What runs with a dispatch's answer when it ends inside the engine.
pub(crate) type Then = Box<dyn FnOnce(&mut Engine, Result<Value, String>)>;

/// How a dispatch ends.
pub(crate) enum Done {
    Caller(Sender<Reply>),
    Then(Then),
}

/// Who answers a dispatch once every hook passed it on.
pub(crate) enum Core {
    Fixed(Value),
    Caller(Sender<Reply>),
    Op {
        op: String,
        owner: Caller,
    },
    /// Runs a timer's function, or a method of a noun a mod added, in its
    /// environment.
    Run {
        env: u64,
        kind: &'static str,
        id: u64,
        arg: Option<String>,
    },
}

pub(crate) struct Disp {
    event: String,
    /// Raised in answer to the person's own input (`e.origin.kind` is
    /// `person`): a pane opened beneath it is placed at any width.
    pub(crate) asked: bool,
    scope: Scope,
    links: Vec<RegKey>,
    /// Registrations above this dispatch through a call on `$`: each runs
    /// its `.catch` handler here (re-entry), or is left out.
    via: Vec<RegKey>,
    /// The registration whose call on `$` raised this dispatch: skipped.
    skip: Option<RegKey>,
    origin: Value,
    core: Core,
    done: Done,
    /// The site a `ui.render` dispatch draws.
    pub(crate) inst: Option<super::ui::Inst>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Hook,
    /// The registration's `.catch`, after its hook failed.
    Catch {
        of: u64,
    },
    /// The registration's `.catch`, run in its hook's place because the
    /// event was raised beneath the hook's own call on `$`.
    Reentry,
    /// A timer's function or a kept handler: no chain around it.
    Task,
}

pub(crate) struct Inv {
    pub(crate) did: u64,
    link: usize,
    reg: RegKey,
    pub(crate) event: String,
    mod_name: String,
    pub(crate) e: Value,
    cont: Cont,
    phase: Phase,
    budget: Duration,
    own: Duration,
    /// `next` calls made, and those still in flight.
    calls: u32,
    pending: u32,
    /// What the last `next` settled to.
    last: Option<Result<Value, String>>,
    /// Failed while a `next` was in flight: its answer goes to `cont`.
    forward: bool,
    dead: bool,
    /// Calls on `$` in flight.
    ops: u32,
    /// A `.catch` handler's `next` waiting on this hook's own: the
    /// handler's invocation and its promise.
    waiters: Vec<(u64, u64)>,
    /// Since when a `$.clock.sleep` holds it.
    sleeping: Option<Instant>,
    /// When it last did anything.
    touched: Instant,
}

enum TimerKind {
    /// A `$.clock.after` or `every` of an environment.
    Mod {
        env: u64,
        id: u64,
        ms: f64,
        every: bool,
    },
    /// A `$.clock.sleep`'s end, or its caller's budget's.
    Sleep { inv: u64, cont: Cont, ends: Instant },
}

struct Timer {
    due: Instant,
    kind: TimerKind,
}

/// The kinds of failure a report line names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Failure {
    Threw { message: String, at: Option<String> },
    Timeout(Duration),
    Shape(String),
    Nothing,
    Pinned(String),
    NeverSettled,
    Reloaded,
}

impl Failure {
    fn reason(&self) -> String {
        match self {
            Failure::Threw { message, at } => match at {
                Some(at) => format!("threw {message} ({at})"),
                None => format!("threw {message}"),
            },
            Failure::Timeout(budget) => format!("ran past {} ms", budget.as_millis()),
            Failure::Shape(expected) => format!("answered the wrong shape: {expected}"),
            Failure::Nothing => "returned nothing".into(),
            Failure::Pinned(field) => format!("changed the pinned field `{field}`"),
            Failure::NeverSettled => "its promise never settled".into(),
            Failure::Reloaded => "its mod reloaded while it ran".into(),
        }
    }

    fn error(&self) -> Value {
        match self {
            Failure::Timeout(budget) => {
                json!({"kind": "timeout", "budget": budget.as_millis() as u64})
            }
            other => json!({"kind": "throw", "message": other.reason()}),
        }
    }

    fn from_described(text: &str) -> Failure {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => Failure::Threw {
                message: v["message"].as_str().unwrap_or(text).to_string(),
                at: v["at"].as_str().map(str::to_string),
            },
            Err(_) => Failure::Threw {
                message: text.to_string(),
                at: None,
            },
        }
    }
}

/// The one shape of every failure line: `<mod>: <event> <what> failed:
/// <reason>`, `what` being `hook`, `hook's .catch` or `hook's matcher`.
fn failure_line(name: &str, event: &str, what: &str, reason: &str) -> String {
    format!("{name}: {event} {what} failed: {reason}")
}

/// `path` with one kind of separator: the platform's (a home given with
/// forward slashes on Windows would otherwise read `C:/x/mods\name`).
fn one_form(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

/// Whether any hook of mod `name` is still running (its `session.start`
/// after an enable).
impl Engine {
    pub(crate) fn busy(&self, name: &str) -> bool {
        self.invs.values().any(|i| i.mod_name == name && !i.dead)
    }
}

/// Why a changed project mod does not load.
const UNTRUSTED: &str = "the project's mods changed since they were trusted";

/// The shortest `$.clock.every` period, in milliseconds.
const MIN_EVERY_MS: f64 = 50.0;

/// The answer a call on `$` resolves as `undefined` (`$.store.get` of an
/// unset key); the prelude knows the key.
const UNDEFINED: &str = "__omnix_undefined";

/// How long an invocation with nothing in flight may sit before it is taken
/// for one awaiting a promise nothing will settle.
const STUCK: Duration = Duration::from_secs(2);

pub struct Engine {
    pub(crate) cfg: Config,
    pub(crate) shared: Arc<Shared>,
    pub(crate) mods: Vec<Mod>,
    /// The drawings, panes and clients (`mods::ui`).
    pub(crate) ui: super::ui::Ui,
    pub(crate) invs: HashMap<u64, Inv>,
    pub(crate) disps: HashMap<u64, Disp>,
    /// Cores out with a caller, and ops out on a worker: who waits.
    cores: HashMap<u64, Cont>,
    /// A cause id handed to a caller or a worker: the registrations above
    /// it through `$`, and the one whose call it is (skipped beneath it).
    causes: HashMap<u64, (Vec<RegKey>, Option<RegKey>)>,
    timers: Vec<Timer>,
    last_poll: Instant,
    pub(crate) state: ops::State,
    stopped: bool,
    /// Where a worker answers a call on `$` it ran off the thread.
    pub(crate) tx: Sender<Msg>,
    /// Calls on `$` out on a worker: who waits.
    pub(crate) ops_out: HashMap<u64, Cont>,
    /// The nouns mods added in `engine.create`: name to the providing
    /// environment and each method's kept function.
    pub(crate) nouns: BTreeMap<String, (u64, BTreeMap<String, u64>)>,
}

impl Engine {
    pub(crate) fn new(cfg: Config, shared: Arc<Shared>, tx: Sender<Msg>) -> Engine {
        let state = ops::State::new(cfg.home.clone());
        Engine {
            cfg,
            shared,
            tx,
            ops_out: HashMap::new(),
            nouns: BTreeMap::new(),
            mods: Vec::new(),
            invs: HashMap::new(),
            disps: HashMap::new(),
            cores: HashMap::new(),
            causes: HashMap::new(),
            timers: Vec::new(),
            last_poll: Instant::now(),
            ui: Default::default(),
            state,
            stopped: false,
        }
    }

    /// Takes `$.state` from an engine that failed (a panic restart), so a
    /// value survives it as it survives a reload.
    pub(crate) fn keep_state(&mut self, state: ops::State) {
        self.state = state;
    }

    /// This engine's `$.state`, for the engine that follows it.
    pub(crate) fn take_state(&mut self) -> ops::State {
        std::mem::replace(&mut self.state, ops::State::new(self.cfg.home.clone()))
    }

    // ---- loading -------------------------------------------------------

    /// Loads the dev folders' mods, then the user scope's.
    pub(crate) fn load_all(&mut self) {
        let mut found: Vec<(PathBuf, Kind)> = Vec::new();
        for dir in self.cfg.dev_dirs.clone() {
            for folder in loader::scan(&dir) {
                found.push((folder, Kind::Dev));
            }
        }
        if let Some(home) = &self.cfg.home {
            for folder in loader::scan(&home.join("mods")) {
                found.push((folder, Kind::User));
            }
        }
        let disabled = self.disabled();
        for (folder, kind) in found {
            self.add(folder, kind, None, &disabled);
        }
        self.publish();
    }

    /// The names `<home>/mods/state.json` turns off.
    fn disabled(&self) -> Vec<String> {
        let Some(home) = &self.cfg.home else {
            return Vec::new();
        };
        std::fs::read_to_string(home.join("mods").join("state.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["disabled"].as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Adds the mod in `folder` and loads it unless it is turned off. A
    /// name already loaded from an earlier scope keeps that one.
    pub(crate) fn add(
        &mut self,
        folder: PathBuf,
        kind: Kind,
        project: Option<PathBuf>,
        disabled: &[String],
    ) {
        let manifest = loader::read_manifest(&folder);
        let name = match &manifest {
            Ok(m) => m.name.clone(),
            Err(_) => folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        if self
            .mods
            .iter()
            .any(|m| m.name == name && (m.project.is_none() || m.project == project))
        {
            self.notice(
                &name,
                None,
                format!(
                    "{name}: did not load: a mod of that name is already loaded; {} is left out",
                    folder.display()
                ),
            );
            return;
        }
        let mut entry = Mod {
            regs: Vec::new(),
            tokens: HashMap::new(),
            env: None,
            name: name.clone(),
            root: folder.clone(),
            kind,
            project,
            manifest: manifest.clone().unwrap_or_default(),
            enabled: !disabled.contains(&name),
            error: None,
            stamps: loader::stamps(&folder),
        };
        let at = self.insert_at(kind);
        if let Err(refusals) = manifest {
            entry.error = Some(refusals.join("; "));
            self.mods.insert(at, entry);
            self.report_load_failure(at);
            return;
        }
        self.mods.insert(at, entry);
        if self.mods[at].enabled {
            self.load(at);
        }
    }

    /// Where a mod of `kind` goes in load order: after every mod of its own
    /// or an earlier scope.
    fn insert_at(&self, kind: Kind) -> usize {
        let rank = |k: Kind| match k {
            Kind::Dev => 0,
            Kind::Project => 1,
            Kind::User => 2,
        };
        self.mods
            .iter()
            .position(|m| rank(m.kind) > rank(kind))
            .unwrap_or(self.mods.len())
    }

    /// Loads mod `i`: validate, environment, `register`, admission. A
    /// failure keeps the environment it replaces, if any, and is reported.
    pub(crate) fn load(&mut self, i: usize) {
        let root = self.mods[i].root.clone();
        // The load panic test's one door (`mods::tests`).
        #[cfg(test)]
        if self.mods[i].name == "omnix-test-load-panic" {
            panic!("a test asked the load to panic");
        }
        let analysis = validate::analyze(&root);
        if !analysis.refusals.is_empty() {
            self.mods[i].error = Some(analysis.refusals.join("; "));
            self.report_load_failure(i);
            return;
        }
        let manifest = match analysis.manifest.clone() {
            Some(m) => m,
            None => {
                self.mods[i].error = Some("the manifest could not be read".into());
                self.report_load_failure(i);
                return;
            }
        };
        let module = match loader::module_path(&root) {
            Ok(m) => m,
            Err(e) => {
                self.mods[i].error = Some(e);
                self.report_load_failure(i);
                return;
            }
        };
        let mut env = match Env::start(&EnvSpec {
            root: &root,
            module: &module,
            budget: self.cfg.budget,
            tests: false,
        }) {
            Ok(env) => env,
            Err(e) => {
                self.mods[i].error = Some(e);
                self.report_load_failure(i);
                return;
            }
        };
        let options = loader::options(&manifest, None);
        let info = self.dollar_info(&manifest.name, &root);
        if let Err(e) = env.build_dollar(&info) {
            self.mods[i].error = Some(e);
            self.report_load_failure(i);
            return;
        }
        let regs = match env.register(&options) {
            Ok(regs) => regs,
            Err(e) => {
                self.mods[i].error = Some(format!("register threw: {e}"));
                self.report_load_failure(i);
                return;
            }
        };
        super::types::write(&root, &manifest);
        // Admission: every mod already loaded judges this one.
        let uses = analysis.uses();
        self.unload_mod(i);
        let entry = &mut self.mods[i];
        entry.manifest = manifest.clone();
        entry.regs = regs;
        entry.env = Some(env);
        entry.error = None;
        entry.stamps = loader::stamps(&root);
        let env_id = entry.env_id().unwrap_or_default();
        let kind = entry.kind;
        let e = json!({
            "name": manifest.name,
            "tier": "user",
            "root": root.to_string_lossy(),
            "version": manifest.version,
            "provenance": match kind { Kind::Dev => "dir", Kind::Project => "project", Kind::User => "user" },
            "uses": uses,
        });
        self.publish();
        self.start(
            "plugin.register",
            e,
            Scope::default(),
            Some((vec![], None)),
            json!({"plugin": "engine", "tier": "core"}),
            Core::Fixed(json!({"allow": true})),
            Done::Then(Box::new(move |engine, result| {
                engine.admitted(env_id, result);
            })),
            Select::Except(env_id),
        );
    }

    /// The end of a mod's admission.
    fn admitted(&mut self, env_id: u64, result: Result<Value, String>) {
        let Some(i) = self.mods.iter().position(|m| m.env_id() == Some(env_id)) else {
            return;
        };
        if let Ok(v) = &result
            && let Some(reason) = v["refuse"].as_str()
        {
            self.unload_mod(i);
            self.mods[i].error = Some(format!("refused by a plugin.register hook: {reason}"));
            self.report_load_failure(i);
            self.publish();
            return;
        }
        let plugins: Vec<String> = self
            .mods
            .iter()
            .filter(|m| m.live())
            .map(|m| m.name.clone())
            .collect();
        self.start(
            "engine.create",
            json!({"plugins": plugins}),
            Scope::default(),
            Some((vec![], None)),
            json!({"plugin": "engine", "tier": "core"}),
            Core::Fixed(json!({})),
            Done::Then(Box::new(move |engine, result| {
                engine.created(env_id, result);
            })),
            Select::Only(env_id),
        );
        self.publish();
    }

    /// The end of a mod's `engine.create` (post order: a hook adds to what
    /// `next` built): each noun it added, an object of functions, joins
    /// every mod's `$`; one naming a noun `$` already has unloads the mod.
    fn created(&mut self, env_id: u64, result: Result<Value, String>) {
        let Some(i) = self.mod_index(env_id) else {
            return;
        };
        let Ok(Value::Object(added)) = result else {
            return;
        };
        for (noun, methods) in added {
            let taken = events::NOUNS.contains(&noun.as_str())
                || self.nouns.get(&noun).is_some_and(|(e, _)| *e != env_id);
            if taken {
                self.unload_mod(i);
                self.mods[i].error = Some(format!(
                    "its engine.create hook replaced the noun `{noun}`, which $ already has"
                ));
                self.report_load_failure(i);
                self.publish();
                return;
            }
            let handles: BTreeMap<String, u64> = methods
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v["__handle"].as_u64().map(|h| (k.clone(), h)))
                        .collect()
                })
                .unwrap_or_default();
            if !handles.is_empty() {
                self.nouns.insert(noun, (env_id, handles));
            }
        }
        self.rebuild_dollars();
    }

    /// What a mod's `$` is built from: its name and root, and every noun a
    /// mod added.
    fn dollar_info(&self, name: &str, root: &Path) -> Value {
        let nouns: Vec<Value> = self
            .nouns
            .iter()
            .map(|(noun, (_, methods))| json!({"name": noun, "methods": methods.keys().collect::<Vec<_>>()}))
            .collect();
        json!({"name": name, "root": root.to_string_lossy(), "nouns": nouns})
    }

    /// Builds every live mod's `$` again, so a noun a mod added reaches the
    /// others.
    fn rebuild_dollars(&mut self) {
        for i in 0..self.mods.len() {
            let info = self.dollar_info(&self.mods[i].name.clone(), &self.mods[i].root.clone());
            if let Some(env) = self.mods[i].env.as_mut() {
                let _ = env.build_dollar(&info);
            }
        }
    }

    /// What the mods registered with `$.command.register`.
    pub(crate) fn shared_commands(&self) -> Vec<super::Registered> {
        self.shared
            .commands
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Adds a registration, replacing one of the same mod and name.
    pub(crate) fn register_entry(&self, entry: super::Registered, tool: bool) {
        let list = if tool {
            &self.shared.tools
        } else {
            &self.shared.commands
        };
        let mut list = list.write().unwrap_or_else(|p| p.into_inner());
        list.retain(|r| !(r.r#mod == entry.r#mod && r.name == entry.name));
        list.push(entry);
    }

    /// Drops what mod `name` registered with `$.tool.register` and
    /// `$.command.register`.
    fn forget_registered(&self, name: &str) {
        for list in [&self.shared.tools, &self.shared.commands] {
            list.write()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|r| r.r#mod != name);
        }
    }

    /// Turns mod `name` on or off, kept in `<home>/mods/state.json`.
    pub(crate) fn set_enabled(&mut self, name: &str, enabled: bool) -> Option<ModInfo> {
        let i = self.mods.iter().position(|m| m.name == name)?;
        let mut disabled = self.disabled();
        disabled.retain(|n| n != name);
        if !enabled {
            disabled.push(name.to_string());
        }
        if let Some(home) = &self.cfg.home {
            let dir = home.join("mods");
            let _ = std::fs::create_dir_all(&dir);
            let tmp = dir.join("state.json.tmp");
            if std::fs::write(&tmp, json!({"disabled": disabled}).to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, dir.join("state.json"));
            }
        }
        self.mods[i].enabled = enabled;
        if enabled && self.mods[i].env.is_none() && !self.may_load(i) {
            self.refuse_untrusted(i);
        } else if enabled && self.mods[i].env.is_none() {
            self.load(i);
            self.restart_sessions(i);
            self.redraw_all(false);
        } else if !enabled {
            self.unload_mod(i);
            self.mods[i].error = None;
            self.redraw_all(false);
        }
        self.publish();
        self.infos().into_iter().find(|m| m.name == name)
    }

    /// Loads the project mods of `cwd`, or reloads one whose files changed.
    pub(crate) fn load_project(&mut self, cwd: &Path) {
        let folders = loader::scan(&cwd.join(".claude").join("mods"));
        let disabled = self.disabled();
        for folder in folders {
            match self.mods.iter().position(|m| m.root == folder) {
                Some(i) => {
                    if self.mods[i].enabled
                        && (loader::stamps(&folder) != self.mods[i].stamps
                            || self.mods[i].env.is_none())
                    {
                        self.reload(i);
                    }
                }
                None => {
                    self.add(
                        folder.clone(),
                        Kind::Project,
                        Some(cwd.to_path_buf()),
                        &disabled,
                    );
                    if let Some(i) = self.mods.iter().position(|m| m.root == folder) {
                        self.restart_sessions(i);
                    }
                }
            }
        }
        self.publish();
    }

    /// `session.start` again for every session started in this server, to
    /// mod `i`'s hooks alone (a reload, an enable).
    fn restart_sessions(&mut self, i: usize) {
        let Some(env) = self.mods[i].env_id() else {
            return;
        };
        let started = self
            .shared
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for scope in started {
            let cwd = scope.cwd.as_ref().map(|c| c.to_string_lossy().into_owned());
            self.start(
                "session.start",
                json!({"cwd": cwd, "surface": "desktop", "isInteractive": true}),
                scope,
                None,
                json!({"plugin": "engine", "tier": "core"}),
                Core::Fixed(json!({"cwd": cwd})),
                Done::Then(Box::new(|_, _| {})),
                Select::Only(env),
            );
        }
    }

    /// Unloads mod `i`: every hook of it still running is skipped (a chain
    /// waiting on one goes on with what lies beneath), then its timers and
    /// its environment go.
    pub(crate) fn unload_mod(&mut self, i: usize) {
        let Some(old) = self.mods[i].env_id() else {
            return;
        };
        let live: Vec<u64> = self
            .invs
            .iter()
            .filter(|(_, inv)| inv.reg.0 == old && !inv.dead)
            .map(|(id, _)| *id)
            .collect();
        for inv in live {
            self.fail(inv, Failure::Reloaded);
        }
        self.timers.retain(|t| match t.kind {
            TimerKind::Mod { env, .. } => env != old,
            TimerKind::Sleep { .. } => true,
        });
        self.nouns.retain(|_, (env, _)| *env != old);
        let name = self.mods[i].name.clone();
        self.forget_registered(&name);
        self.drop_mod_ui(&name);
        self.mods[i].unload();
    }

    /// Whether mod `i` may load now: a project mod only while the trust
    /// store holds its project's present hash (a server that holds project
    /// code back, `hooks::trust_required`, or `OMNIX_TRUST_ALL`); any
    /// other always.
    fn may_load(&self, i: usize) -> bool {
        self.untrusted(i).is_none()
    }

    /// Why mod `i` may not load now, naming the hash its project was
    /// trusted at and the one it has (short forms); `None` when it may.
    fn untrusted(&self, i: usize) -> Option<String> {
        let cwd = self.mods[i].project.as_ref()?;
        if !crate::conventions::hooks::trust_required() {
            return None;
        }
        let short = |h: &str| h.chars().take(12).collect::<String>();
        let (Some(home), Some(project)) = (&self.cfg.home, super::project_mods(cwd)) else {
            return Some(UNTRUSTED.into());
        };
        if crate::conventions::hooks::is_mods_trusted(home, &project.root, &project.hash) {
            return None;
        }
        let trusted =
            crate::conventions::hooks::trust_store(home)["projects"][&project.root]["mods_hash"]
                .as_str()
                .map(short)
                .unwrap_or_else(|| "none".into());
        Some(format!(
            "{UNTRUSTED} (trusted at {trusted}, now {})",
            short(&project.hash)
        ))
    }

    /// Mod `i` may not load: its project changed since it was trusted.
    /// Its stamps are left as they were, so once the user trusts it again
    /// the next `load_project` sees it changed and loads the new code; it
    /// is reported once per refusal.
    fn refuse_untrusted(&mut self, i: usize) {
        let reason = self.untrusted(i).unwrap_or_else(|| UNTRUSTED.into());
        if self.mods[i].error.as_deref() == Some(reason.as_str()) {
            return;
        }
        self.mods[i].error = Some(reason);
        self.report_load_failure(i);
        self.publish();
    }

    fn report_load_failure(&mut self, i: usize) {
        let m = &self.mods[i];
        let line = format!(
            "{}: did not load: {}",
            m.name,
            m.error.clone().unwrap_or_default()
        );
        let name = m.name.clone();
        self.notice(&name, None, line);
    }

    /// Reloads `name` now.
    pub(crate) fn reload_named(&mut self, name: &str) -> Result<(), String> {
        let Some(i) = self.mods.iter().position(|m| m.name == name) else {
            return Err(format!("no mod named {name}"));
        };
        if !self.may_load(i) {
            self.refuse_untrusted(i);
            return Err(self.mods[i]
                .error
                .clone()
                .unwrap_or_else(|| UNTRUSTED.into()));
        }
        self.reload(i);
        match &self.mods[i].error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Reloads mod `i` whole: `register` runs again in a fresh environment
    /// and `$.state` and `$.store` survive (they live here and on disk).
    /// A failed load keeps the previous environment running.
    pub(crate) fn reload(&mut self, i: usize) {
        if !self.mods[i].enabled {
            self.mods[i].stamps = loader::stamps(&self.mods[i].root);
            return;
        }
        if let Ok(m) = loader::read_manifest(&self.mods[i].root) {
            self.mods[i].manifest = m;
        }
        let before = self.mods[i].env_id();
        self.load(i);
        self.mods[i].stamps = loader::stamps(&self.mods[i].root);
        let after = self.mods[i].env_id();
        if after.is_some() && after != before {
            self.restart_sessions(i);
            // What the old environment drew went with it; every site draws
            // again from the new one.
            self.redraw_all(true);
        }
        self.publish();
    }

    /// Every 500 ms: a loaded folder whose files changed reloads.
    fn poll(&mut self) {
        if !self.cfg.reload || self.last_poll.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_poll = Instant::now();
        let changed: Vec<usize> = self
            .mods
            .iter()
            .enumerate()
            .filter(|(_, m)| loader::stamps(&m.root) != m.stamps)
            .map(|(i, _)| i)
            .collect();
        for i in changed {
            let name = self.mods[i].name.clone();
            // A project mod changed on disk (a pull, an edit) runs nothing
            // new until the user trusts it again.
            if !self.may_load(i) {
                self.refuse_untrusted(i);
                continue;
            }
            self.reload(i);
            if self.mods[i].error.is_none() {
                eprintln!("omnix mods: {name}: reloaded");
            }
        }
    }

    /// Writes what other threads read about the mods.
    pub(crate) fn publish(&self) {
        let list = self.mods.iter().map(Mod::summary).collect();
        *self
            .shared
            .summaries
            .write()
            .unwrap_or_else(|p| p.into_inner()) = list;
        self.frame("mod.list", json!({"mods": self.infos()}), None);
    }

    pub(crate) fn infos(&self) -> Vec<ModInfo> {
        let tools = self
            .shared
            .tools
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let commands = self
            .shared
            .commands
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        self.mods
            .iter()
            .map(|m| ModInfo {
                commands: commands
                    .iter()
                    .filter(|c| c.r#mod == m.name)
                    .map(|c| {
                        let mut row = json!({"name": c.name, "description": c.spec["description"]});
                        if let Some(hint) = c.spec.get("argumentHint") {
                            row["argumentHint"] = hint.clone();
                        }
                        row
                    })
                    .collect(),
                tools: tools
                    .iter()
                    .filter(|t| t.r#mod == m.name)
                    .map(|t| t.tool_name())
                    .collect(),
                panes: self.pane_rows(&m.name),
                name: m.name.clone(),
                version: m.manifest.version.clone(),
                description: m.manifest.description.clone(),
                scope: m.kind,
                enabled: m.enabled,
                loaded: m.env.is_some(),
                error: m.error.clone(),
                root: one_form(&m.root),
                project: m.project.as_deref().map(one_form),
            })
            .collect()
    }

    /// Reports `line` for mod `name`: to stderr always, and to the session's
    /// transcript while a dev folder is loaded.
    pub(crate) fn notice(&self, name: &str, session: Option<&str>, line: String) {
        (self.cfg.notices)(&Notice {
            r#mod: name.to_string(),
            session: session.map(str::to_string),
            line,
            transcript: !self.cfg.dev_dirs.is_empty(),
        });
    }

    // ---- the loop ------------------------------------------------------

    pub(crate) fn run(&mut self, rx: &Receiver<Msg>, ready: Option<Sender<()>>) {
        self.drain();
        if let Some(ready) = ready {
            let _ = ready.send(());
        }
        while !self.stopped {
            self.shared.beat();
            self.drain();
            let now = Instant::now();
            let wait = self
                .timers
                .iter()
                .map(|t| t.due.saturating_duration_since(now))
                .min()
                .unwrap_or(Duration::from_millis(500))
                .min(Duration::from_millis(250));
            match rx.recv_timeout(wait) {
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.drain();
            self.fire_timers();
            self.drain();
            self.watchdog();
            self.poll();
        }
        self.close();
    }

    /// Drops every kept value before its environment.
    pub(crate) fn close(&mut self) {
        self.invs.clear();
        self.disps.clear();
        for m in &mut self.mods {
            m.unload();
        }
    }

    /// Whether `Msg::Shutdown` arrived.
    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Dispatch {
                event,
                e,
                scope,
                cause,
                core,
                reply,
            } => {
                let above = cause.and_then(|c| self.causes.get(&c).cloned());
                let core = match core {
                    CoreSpec::Fixed(v) => Core::Fixed(v),
                    CoreSpec::Caller => Core::Caller(reply.clone()),
                };
                self.start(
                    &event,
                    e,
                    scope,
                    above,
                    json!({"plugin": "engine", "tier": "core"}),
                    core,
                    Done::Caller(reply),
                    Select::All,
                );
            }
            Msg::CoreDone { id, result } => {
                self.causes.remove(&id);
                if let Some(cont) = self.cores.remove(&id) {
                    self.deliver(cont, result);
                }
            }
            Msg::OpDone { id, result } => {
                self.causes.remove(&id);
                if let Some(cont) = self.ops_out.remove(&id) {
                    self.deliver(cont, result.map(|v| json!({"value": v})));
                }
            }
            Msg::Admin(f) => f(self),
            Msg::Shutdown => self.stopped = true,
        }
    }

    /// Takes every piece of work natives pushed, until none is left.
    fn drain(&mut self) {
        while let Some(work) = runtime::take_work() {
            self.work(work);
        }
    }

    fn work(&mut self, work: Work) {
        match work {
            Work::Settled { inv, ok, payload } => self.settled(inv, ok, payload),
            Work::Next {
                inv, e, res, rej, ..
            } => {
                let Some(env) = self.invs.get(&inv).map(|i| i.reg.0) else {
                    return;
                };
                let token = runtime::fresh_id();
                if let Some(m) = self.mod_of(env) {
                    m.tokens.insert(token, (res, rej, Caller::Inv(inv)));
                }
                self.next(inv, &e, token);
            }
            Work::Op {
                env,
                caller,
                op,
                args,
                res,
                rej,
            } => {
                let token = runtime::fresh_id();
                if let Some(m) = self.mod_of(env) {
                    m.tokens.insert(token, (res, rej, caller));
                } else {
                    return;
                }
                if let Caller::Inv(inv) = caller
                    && let Some(i) = self.invs.get_mut(&inv)
                {
                    i.ops += 1;
                    i.touched = Instant::now();
                }
                self.op(env, caller, &op, &args, token);
            }
            Work::Timer { env, id, ms, every } => {
                // An interval runs at most every `MIN_EVERY_MS`, so a mod cannot
                // saturate the mods thread.
                let floor = if every { MIN_EVERY_MS } else { 1.0 };
                let ms = if ms.is_finite() && ms >= floor {
                    ms
                } else {
                    floor
                };
                self.timers.push(Timer {
                    due: Instant::now() + Duration::from_millis(ms as u64),
                    kind: TimerKind::Mod { env, id, ms, every },
                });
            }
            Work::CancelTimer { env, id } => {
                self.timers.retain(|t| {
                    !matches!(t.kind, TimerKind::Mod { env: e, id: i, .. } if e == env && i == id)
                });
            }
            Work::Log { env, text } => {
                // The panic test's one door (`mods::tests`).
                #[cfg(test)]
                if text == "omnix-test-panic" {
                    panic!("a test asked the mods thread to panic");
                }
                let name = self
                    .mods
                    .iter()
                    .find(|m| m.env_id() == Some(env))
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                eprintln!("{name}: {text}");
            }
        }
    }

    pub(crate) fn mod_of(&mut self, env: u64) -> Option<&mut Mod> {
        self.mods.iter_mut().find(|m| m.env_id() == Some(env))
    }

    pub(crate) fn mod_index(&self, env: u64) -> Option<usize> {
        self.mods.iter().position(|m| m.env_id() == Some(env))
    }

    // ---- dispatch ------------------------------------------------------

    /// Starts a dispatch of `event`. `above` is what lies above it through
    /// calls on `$` (and the call that raised it); `select` says whose
    /// registrations its chain takes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &mut self,
        event: &str,
        e: Value,
        scope: Scope,
        above: Option<(Vec<RegKey>, Option<RegKey>)>,
        origin: Value,
        core: Core,
        done: Done,
        select: Select,
    ) -> u64 {
        let mut links = Vec::new();
        for m in &self.mods {
            let Some(env) = m.env_id() else { continue };
            let taken = match select {
                Select::All => true,
                Select::Except(other) => env != other,
                Select::Only(one) => env == one,
                Select::Nothing => false,
            };
            if !taken || !m.enabled || !m.summary().applies(&scope) {
                continue;
            }
            for (r, reg) in m.regs.iter().enumerate() {
                if events::pattern_matches(&reg.pattern, event) {
                    links.push((env, r));
                }
            }
        }
        let (via, skip) = above.unwrap_or_default();
        let did = runtime::fresh_id();
        let asked = e["origin"]["kind"] == "person";
        self.disps.insert(
            did,
            Disp {
                asked,
                event: event.to_string(),
                scope,
                links,
                via,
                skip,
                origin,
                core,
                done,
                inst: self.ui.next_inst.take(),
            },
        );
        self.step(did, 0, e, Cont::Final(did));
        did
    }

    /// Runs the chain of dispatch `did` from link `from` on `e`, answering
    /// `cont`.
    fn step(&mut self, did: u64, from: usize, e: Value, cont: Cont) {
        let Some(disp) = self.disps.get(&did) else {
            return;
        };
        let links = disp.links.clone();
        let via = disp.via.clone();
        let skip = disp.skip;
        let e_text = e.to_string();
        for (j, key) in links.iter().enumerate().skip(from) {
            if Some(*key) == skip {
                continue;
            }
            let Some(i) = self.mod_index(key.0) else {
                continue;
            };
            let m = &self.mods[i];
            if !m.enabled {
                continue;
            }
            let Some(reg) = m.regs.get(key.1) else {
                continue;
            };
            let Some(env) = m.env.as_ref() else { continue };
            match env.matches(&reg.matcher, &e_text) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(reason) => {
                    let (name, event) = (m.name.clone(), self.disps[&did].event.clone());
                    let session = self.disps[&did].scope.session.clone();
                    self.notice(
                        &name,
                        session.as_deref(),
                        failure_line(&name, &event, "hook's matcher", &reason),
                    );
                    continue;
                }
            }
            if via.contains(key) {
                if reg.handler.is_some() {
                    self.invoke(did, j, e, cont, Phase::Reentry, None);
                    return;
                }
                continue;
            }
            self.invoke(did, j, e, cont, Phase::Hook, None);
            return;
        }
        self.core(did, e, cont);
    }

    /// Runs link `j` of `did` (its hook, or its `.catch` handler) on `e`.
    fn invoke(
        &mut self,
        did: u64,
        j: usize,
        e: Value,
        cont: Cont,
        phase: Phase,
        error: Option<(bool, Value)>,
    ) {
        let Some(disp) = self.disps.get(&did) else {
            return;
        };
        let key = disp.links[j];
        let event = disp.event.clone();
        let origin = disp.origin.clone();
        let Some(i) = self.mod_index(key.0) else {
            self.step(did, j + 1, e, cont);
            return;
        };
        let name = self.mods[i].name.clone();
        let budget = match phase {
            Phase::Hook | Phase::Task => self.cfg.budget,
            Phase::Catch { .. } | Phase::Reentry => self.cfg.catch_budget,
        };
        let id = runtime::fresh_id();
        self.invs.insert(
            id,
            Inv {
                did,
                link: j,
                reg: key,
                event: event.clone(),
                mod_name: name.clone(),
                e: e.clone(),
                cont,
                phase,
                budget,
                own: Duration::ZERO,
                calls: 0,
                pending: 0,
                last: None,
                forward: false,
                dead: false,
                ops: 0,
                waiters: Vec::new(),
                sleeping: None,
                touched: Instant::now(),
            },
        );
        let (called, err) = match (phase, error) {
            (Phase::Reentry, _) => (false, json!({"kind": "re-entry"})),
            (_, Some((called, err))) => (called, err),
            _ => (false, Value::Null),
        };
        let nx = json!({
            "event": event,
            "origin": origin,
            "hook": format!("{name}'s {event} hook"),
            "ms": budget.as_millis() as u64,
            "catch": matches!(phase, Phase::Catch { .. } | Phase::Reentry),
            "called": called,
            "error": err,
            "keep": event == "engine.create" || event == "ui.render",
        })
        .to_string();
        let m = &self.mods[i];
        let Some(env) = m.env.as_ref() else { return };
        let reg = &m.regs[key.1];
        let hook = match phase {
            Phase::Hook | Phase::Task => reg.hook.clone(),
            Phase::Catch { .. } | Phase::Reentry => match &reg.handler {
                Some(h) => h.clone(),
                None => return,
            },
        };
        let Some(dollar) = env.dollar().cloned() else {
            return;
        };
        let e_text = e.to_string();
        let deadline = Instant::now() + budget;
        let entered = env.enter(Caller::Inv(id), deadline, |ctx, internal| {
            let invoke: rquickjs::Function = internal.get("invoke")?;
            let hook = hook.restore(ctx)?;
            let dollar = dollar.restore(ctx)?;
            invoke.call::<_, ()>((id as f64, hook, dollar, e_text, nx))
        });
        self.after_entry(id, entered.elapsed, entered.tripped, entered.result.err());
    }

    /// Books an entry's time against invocation `id` and fails it if the
    /// budget stopped it or an exception escaped.
    fn after_entry(&mut self, id: u64, elapsed: Duration, tripped: bool, error: Option<String>) {
        let Some(inv) = self.invs.get_mut(&id) else {
            return;
        };
        inv.own += elapsed;
        inv.touched = Instant::now();
        let budget = inv.budget;
        if tripped || inv.own >= budget {
            self.fail(id, Failure::Timeout(budget));
        } else if let Some(message) = error {
            self.fail(id, Failure::Threw { message, at: None });
        }
    }

    /// The core of dispatch `did`, on `e`.
    fn core(&mut self, did: u64, e: Value, cont: Cont) {
        let Some(disp) = self.disps.get(&did) else {
            return;
        };
        match &disp.core {
            Core::Fixed(v) => {
                let v = v.clone();
                self.deliver(cont, Ok(v));
            }
            Core::Caller(reply) => {
                let id = runtime::fresh_id();
                let reply = reply.clone();
                self.causes.insert(id, (disp.via.clone(), None));
                self.cores.insert(id, cont);
                if reply.send(Reply::Core { id, e }).is_err() {
                    self.cores.remove(&id);
                    self.causes.remove(&id);
                    self.deliver(cont, Err("the caller is gone".into()));
                }
            }
            Core::Op { op, owner } => {
                let op = op.clone();
                let owner = *owner;
                let scope = disp.scope.clone();
                let above = (disp.via.clone(), disp.skip);
                ops::run(self, &op, e, owner, scope, above, cont);
            }
            Core::Run { env, kind, id, arg } => {
                let (env, kind, id, arg) = (*env, *kind, *id, arg.clone());
                self.run_task(did, env, kind, id, arg, cont);
            }
        }
    }

    /// Runs a timer's function or a noun's method as a task invocation.
    fn run_task(
        &mut self,
        did: u64,
        env: u64,
        kind: &'static str,
        id: u64,
        arg: Option<String>,
        cont: Cont,
    ) {
        let Some(i) = self.mod_index(env) else {
            self.deliver(cont, Ok(json!({"value": null})));
            return;
        };
        let name = self.mods[i].name.clone();
        let inv = runtime::fresh_id();
        let event = self
            .disps
            .get(&did)
            .map(|d| d.event.clone())
            .unwrap_or_default();
        self.invs.insert(
            inv,
            Inv {
                did,
                link: usize::MAX,
                reg: (env, usize::MAX),
                event,
                mod_name: name,
                e: Value::Null,
                cont,
                phase: Phase::Task,
                budget: self.cfg.budget,
                own: Duration::ZERO,
                calls: 0,
                pending: 0,
                last: None,
                forward: false,
                dead: false,
                ops: 0,
                waiters: Vec::new(),
                sleeping: None,
                touched: Instant::now(),
            },
        );
        let Some(m) = self.mods.get(i) else { return };
        let Some(e) = m.env.as_ref() else { return };
        let deadline = Instant::now() + self.cfg.budget;
        let entered = e.enter(Caller::Inv(inv), deadline, |_ctx, internal| {
            let run: rquickjs::Function = internal.get("run")?;
            match &arg {
                Some(a) => run.call::<_, ()>((inv as f64, kind, id as f64, a.clone())),
                None => run.call::<_, ()>((inv as f64, kind, id as f64)),
            }
        });
        self.after_entry(inv, entered.elapsed, entered.tripped, entered.result.err());
    }

    /// `next(e)` from invocation `inv`, answering promise `token`.
    fn next(&mut self, inv: u64, e_text: &str, token: u64) {
        let Some(this) = self.invs.get(&inv) else {
            return;
        };
        let env = this.reg.0;
        if this.dead && !matches!(this.phase, Phase::Catch { .. } | Phase::Reentry) {
            self.settle_token(env, token, Err("the hook already ended".into()));
            return;
        }
        let mut e: Value = match serde_json::from_str(e_text) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                self.settle_token(env, token, Err("next() takes the event, an object".into()));
                return;
            }
        };
        // Pinned fields: a missing one is put back, a changed one fails
        // the hook.
        for field in events::pinned(&this.event) {
            match (this.e.get(*field), e.get(*field)) {
                (Some(old), None) => {
                    e[*field] = old.clone();
                }
                (Some(old), Some(new)) if old != new => {
                    let field = field.to_string();
                    self.settle_token(
                        env,
                        token,
                        Err(format!("next() changed the pinned field `{field}`")),
                    );
                    self.fail(inv, Failure::Pinned(field));
                    return;
                }
                (None, Some(_)) => {
                    if let Value::Object(map) = &mut e {
                        map.remove(*field);
                    }
                }
                _ => {}
            }
        }
        let this = &self.invs[&inv];
        let (did, link, phase) = (this.did, this.link, this.phase);
        // A `.catch` handler's `next` replays what its hook's settled to,
        // and runs beneath only when the hook never called it; a second
        // call replays its own first.
        let replay_from = match phase {
            Phase::Catch { of } if self.invs.get(&of).is_some_and(|h| h.calls > 0) => Some(of),
            Phase::Catch { .. } | Phase::Reentry if this.calls > 0 => Some(inv),
            _ => None,
        };
        if let Some(from) = replay_from {
            let Some(source) = self.invs.get_mut(&from) else {
                self.settle_token(env, token, Err("nothing to replay".into()));
                return;
            };
            match source.last.clone() {
                Some(result) => self.settle_token(env, token, result),
                None => {
                    source.waiters.push((inv, token));
                    if let Some(this) = self.invs.get_mut(&inv) {
                        this.pending += 1;
                    }
                }
            }
            return;
        }
        if let Some(this) = self.invs.get_mut(&inv) {
            this.calls += 1;
            this.pending += 1;
            this.touched = Instant::now();
        }
        self.step(did, link + 1, e, Cont::Next { inv, token });
    }

    /// Invocation `inv`'s promise settled.
    fn settled(&mut self, inv: u64, ok: bool, payload: Option<String>) {
        let Some(this) = self.invs.get(&inv) else {
            return;
        };
        if this.dead {
            return;
        }
        if this.phase == Phase::Task {
            let cont = this.cont;
            let failure = (!ok).then(|| Failure::from_described(payload.as_deref().unwrap_or("")));
            let value = payload
                .as_deref()
                .filter(|_| ok)
                .and_then(|p| serde_json::from_str::<Value>(p).ok())
                .unwrap_or(Value::Null);
            if let Some(failure) = failure {
                let (name, event) = (this.mod_name.clone(), this.event.clone());
                self.notice(
                    &name,
                    None,
                    failure_line(&name, &event, "hook", &failure.reason()),
                );
            }
            if let Some(this) = self.invs.get_mut(&inv) {
                this.dead = true;
            }
            self.invs.remove(&inv);
            self.deliver(cont, Ok(json!({"value": value})));
            return;
        }
        if !ok {
            let failure = Failure::from_described(payload.as_deref().unwrap_or(""));
            self.fail(inv, failure);
            return;
        }
        let Some(text) = payload else {
            self.fail(inv, Failure::Nothing);
            return;
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                self.fail(inv, Failure::Shape(format!("JSON ({e})")));
                return;
            }
        };
        let this = &self.invs[&inv];
        if let Err(expected) = events::check_result(&this.event, &value) {
            self.fail(inv, Failure::Shape(expected));
            return;
        }
        // An answer that refuses after `next` resolved fails the hook.
        let refuses_late = this.calls > 0
            && match this.event.as_str() {
                "prompt.submit" => value.get("drop").is_some(),
                "plugin.register" => value.get("refuse").is_some(),
                _ => false,
            };
        if refuses_late {
            self.fail(
                inv,
                Failure::Shape("no refusal once next(e) has run".into()),
            );
            return;
        }
        // A tree of this hook's own (not what `next` resolved): its mod
        // drew the site.
        if this.event == "ui.render"
            && value["type"].as_str().is_some_and(|t| t != "engine")
            && this.last.as_ref().and_then(|r| r.as_ref().ok()) != Some(&value)
        {
            self.ui
                .drawn_by
                .insert(this.did, (this.mod_name.clone(), this.reg.0));
        }
        let cont = this.cont;
        if let Some(this) = self.invs.get_mut(&inv) {
            this.dead = true;
        }
        self.deliver(cont, Ok(value));
        self.reap(inv);
    }

    /// Invocation `inv` failed: reported, then its `.catch` answers, or it
    /// is skipped.
    fn fail(&mut self, inv: u64, failure: Failure) {
        let Some(this) = self.invs.get_mut(&inv) else {
            return;
        };
        if this.dead {
            return;
        }
        this.dead = true;
        let (name, event, phase, reg, did, link, e, cont, calls) = (
            this.mod_name.clone(),
            this.event.clone(),
            this.phase,
            this.reg,
            this.did,
            this.link,
            this.e.clone(),
            this.cont,
            this.calls,
        );
        let session = self.disps.get(&did).and_then(|d| d.scope.session.clone());
        let what = match phase {
            Phase::Hook | Phase::Task => "hook",
            Phase::Catch { .. } | Phase::Reentry => "hook's .catch",
        };
        self.notice(
            &name,
            session.as_deref(),
            failure_line(&name, &event, what, &failure.reason()),
        );
        let has_handler = self
            .mod_index(reg.0)
            .and_then(|i| self.mods[i].regs.get(reg.1))
            .is_some_and(|r| r.handler.is_some());
        if phase == Phase::Hook && has_handler && failure != Failure::Reloaded {
            self.invoke(
                did,
                link,
                e,
                cont,
                Phase::Catch { of: inv },
                Some((calls > 0, failure.error())),
            );
            return;
        }
        // Skipped: the chain goes on without it. When it had already run
        // the links beneath, their answer stands and nothing runs twice.
        let source = match phase {
            Phase::Catch { of } => of,
            _ => inv,
        };
        self.skip(source, did, link, e, cont);
    }

    fn skip(&mut self, source: u64, did: u64, link: usize, e: Value, cont: Cont) {
        match self.invs.get_mut(&source) {
            Some(s) if s.last.is_some() && s.pending == 0 => {
                let result = s.last.clone().unwrap_or(Ok(Value::Null));
                self.deliver(cont, result);
            }
            Some(s) if s.pending > 0 => {
                s.forward = true;
                s.cont = cont;
            }
            _ => {
                if link == usize::MAX {
                    self.deliver(cont, Ok(json!({"value": null})));
                } else {
                    self.step(did, link + 1, e, cont);
                }
            }
        }
    }

    /// Sends `result` to whoever `cont` names.
    fn deliver(&mut self, cont: Cont, result: Result<Value, String>) {
        match cont {
            Cont::Final(did) => self.finish(did, result),
            Cont::Next { inv, token } => {
                let Some(this) = self.invs.get_mut(&inv) else {
                    return;
                };
                this.pending = this.pending.saturating_sub(1);
                this.last = Some(result.clone());
                this.touched = Instant::now();
                let env = this.reg.0;
                let waiters = std::mem::take(&mut this.waiters);
                let forward = (this.forward && this.pending == 0).then_some(this.cont);
                if forward.is_some() {
                    this.forward = false;
                }
                self.settle_token(env, token, result.clone());
                for (waiter, token) in waiters {
                    let Some(w) = self.invs.get_mut(&waiter) else {
                        continue;
                    };
                    w.pending = w.pending.saturating_sub(1);
                    w.last = Some(result.clone());
                    let env = w.reg.0;
                    self.settle_token(env, token, result.clone());
                }
                if let Some(cont) = forward {
                    self.deliver(cont, result);
                }
                self.reap(inv);
            }
        }
    }

    /// Drops a finished invocation nobody waits on any more.
    fn reap(&mut self, inv: u64) {
        if self
            .invs
            .get(&inv)
            .is_some_and(|i| i.dead && i.pending == 0 && i.waiters.is_empty() && i.ops == 0)
        {
            self.invs.remove(&inv);
        }
    }

    /// Dispatch `did` ends with `result`.
    fn finish(&mut self, did: u64, result: Result<Value, String>) {
        let Some(disp) = self.disps.remove(&did) else {
            return;
        };
        self.ui.last_drawn = self.ui.drawn_by.remove(&did);
        match disp.done {
            Done::Caller(reply) => {
                let _ = reply.send(Reply::Done(result));
            }
            Done::Then(f) => f(self, result),
        }
    }

    /// Resolves (or rejects) promise `token` of environment `env`, then runs
    /// what it woke, booked against whoever awaited it.
    pub(crate) fn settle_token(&mut self, env: u64, token: u64, result: Result<Value, String>) {
        let Some(i) = self.mod_index(env) else {
            return;
        };
        let Some((res, rej, caller)) = self.mods[i].tokens.remove(&token) else {
            return;
        };
        let owner = match caller {
            Caller::Inv(inv) => {
                if let Some(this) = self.invs.get_mut(&inv) {
                    this.touched = Instant::now();
                }
                Some(inv)
            }
            _ => None,
        };
        // A live hook's continuation runs on what is left of its budget;
        // anything else (a hook that already answered, a timer) gets a
        // fresh one, so no continuation runs unbounded.
        let deadline = owner
            .and_then(|inv| self.invs.get(&inv))
            .filter(|i| !i.dead)
            .map(|i| Instant::now() + i.budget.saturating_sub(i.own))
            .unwrap_or_else(|| Instant::now() + self.cfg.budget);
        let Some(e) = self.mods[i].env.as_ref() else {
            return;
        };
        let entered = e.enter(caller, deadline, |ctx, _| match &result {
            Ok(v) => {
                let value = runtime::json_value(ctx, &v.to_string())?;
                res.restore(ctx)?.call::<_, ()>((value,))
            }
            Err(reason) => rej.restore(ctx)?.call::<_, ()>((reason.clone(),)),
        });
        let live = owner
            .and_then(|inv| self.invs.get(&inv))
            .filter(|i| !i.dead);
        match (owner, live) {
            (Some(inv), Some(_)) => {
                self.after_entry(inv, entered.elapsed, entered.tripped, None);
            }
            _ if entered.tripped => {
                let event = owner
                    .and_then(|inv| self.invs.get(&inv))
                    .map_or("clock.every".to_string(), |i| i.event.clone());
                let name = self.mods[i].name.clone();
                let reason = format!("ran past {} ms", self.cfg.budget.as_millis());
                self.notice(&name, None, failure_line(&name, &event, "hook", &reason));
            }
            _ => {}
        }
    }

    /// Answers `cont` with `value` (an op's `{ value }` or `{ deny }`).
    pub(crate) fn answer(&mut self, cont: Cont, value: Value) {
        self.deliver(cont, Ok(value));
    }

    /// The environment invocation `inv` runs in.
    pub(crate) fn inv_env(&self, inv: u64) -> Option<u64> {
        self.invs.get(&inv).map(|i| i.reg.0)
    }

    /// A call on `$` finished for the invocation `caller` names.
    pub(crate) fn op_done(&mut self, caller: Caller) {
        if let Caller::Inv(inv) = caller
            && let Some(this) = self.invs.get_mut(&inv)
        {
            this.ops = this.ops.saturating_sub(1);
            this.touched = Instant::now();
            self.reap(inv);
        }
    }

    /// A call on `$`: the event behind it runs through every hook but the
    /// caller's, then the engine's own answer.
    fn op(&mut self, env: u64, caller: Caller, op: &str, args: &str, token: u64) {
        let args: Vec<Value> = serde_json::from_str(args).unwrap_or_default();
        let (scope, above) = match caller {
            Caller::Inv(inv) => match self.invs.get(&inv) {
                Some(this) => {
                    if this.phase == Phase::Reentry {
                        self.settle_token(
                            env,
                            token,
                            Err("a .catch answering a re-entry cannot call $".into()),
                        );
                        self.op_done(caller);
                        return;
                    }
                    let disp = self.disps.get(&this.did);
                    let mut via = disp.map(|d| d.via.clone()).unwrap_or_default();
                    let reg = this.reg;
                    let skip = (reg.1 != usize::MAX).then_some(reg);
                    if let Some(skip) = skip {
                        via.push(skip);
                    }
                    let scope = disp.map(|d| d.scope.clone()).unwrap_or_default();
                    (scope, (via, skip))
                }
                None => (Scope::default(), (Vec::new(), None)),
            },
            _ => (Scope::default(), (Vec::new(), None)),
        };
        let name = self
            .mod_index(env)
            .map(|i| self.mods[i].name.clone())
            .unwrap_or_default();
        let mut e = ops::event_of(op, &args);
        let noun = ops::noun_call(self, op);
        if !events::OPS.contains(&op) && !events::CALL_FORMS.contains(&op) && noun.is_none() {
            self.settle_token(env, token, Err(ops::not_available(op)));
            self.op_done(caller);
            return;
        }
        // A call form's own event is raised by the host (or, for
        // `command.run`, by the chain here), so no op event goes around it.
        let select = if events::CALL_FORMS.contains(&op) && op != "command.run" {
            Select::Nothing
        } else {
            Select::All
        };
        let undefined_ok = op == "store.get";
        let core = match noun {
            Some((provider, handle)) => Core::Run {
                env: provider,
                kind: "handle",
                id: handle,
                arg: Some(e.to_string()),
            },
            None if op == "command.run" => {
                e["origin"] = json!({"kind": "plugin", "plugin": name});
                // A mod's own `$.command.run`: no client sent it, so it is
                // presented as the desktop's is (`isFullscreen: false`,
                // `columns: 80`).
                e["presentation"] = super::presentation("desktop", None);
                Core::Fixed(json!({
                    "text": format!("/{} ran, and no mod answered it", e["command"].as_str().unwrap_or_default())
                }))
            }
            None => Core::Op {
                op: op.to_string(),
                owner: caller,
            },
        };
        self.start(
            op,
            e,
            scope,
            Some(above),
            json!({"plugin": name, "tier": "user"}),
            core,
            Done::Then(Box::new(move |engine, result| {
                let result = match result {
                    Ok(v) => match (v.get("deny"), v.get("value")) {
                        (Some(Value::String(reason)), _) => Err(reason.clone()),
                        (_, Some(value)) => Ok(value.clone()),
                        // `$.store.get` of an unset key: `undefined`.
                        _ if undefined_ok && v == json!({}) => Ok(json!({UNDEFINED: true})),
                        _ => Ok(v),
                    },
                    Err(e) => Err(e),
                };
                engine.settle_token(env, token, result);
                engine.op_done(caller);
            })),
            select,
        );
    }

    /// Hands a cause id to a worker running an op's core off the thread,
    /// so a dispatch it raises knows what lies above it.
    pub(crate) fn cause_for(&mut self, via: Vec<RegKey>, skip: Option<RegKey>) -> u64 {
        let id = runtime::fresh_id();
        self.causes.insert(id, (via, skip));
        id
    }

    /// The sleep of `$.clock.sleep(ms)`, booked against `owner`'s budget.
    pub(crate) fn sleep(&mut self, owner: Caller, ms: u64, cont: Cont) {
        let now = Instant::now();
        let ends = now + Duration::from_millis(ms);
        match owner {
            Caller::Inv(inv) => {
                let Some(this) = self.invs.get_mut(&inv) else {
                    self.deliver(cont, Ok(json!({"value": null})));
                    return;
                };
                let left = this.budget.saturating_sub(this.own);
                this.sleeping = Some(now);
                self.timers.push(Timer {
                    due: ends.min(now + left),
                    kind: TimerKind::Sleep { inv, cont, ends },
                });
            }
            _ => self.timers.push(Timer {
                due: ends,
                kind: TimerKind::Sleep { inv: 0, cont, ends },
            }),
        }
    }

    fn fire_timers(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut i = 0;
        while i < self.timers.len() {
            if self.timers[i].due <= now {
                due.push(self.timers.remove(i));
            } else {
                i += 1;
            }
        }
        for timer in due {
            match timer.kind {
                TimerKind::Sleep { inv, cont, ends } => {
                    if let Some(this) = self.invs.get_mut(&inv) {
                        if let Some(since) = this.sleeping.take() {
                            this.own += since.elapsed();
                        }
                        let budget = this.budget;
                        if this.own >= budget && Instant::now() < ends {
                            self.deliver(cont, Err(format!("ran past {} ms", budget.as_millis())));
                            self.fail(inv, Failure::Timeout(budget));
                            continue;
                        }
                    }
                    self.deliver(cont, Ok(json!({"value": null})));
                }
                TimerKind::Mod { env, id, ms, every } => {
                    if self.mod_index(env).is_none() {
                        continue;
                    }
                    let event = if every { "clock.every" } else { "clock.after" };
                    self.start(
                        event,
                        json!({"ms": ms}),
                        Scope::default(),
                        None,
                        json!({"plugin": "engine", "tier": "core"}),
                        Core::Run {
                            env,
                            kind: "timer",
                            id,
                            arg: None,
                        },
                        Done::Then(Box::new(move |engine, result| {
                            let refused = result
                                .as_ref()
                                .map(|v| v.get("deny").is_some())
                                .unwrap_or(true);
                            if every && !refused && engine.mod_index(env).is_some() {
                                engine.timers.push(Timer {
                                    due: Instant::now() + Duration::from_millis(ms as u64),
                                    kind: TimerKind::Mod { env, id, ms, every },
                                });
                            } else if let Some(i) = engine.mod_index(env) {
                                let _ = engine.mods[i].env.as_ref().map(|e| {
                                    let deadline = Instant::now() + e.budget();
                                    e.enter(Caller::Env(env), deadline, |_ctx, internal| {
                                        let forget: rquickjs::Function = internal.get("forget")?;
                                        forget.call::<_, ()>(("timer", id as f64))
                                    })
                                });
                            }
                        })),
                        Select::All,
                    );
                }
            }
        }
    }

    /// Fails an invocation that awaits a promise nothing will settle: one
    /// with no `next`, no call on `$` and no sleep in flight for `STUCK`.
    fn watchdog(&mut self) {
        let stuck: Vec<u64> = self
            .invs
            .iter()
            .filter(|(_, i)| {
                !i.dead
                    && i.pending == 0
                    && i.ops == 0
                    && i.sleeping.is_none()
                    && i.touched.elapsed() >= STUCK
            })
            .map(|(id, _)| *id)
            .collect();
        for inv in stuck {
            self.fail(inv, Failure::NeverSettled);
        }
    }
}

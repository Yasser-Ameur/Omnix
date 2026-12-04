//! In-memory session state the server keeps beyond the run log: the
//! running flag (a second turn while one runs is 409) and the broadcast
//! channel that fans a turn's events out to every `/events` subscriber. The
//! log under `<home>/runs/<id>/log.jsonl` is the store (`docs/omnix.md`
//! 4.10); this map holds nothing durable, so losing it on a restart only
//! means a session's next `GET .../events` starts a fresh, subscriber-less
//! channel, never lost data.
//!
//! `Sessions` also carries one server wide broadcast channel, the firehose
//! `GET /events` and `GET /sessions/{id}/wait` both read from
//! (`docs/omnix.md` 4.10): every state transition worth telling a client
//! about (a session created, a turn's start or end, a park, a decision, or
//! its title appearing) sends this session's current row (the same shape
//! `GET /sessions` returns for one id) through `notify`.
//!
//! A deleted session (`DELETE /sessions/{id}`) is remembered
//! here for the rest of the process as a tombstone: every lookup reads it as
//! absent, and a turn still unwinding after a forced delete neither
//! registers it again nor leaves its folder behind (`finish_turn`, `park`).
//! A folder that stays locked past the retries is listed in
//! `<home>/deleted-runs`, so the next boot keeps it deleted and removes it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use omnix::conventions::instructions::Instructions;
use omnix::conventions::permissions::Rules;
use omnix::conventions::settings;
use omnix::log;
use omnix::model::Steer;
use omnix::tools::sandbox::{self, Floor, Mode, Policy};

use crate::rowcache;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// One item as it is appended to the log and fanned out to subscribers: the
/// item kind (`"text.delta"`, `"usage"`, `"turn.done"`, ...), its JSON
/// payload, and the `seq` the log wrote it with, sent
/// under the log's writer lock; an item whose write failed is never sent.
#[derive(Debug, Clone)]
pub struct LogEvent {
    pub kind: String,
    pub data: Value,
    pub seq: u64,
}

/// One firehose frame: a row, or `{id, deleted: true}`
/// for a deleted session, with its SSE text formatted once, by whichever
/// `GET /events` subscriber writes it first, and shared by every other.
#[derive(Debug)]
pub struct Fire {
    pub row: Value,
    sse: std::sync::OnceLock<String>,
}

impl Fire {
    pub fn new(row: Value) -> Arc<Fire> {
        Arc::new(Fire {
            row,
            sse: std::sync::OnceLock::new(),
        })
    }

    /// A server wide event that is no session's row (`mcp.status`): `kind` and
    /// its data, sent as its own SSE event.
    pub fn event(kind: &str, data: Value) -> Arc<Fire> {
        Fire::new(json!({"event": kind, "data": data}))
    }

    /// `session.deleted {id}`, `session.changed <row>` or an `event`'s own
    /// kind, as one SSE frame.
    pub fn sse(&self) -> &str {
        self.sse.get_or_init(|| {
            if let Some(kind) = self.row["event"].as_str() {
                format!("event: {kind}\ndata: {}\n\n", self.row["data"])
            } else if self.row["deleted"] == true {
                let data = json!({"id": self.row["id"]});
                format!("event: session.deleted\ndata: {data}\n\n")
            } else {
                format!("event: session.changed\ndata: {}\n\n", self.row)
            }
        })
    }
}

/// The parked call a session is waiting on, so `POST .../decisions` can
/// check the tool call it was given still matches (`docs/omnix.md` 4.10): a
/// decision for a session that is not parked, or names a different call, is
/// a 409, not a decision `run.rs` should try to resume. Only `tool_call_id`
/// is kept: the decision body never carries `approval_id` back
/// (`docs/omnix.md` 4.10), so nothing here needs it either.
#[derive(Debug, Clone)]
pub struct Parked {
    pub tool_call_id: String,
    /// A bridge park (`park_bridge`): the turn's own thread still drives
    /// its CLI. A loop park's turn ended at the park.
    pub bridge: bool,
}

/// A turn's `POST /sessions/{id}/turns` pins: its model, effort and mode,
/// each `None` when the request named none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnPin {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
}

/// `Sessions::raise_effort` on a session already locked.
fn raise_in(session: &mut SessionState, level: &str, running: Option<&str>) -> bool {
    let current = session.pin.effort.as_deref().or(running);
    let raises = crate::turn::effort_raises(level, current);
    if raises {
        session.pin.effort = Some(level.to_string());
    }
    raises
}

struct SessionState {
    running: bool,
    /// How many threads drive one of this session's turns right now
    /// (`Sessions::driving`): a turn parked on a bridge approval still has
    /// one, its CLI alive, while one parked on the own loop has none.
    drivers: usize,
    parked: Option<Parked>,
    /// Bumped on every turn start and every cleared park, so `fork` sees a
    /// turn that started and ended between two reads of the flags.
    generation: u64,
    /// Flipped by `POST .../abort`; `Limits::should_stop` in `run.rs` reads
    /// it once per loop iteration. Reset to `false` at the start of every
    /// turn (`try_start_turn`), so an old abort never reaches into a turn
    /// that had not started yet when it was requested.
    stop: Arc<AtomicBool>,
    /// Bumped wherever `stop` is set by a person or a delete, so
    /// the usage guard, which sets the flag itself to end a run early, can
    /// tell whether a Stop landed meanwhile (`stop_count`).
    stop_seq: u64,
    /// The id `POST .../turns` answered for the turn in flight, which a
    /// steer's `expected_turn` must match; kept across a park and across
    /// the turns its leftover steers start, cleared when the turn ends.
    turn: Option<String>,
    /// The running turn's own pins, for the turns its leftover steers
    /// start; kept and cleared with `turn`.
    pin: TurnPin,
    /// The plugin that started a turn through its `Host`, with that turn's
    /// id: it names the turn in flight only while `turn` still holds that
    /// id, so a disable aborts that plugin's turn and never a later one.
    starter: Option<(String, String)>,
    /// Steers the running turn has not taken yet, oldest first,
    /// each with who sent it.
    steers: VecDeque<Steer>,
    tx: broadcast::Sender<LogEvent>,
    /// Whether this server process has run the session's prompt hooks for
    /// a prompt they let through yet.
    prompted: bool,
    /// The CLAUDE.md files and auto memory this server read for the
    /// session on its first turn here or since its last compaction, with
    /// the session log's compaction count at that read (`instructions`).
    instructions: Option<(usize, Instructions)>,
    /// The CLI's own tool use ids whose bridge permission park a Stop
    /// answered as an `aborted` denial (`stop_answered`).
    stop_answered: HashSet<String>,

    /// The checkpoint of the latest turn `POST .../turns` started
    /// (`checkpoint.rs`), kept until the next turn's `begin` replaces it.
    checkpoint: Option<Arc<Mutex<crate::checkpoint::Pending>>>,
    /// What auto mode's classifier spent in the turn in flight: replaced fresh
    /// at each turn start (`try_start_turn`).
    auto_spend: Arc<Mutex<omnix::conventions::auto::Spend>>,
    /// Set with `running` while an undo or redo writes files (`hold`): no
    /// turn starts and no steer is taken, yet the row does not read as
    /// running.
    undoing: bool,
    /// The generation whose `turn.done` is being logged (`mark_ending`):
    /// while it is still the current one and the session runs, the turn
    /// has ended for its clients and only its owner's end is left.
    ending: Option<u64>,
    /// When the running turn's usage limit wait ends, in
    /// unix seconds, while it waits (`begin_wait`), and whether `POST
    /// .../continue` asked it to go on at once.
    waiting: Option<i64>,
    resume_now: bool,
}

impl SessionState {
    fn fresh() -> SessionState {
        let (tx, _rx) = broadcast::channel(1024);
        SessionState {
            running: false,
            drivers: 0,
            parked: None,
            generation: 0,
            stop: Arc::new(AtomicBool::new(false)),
            stop_seq: 0,
            turn: None,
            pin: TurnPin::default(),
            starter: None,
            steers: VecDeque::new(),
            tx,
            prompted: false,
            instructions: None,
            stop_answered: HashSet::new(),

            checkpoint: None,
            auto_spend: Arc::default(),
            undoing: false,
            ending: None,
            waiting: None,
            resume_now: false,
        }
    }
}

/// Where `note_plan` keeps the plan readings.
const PLAN_FILE: &str = "plan.json";

/// `(provider, window)` to the share used in percent, its reset
/// and when it was seen.
type PlanReadings = BTreeMap<(String, String), (f64, Option<i64>, i64)>;

struct Inner {
    sessions: Mutex<BTreeMap<String, SessionState>>,
    /// The waiters of bridge requests parked on a decision
    /// (`ServeState::bridge_waiters` is this same map), so a turn that ends
    /// with a bridge park still set answers its waiter (`end_bridge_park`).
    waiters: crate::turn::BridgeWaiters,
    /// Ids `delete` removed, for the life of this process.
    deleted: Mutex<HashSet<String>>,
    /// Ids this process has reopened or created (`reopen`), each with the
    /// lock its first reopen holds throughout, so only callers for the
    /// same id wait on it.
    opened: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    home: PathBuf,
    firehose: broadcast::Sender<Arc<Fire>>,
    /// This server's MCP servers, shared by its sessions.
    mcp: Arc<omnix::mcp_client::Manager>,
    /// Each session's sandbox as this server holds it.
    sandbox: Mutex<HashMap<String, SandboxState>>,
    /// `(plugin, session)` for each session a plugin created or started a turn
    /// in through its `Host` while this process runs: the sessions whose
    /// approvals it may answer.
    driven: Mutex<HashSet<(String, String)>>,
    /// Each session's row as folded from its log
    /// (`rowcache`), brought up to date from the log's length and mtime.
    rows: Mutex<HashMap<String, rowcache::Entry>>,
    /// Each id's row generation, moved by `forget_row` (taken after
    /// `rows`): a refresh that began under an older one is not kept.
    row_gens: Mutex<HashMap<String, u64>>,
    /// The managed settings file a row's mode reads (`settings::managed_path`,
    /// another in a test).
    managed: PathBuf,
    /// Run between a refresh and its keep, for the test that renames there.
    #[cfg(test)]
    refreshed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Whether `rows` changed since the index was last written, and when it
    /// was last written.
    rows_dirty: AtomicBool,
    rows_saved: Mutex<Option<std::time::Instant>>,
    /// The settings a row reads for its `cwd` (keyed with the user's home),
    /// with the mtimes of the files they came from.
    cwd_settings: Mutex<HashMap<(PathBuf, PathBuf), CwdSettings>>,
    /// Each provider's plan windows' latest readings, with their
    /// reset and when they were seen (`note_plan`).
    plan: Mutex<PlanReadings>,
    /// Each session's `flags.json` once read (`flags`).
    flags: Mutex<HashMap<String, Flags>>,
    /// The word indexes `GET /search` reads.
    search: crate::search::Cache,
    /// How many logs, and how many `cwd`s' settings, were read to build
    /// rows, for the tests that hold a warm list to none.
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    settings_reads: std::sync::atomic::AtomicUsize,
}

/// What the settings files make of one `cwd`, for its rows: the sandbox's
/// part, and the default mode once a row asked for it.
#[derive(Clone)]
struct CwdSettings {
    stamps: Vec<Option<u128>>,
    sandbox: sandbox::FromSettings,
    mode: Option<String>,
}

/// The mtime of each file the row's settings come from: the user's, the
/// project's and the local settings, the `--settings` file,
/// the drop-in folder (whose mtime moves when a file is added or removed),
/// the managed file and each drop-in.
fn settings_stamps(cwd: &Path, user_home: &Path, managed: &Path) -> Vec<Option<u128>> {
    let drop_ins = managed.parent().map(|d| d.join("managed-settings.d"));
    [
        Some(user_home.join(".claude").join("settings.json")),
        Some(cwd.join(".claude").join("settings.json")),
        Some(cwd.join(".claude").join("settings.local.json")),
        settings::flag_file(),
        drop_ins,
    ]
    .into_iter()
    // The managed file and each drop-in on its own: editing a drop-in
    // moves its own mtime, not its folder's.
    .chain(settings::managed_files(managed).into_iter().map(Some))
    .map(|path| {
        path.and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
    })
    .collect()
}

/// A session's sandbox while the server runs: its own choice, read from
/// [`SANDBOX_FILE`] once and then held here, so a command that deletes the
/// file changes nothing until a restart; and the narrowest mode the
/// settings named for it ([`Floor`]).
#[derive(Clone, Copy, Debug, Default)]
struct SandboxState {
    loaded: bool,
    choice: Option<Mode>,
    floor: Floor,
}

/// A session's own sandbox choice, `{mode}`, written by `POST
/// /sessions/{id}/sandbox` beside its log (`docs/omnix.md` 4.10's Sandbox).
pub const SANDBOX_FILE: &str = "sandbox.json";

/// A session's own title, written by `POST /sessions/{id}/rename`, or a
/// spawn's `description` as the child is created, beside its
/// log rather than as a log item: an item appended after a turn's last
/// `turn.done` would change the row's `state`, which reads the log's last
/// item.
const TITLE_FILE: &str = "title";

/// `create_session_as`'s refusal of an id whose folder already exists.
const SESSION_ID_TAKEN: &str = "a session with this id already exists";

/// Deleted ids whose run folder could not be removed yet, one per line.
const PENDING_FILE: &str = "deleted-runs";

/// How many parents `Sessions::drives` walks up before it gives up, far
/// past any spawn depth a turn reaches.
const DRIVES_DEPTH: usize = 64;

/// The fewest rows a list hands each of its threads.
const LIST_CHUNK: usize = 64;

/// How many times a row is read again when renames keep landing under it.
const ENTRY_TRIES: usize = 4;

/// How often a list writes the row cache's index at most.
const ROWS_SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest title `rename` keeps, in characters.
pub const TITLE_MAX: usize = 200;

/// A session's archive, pin and read state, kept beside
/// its log rather than as log items, since an item after the last
/// `turn.done` would move the row's `state` (`docs/omnix.md` 4.10, Sessions).
pub const FLAGS_FILE: &str = "flags.json";

/// What [`FLAGS_FILE`] holds: `read` is the last `seq` a client read,
/// `None` for a session from before read state, which reads as read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub archived: bool,
    pub pinned: bool,
    pub read: Option<u64>,
}

impl Flags {
    fn parse(text: &str) -> Flags {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        Flags {
            archived: v["archived"] == true,
            pinned: v["pinned"] == true,
            read: v["read"].as_u64(),
        }
    }

    fn to_json(self) -> Value {
        let mut v = json!({"archived": self.archived, "pinned": self.pinned});
        if let Some(read) = self.read {
            v["read"] = json!(read);
        }
        v
    }
}

/// Which flag a route sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    Archived(bool),
    Pinned(bool),
}

#[derive(Clone)]
pub struct Sessions(Arc<Inner>);

impl Sessions {
    pub fn new(home: PathBuf) -> Sessions {
        let (firehose, _rx) = broadcast::channel(1024);
        let pending = read_pending(&home).into_iter().collect();
        let rows = rowcache::load(&home.join("runs"));
        let sessions = Sessions(Arc::new(Inner {
            sessions: Mutex::new(BTreeMap::new()),
            waiters: Arc::new(Mutex::new(std::collections::HashMap::new())),
            deleted: Mutex::new(pending),
            opened: Mutex::new(HashMap::new()),
            mcp: Arc::new(omnix::mcp_client::Manager::new(&home)),
            home,
            firehose,
            sandbox: Mutex::new(HashMap::new()),
            driven: Mutex::new(HashSet::new()),
            rows: Mutex::new(rows),
            row_gens: Mutex::new(HashMap::new()),
            managed: settings::managed_path(),
            #[cfg(test)]
            refreshed: Mutex::new(None),
            rows_dirty: AtomicBool::new(false),
            rows_saved: Mutex::new(None),
            cwd_settings: Mutex::new(HashMap::new()),
            plan: Mutex::new(BTreeMap::new()),
            flags: Mutex::new(HashMap::new()),
            search: crate::search::Cache::default(),
            #[cfg(test)]
            reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            settings_reads: std::sync::atomic::AtomicUsize::new(0),
        }));
        sessions.seed_plan();
        sessions
    }

    /// The plan gate survives a restart, a crash included. Every
    /// reading that moves is written to `<home>/plan.json` at once
    /// (`note_plan`), and read back here, each with the time it was seen.
    fn seed_plan(&self) {
        let Ok(text) = std::fs::read_to_string(self.0.home.join(PLAN_FILE)) else {
            return;
        };
        let Ok(rows) = serde_json::from_str::<Vec<(String, String, f64, Option<i64>, i64)>>(&text)
        else {
            return;
        };
        let mut plan = self.0.plan.lock().unwrap_or_else(|p| p.into_inner());
        for (provider, window, percent, resets, seen) in rows {
            plan.insert((provider, window), (percent, resets, seen));
        }
    }

    /// Registers a freshly created session (`POST /sessions`), not running,
    /// with a fresh broadcast channel. Called after the session's log header
    /// (and `session` item) are already on disk, so the row `notify` reads
    /// right after this is complete.
    pub fn create(&self, id: &str) {
        self.0
            .opened
            .lock()
            .unwrap()
            .insert(id.to_string(), Arc::default());
        // A list may have folded the log before its title file was written.
        self.forget_row(id);
        // A new session reads unread from its first
        // `turn.done` on; one from before read state has no `read`.
        let _ = self.update_flags(id, |f| f.read = Some(0));
        self.0
            .sessions
            .lock()
            .unwrap()
            .insert(id.to_string(), SessionState::fresh());
        self.notify(id);
    }

    /// Writes a session's log (the header, then its `session` item) and
    /// registers it: `POST /sessions` and a spawned child alike
    /// (`apps/omnix/src/turn.rs`'s `AppSpawner`, `docs/omnix.md` 4.16) go
    /// through this, so a child session is indistinguishable on disk from
    /// one a client created directly, apart from `parent` and `kind`, and a
    /// typed child's `agent`. `title` (a spawn's `description`) is written
    /// to the title file (`TITLE_FILE`), which the row reads before the
    /// first message. Returns the new id.
    #[allow(clippy::too_many_arguments)]
    pub fn create_session(
        &self,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        parent: Option<&str>,
        kind: &str,
        agent: Option<Value>,
        title: Option<&str>,
    ) -> Result<String, String> {
        self.create_session_with(capability, cwd, tools, parent, kind, agent, title, &[])
    }

    /// A top level session that runs as an agent file (the plugin host's
    /// `NewSession::agent`): `create_session`'s, its `session` item also
    /// carrying `main_agent: {path, tool_scope}`, which `turn.rs`'s
    /// `main_agent` reads at each turn's start.
    /// Only tests make one without a plugin now (`create_plugin_session`).
    #[cfg(test)]
    pub fn create_agent_session(
        &self,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        main_agent: Value,
    ) -> Result<String, String> {
        self.create_session_with(
            capability,
            cwd,
            tools,
            None,
            "session",
            None,
            None,
            &[("main_agent", main_agent)],
        )
    }

    /// A top level session a plugin's `Host::create_session` makes: its
    /// `session` item carries `plugin: <id>` (and `main_agent` for an agent
    /// session), so `drives` still knows it after a restart.
    pub fn create_plugin_session(
        &self,
        plugin: &str,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        main_agent: Option<Value>,
    ) -> Result<String, String> {
        let mut extra = vec![("plugin", json!(plugin))];
        if let Some(main_agent) = main_agent {
            extra.push(("main_agent", main_agent));
        }
        self.create_session_with(capability, cwd, tools, None, "session", None, None, &extra)
    }

    /// `create_session` with more fields on the `session` item, `extra`:
    /// an agent session's `main_agent`, the `tool_scope` a child takes from
    /// its parent (`turn.rs`'s `AppSpawner`), the `plugin` that made it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_session_with(
        &self,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        parent: Option<&str>,
        kind: &str,
        agent: Option<Value>,
        title: Option<&str>,
        extra: &[(&str, Value)],
    ) -> Result<String, String> {
        self.create_session_from(
            crate::ids::new_run_id(),
            capability,
            cwd,
            tools,
            parent,
            kind,
            agent,
            title,
            extra,
        )
    }

    /// `create_session_with` starting from the id `first`: an id whose
    /// folder is already taken (another process's session made in the same
    /// clock tick) gives way to a fresh one, at most `ID_TRIES` ids in all.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_session_from(
        &self,
        first: String,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        parent: Option<&str>,
        kind: &str,
        agent: Option<Value>,
        title: Option<&str>,
        extra: &[(&str, Value)],
    ) -> Result<String, String> {
        const ID_TRIES: usize = 5;
        let mut id = first;
        for _ in 1..ID_TRIES {
            match self.create_session_as(
                id.clone(),
                capability,
                cwd,
                tools,
                parent,
                kind,
                agent.clone(),
                title,
                extra,
            ) {
                Err(e) if e == SESSION_ID_TAKEN => id = crate::ids::new_run_id(),
                done => return done,
            }
        }
        self.create_session_as(
            id, capability, cwd, tools, parent, kind, agent, title, extra,
        )
    }

    /// `create_session_with` under an id the caller made first (a worktree is
    /// named after its session, so the id comes before the session's `cwd` is
    /// known).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_session_as(
        &self,
        id: String,
        capability: &str,
        cwd: Option<&str>,
        tools: &[&str],
        parent: Option<&str>,
        kind: &str,
        agent: Option<Value>,
        title: Option<&str>,
        extra: &[(&str, Value)],
    ) -> Result<String, String> {
        // A turn still unwinding after its session was deleted may not hang
        // a new child row off it. The tombstone lock is held until the child
        // is on disk, so a delete either sees the child or refuses it here.
        let deleted = self.0.deleted.lock().unwrap();
        if parent.is_some_and(|p| deleted.contains(p)) {
            return Err("the parent session was deleted".to_string());
        }
        // The folder is claimed exclusively: one another process made in
        // the same clock tick is never written into (`create_session_from`
        // takes a fresh id; a caller with its own id gets the refusal).
        let runs = self.0.home.join("runs");
        std::fs::create_dir_all(&runs).map_err(|e| e.to_string())?;
        let dir = runs.join(&id);
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(SESSION_ID_TAKEN.to_string());
            }
            Err(e) => return Err(e.to_string()),
        }
        log::write_header(
            &dir,
            &id,
            capability,
            "",
            "pending",
            &crate::ids::now_string(),
        )
        .map_err(|e| e.to_string())?;
        let mut data = json!({"cwd": cwd, "tools": tools, "parent": parent, "kind": kind});
        if let Some(agent) = agent {
            data["agent"] = agent;
        }
        for (key, value) in extra {
            data[*key] = value.clone();
        }
        log::append_item(&dir, "session", data).map_err(|e| e.to_string())?;
        if let Some(title) = title {
            std::fs::write(dir.join(TITLE_FILE), session_title(title))
                .map_err(|e| e.to_string())?;
        }
        drop(deleted);
        self.create(&id);
        Ok(id)
    }

    /// Every open session's id, sorted, from `<home>/runs`: the same listing
    /// `GET /sessions` and `GET /events`'s initial `session.list` both walk.
    pub fn list_ids(&self) -> Vec<String> {
        let dir = self.0.home.join("runs");
        let mut ids: Vec<String> = std::fs::read_dir(&dir)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|id| {
                        !id.starts_with(rowcache::INDEX_FILE)
                            && id != crate::search::INDEX_DIR
                            && !self.is_deleted(id)
                    })
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    /// One session's row, the shape `GET /sessions` returns for one id and
    /// `session.changed` carries whole: `None` if its log is not readable
    /// (an id with no session on disk, or a race with `POST /sessions`
    /// still writing its header). Carries what a child agent's card needs
    /// (`docs/omnix.md` 4.16): `kind` and `parent` from the `session` item
    /// (a session with none reads as a top level
    /// `"session"` with no parent), `state` and `activity` derived the same
    /// way `session_state` and `session_activity` document, `tokens` the sum
    /// of every `usage` item's input plus output (`usage_tokens`), `cache_
    /// read` a separate sum of the same items' `cache_read`, `cost_usd` the
    /// sum of every `usage` item's own `cost_usd` (`None` when none carries
    /// one, a session run entirely on a subscription transport), a fork's
    /// three sums over only the `usage` items after its last `fork` item
    /// (the copied ones were paid for by the source), `turns` a
    /// count of `turn.done` items, `tool_calls` a count of `tool.call`
    /// items, and `rate_limits` each provider's latest `rate_limit` item's
    /// data, keyed by its `provider` (`{}` before any). The sessions routes add
    /// `archived`, `pinned` and `unread` from [`FLAGS_FILE`] (`unread`, the
    /// free function's rule), and
    /// `waiting_until` with `state` `waiting` while the turn waits out a
    /// usage limit.
    pub fn row(&self, id: &str) -> Option<Value> {
        self.row_in(id, &mut HashMap::new())
    }

    /// [`Sessions::row`], each `cwd`'s settings checked once per `checked`
    /// (one list), however many rows share it.
    fn row_in(
        &self,
        id: &str,
        checked: &mut HashMap<(PathBuf, PathBuf), CwdSettings>,
    ) -> Option<Value> {
        if self.is_deleted(id) {
            return None;
        }
        let (fold, title) = self.with_entry(id, false, |e| (e.fold.clone(), e.title.clone()))?;
        let fold = &fold;
        let route_item = fold.route();
        // A renamed title wins whole; otherwise the first message names it.
        let title = title.or_else(|| fold.first_user().map(session_title));
        let session_data = fold.session();
        let cwd = session_data
            .and_then(|d| d["cwd"].as_str())
            .map(String::from);
        let parent = session_data
            .and_then(|d| d["parent"].as_str())
            .map(String::from);
        let kind = session_data
            .and_then(|d| d["kind"].as_str())
            .unwrap_or("session")
            .to_string();
        // A typed child's agent type, so a card can say which
        // agent runs, as Claude Code heads its Agent row with it.
        let agent = session_data.and_then(|d| d["agent"]["name"].as_str());
        let awaiting = fold.awaiting();
        let running = self.is_running(id);
        let root = cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let key = (root.clone(), crate::turn::user_home());
        let mut settings = self.settings_for(checked, &key);
        // A turn's own `mode` override (`serve.rs`'s `POST
        // /sessions/{id}/turns`, `docs/omnix.md` 4.10) wins when the last `route` item carried one, the same way
        // `model` and `effort` are remembered above; falls back to the
        // session's settings-resolved default (`resolve_mode`) when no turn
        // ever overrode it, or for a session logged before this field
        // existed.
        let mode = match route_item.and_then(|r| r["mode"].as_str()) {
            Some(mode) => mode.to_string(),
            None if cwd.is_none() => "default".to_string(),
            None => match settings.mode.clone() {
                Some(mode) => mode,
                None => {
                    let mode = self.resolve_mode(&root);
                    settings.mode = Some(mode.clone());
                    self.keep_settings(checked, key, settings.clone());
                    mode
                }
            },
        };
        let state = fold.state(running, awaiting);
        let activity = fold.activity(running, awaiting);
        // The flags beside the log, and the wait's end
        // while the turn waits out a usage limit.
        let flags = self.flags(id);
        let unread = unread(fold, flags.read, awaiting);
        let waiting_until = if running { fold.waiting() } else { None };
        let ended_at = if running || awaiting {
            None
        } else {
            fold.last_done_ts()
        };
        let sandbox = sandbox::status(&self.policy_with(id, &root, settings.sandbox)).to_json();
        let mut row = fold.fields();
        for (key, value) in [
            ("id", json!(id)),
            ("kind", json!(kind)),
            ("agent", json!(agent)),
            ("parent", json!(parent)),
            ("running", json!(running)),
            ("state", json!(state)),
            ("cwd", json!(cwd)),
            ("activity", json!(activity)),
            ("ended_at", json!(ended_at)),
            ("title", json!(title)),
            ("awaiting", json!(awaiting)),
            ("mode", json!(mode)),
            ("sandbox", sandbox),
            ("archived", json!(flags.archived)),
            ("pinned", json!(flags.pinned)),
            ("unread", json!(unread)),
            ("waiting_until", json!(waiting_until)),
            (
                "resume_warn_at",
                json!(resume_warn_at(
                    route_item.and_then(|r| r["provider"].as_str()),
                    ended_at,
                    fold.last_usage()
                )),
            ),
        ] {
            row[key] = value;
        }
        // `worktree`, `best_of` and `goal`.
        crate::goals::flags::row_fields(&mut row, session_data, &self.0.home.join("runs").join(id));
        Some(row)
    }

    /// The settings for `key` (a row's `cwd` and the user's home): from
    /// `checked` when this list already looked, else from the cache when
    /// the files' mtimes still match, else read again.
    fn settings_for(
        &self,
        checked: &mut HashMap<(PathBuf, PathBuf), CwdSettings>,
        key: &(PathBuf, PathBuf),
    ) -> CwdSettings {
        if let Some(found) = checked.get(key) {
            return found.clone();
        }
        let stamps = settings_stamps(&key.0, &key.1, &self.0.managed);
        let cached = self.0.cwd_settings.lock().unwrap().get(key).cloned();
        match cached {
            Some(c) if c.stamps == stamps => {
                checked.insert(key.clone(), c.clone());
                c
            }
            _ => {
                #[cfg(test)]
                self.0.settings_reads.fetch_add(1, Ordering::SeqCst);
                let fresh = CwdSettings {
                    stamps,
                    sandbox: sandbox::resolve(&key.0, &key.1),
                    mode: None,
                };
                self.keep_settings(checked, key.clone(), fresh.clone());
                fresh
            }
        }
    }

    fn keep_settings(
        &self,
        checked: &mut HashMap<(PathBuf, PathBuf), CwdSettings>,
        key: (PathBuf, PathBuf),
        settings: CwdSettings,
    ) {
        checked.insert(key.clone(), settings.clone());
        self.0.cwd_settings.lock().unwrap().insert(key, settings);
    }

    /// Drops `id`'s cached row, so the next one reads its log and title
    /// file again.
    fn forget_row(&self, id: &str) {
        let mut rows = self.0.rows.lock().unwrap();
        *self
            .0
            .row_gens
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default() += 1;
        if rows.remove(id).is_some() {
            self.0.rows_dirty.store(true, Ordering::SeqCst);
        }
    }

    fn row_gen(&self, id: &str) -> u64 {
        self.0
            .row_gens
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    /// Writes the row cache to `<home>/runs/index.jsonl` when it changed
    /// and the last write is older than `every`, deleted sessions left out.
    pub fn save_rows(&self, every: std::time::Duration) {
        let mut saved = self.0.rows_saved.lock().unwrap();
        if !self.0.rows_dirty.load(Ordering::SeqCst) || saved.is_some_and(|at| at.elapsed() < every)
        {
            return;
        }
        self.0.rows_dirty.store(false, Ordering::SeqCst);
        let mut rows = self.0.rows.lock().unwrap().clone();
        rows.retain(|id, _| !self.is_deleted(id));
        if rowcache::save(&self.0.home.join("runs"), &rows).is_err() {
            self.0.rows_dirty.store(true, Ordering::SeqCst);
        }
        *saved = Some(std::time::Instant::now());
    }

    /// The resolved default permission mode for `cwd`, read the same way a
    /// turn resolves it (`turn.rs`'s `build_handler`, `Rules::from_settings`
    /// over `settings::load` against the user's real home, `turn::user_home`,
    /// never `self.0.home`'s `~/.omnix`): `default` when the merged settings
    /// carry no `permissions.defaultMode`, never a fake default a client
    /// could mistake for a real toggle.
    fn resolve_mode(&self, cwd: &Path) -> String {
        let settings = settings::load_with_managed(cwd, &crate::turn::user_home(), &self.0.managed);
        Rules::from_settings(&settings.permissions)
            .mode()
            .to_string()
    }

    /// Every open session's row, in `list_ids` order, skipping any whose log
    /// is not readable: `GET /sessions` and `GET /events`'s initial
    /// `session.list` both build their body this way.
    pub fn list_rows(&self) -> Vec<Value> {
        let ids = self.list_ids();
        // Each row costs a stat of its log at least, so a long list is
        // built on a few threads, each checking a `cwd`'s settings once.
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
            .min(ids.len().div_ceil(LIST_CHUNK))
            .max(1);
        let rows = std::thread::scope(|scope| {
            let parts: Vec<_> = ids
                .chunks(ids.len().div_ceil(threads).max(1))
                .map(|part| {
                    scope.spawn(move || {
                        let mut checked = HashMap::new();
                        part.iter()
                            .filter_map(|id| self.row_in(id, &mut checked))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| part.join().unwrap_or_default())
                .collect()
        });
        self.save_rows(ROWS_SAVE_EVERY);
        rows
    }

    /// Subscribes to the server wide firehose `notify` sends every session's
    /// row through: `GET /events` follows it live, `GET .../wait` polls it
    /// for one id's state without busy looping.
    pub fn subscribe_firehose(&self) -> broadcast::Receiver<Arc<Fire>> {
        self.0.firehose.subscribe()
    }

    /// Rebuilds `id`'s row and broadcasts it to the firehose. A no-op if the
    /// row cannot be built right now (see `row`); the next transition that
    /// calls this will publish it once the log catches up. `pub(crate)`
    /// rather than a method-per-transition: `turn.rs` calls it directly for
    /// the one transition that lives outside this module, a session's title
    /// appearing on its first `user` item.
    pub(crate) fn notify(&self, id: &str) {
        if let Some(row) = self.row(id) {
            let _ = self.0.firehose.send(Fire::new(row));
        }
    }

    /// The state `GET .../wait?until=` asks for, `None` for a session this
    /// server has no log for at all (the caller's 404). `idle` is broader
    /// than `done`: a session with no turn yet is idle but not done, so a
    /// wait for `idle` also succeeds the moment a `done` one would.
    /// Where the first item above `after` starts in `id`'s log, from the
    /// row cache's `seq` to offset index (built on first use, extended as
    /// the log grows); `None` when the log cannot be read.
    pub fn log_offset(&self, id: &str, after: u64) -> Option<u64> {
        self.with_entry(id, true, |e| e.offset_after(after))
            .flatten()
    }

    /// `f` over `id`'s cached row entry brought up to date with its log
    /// (with a complete `seq` to offset index when `indexed`): read in place
    /// while the log's length and mtime match, so nothing is copied, else
    /// taken out, refreshed from the log and put back. A refresh that a
    /// rename or a create forgot while it ran (`forget_row`) is neither kept
    /// nor answered: the entry is read again, so the caller, and a `notify`
    /// after the rename's own, never sees the old title. `None` when the
    /// log cannot be read.
    fn with_entry<R>(
        &self,
        id: &str,
        indexed: bool,
        f: impl FnOnce(&rowcache::Entry) -> R,
    ) -> Option<R> {
        let dir = self.0.home.join("runs").join(id);
        // Each forget is a rename or a create, so a few tries always end.
        for tries_left in (0..ENTRY_TRIES).rev() {
            let stamp = rowcache::stamp(&dir.join(log::FILE_NAME))?;
            let (cached, generation) = {
                let mut rows = self.0.rows.lock().unwrap();
                if let Some(e) = rows.get(id)
                    && (e.len, e.mtime) == stamp
                    && (e.indexed || !indexed)
                {
                    return Some(f(e));
                }
                (rows.remove(id), self.row_gen(id))
            };
            let cached = cached.filter(|e| e.indexed || !indexed);
            let entry = rowcache::refresh(cached, &dir, || {
                std::fs::read_to_string(dir.join(TITLE_FILE)).ok()
            })?;
            #[cfg(test)]
            {
                self.0.reads.fetch_add(1, Ordering::SeqCst);
                let hook = self.0.refreshed.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let mut rows = self.0.rows.lock().unwrap();
            if self.row_gen(id) == generation {
                let out = f(&entry);
                rows.insert(id.to_string(), entry);
                self.0.rows_dirty.store(true, Ordering::SeqCst);
                return Some(out);
            }
            if tries_left == 0 {
                // Renames still landing: never answer this read, which may
                // hold an old title, but the newer entry a rename's own
                // `notify` put back while it still matches the log, or a
                // read taken after it.
                let now = rowcache::stamp(&dir.join(log::FILE_NAME));
                if let Some(newer) = rows.get(id)
                    && Some((newer.len, newer.mtime)) == now
                    && (newer.indexed || !indexed)
                {
                    return Some(f(newer));
                }
                drop(rows);
                let fresh = rowcache::refresh(None, &dir, || {
                    std::fs::read_to_string(dir.join(TITLE_FILE)).ok()
                })?;
                return Some(f(&fresh));
            }
        }
        None
    }

    pub fn wait_state(&self, id: &str, until: &str) -> Option<bool> {
        let dir = self.0.home.join("runs").join(id);
        if self.is_deleted(id) || !dir.join(log::FILE_NAME).is_file() {
            return None;
        }
        let running = self.is_running(id);
        let parked = self.parked(id).is_some();
        let idle = !running && !parked;
        Some(match until {
            "parked" => parked,
            "idle" => idle,
            "done" => {
                idle && log::read(&dir)
                    .map(|items| items.iter().any(|i| i["item"] == "turn.done"))
                    .unwrap_or(false)
            }
            _ => false,
        })
    }

    /// The first time this server touches `id` (its
    /// event stream, its log, or its next turn), repairs its log as a crash
    /// may have left it. A last line cut short is moved aside with a notice
    /// (`log::repair`), and a turn left open (`turn::open_turn`) gets
    /// `turn.done` with reason `crash`, so no turn stays open. That includes
    /// a turn parked on an approval: a bridge park's CLI died with the old
    /// server, and a loop park lives only in that server's memory, so a
    /// decision would 409 and a new turn start over it; nothing can answer
    /// either. The id's own lock is held throughout, so a turn starting
    /// meanwhile waits and is never the one closed, while a first open of
    /// another session goes on; a session this process created, or one
    /// running or parked here, is left alone.
    pub fn reopen(&self, id: &str) {
        let gate: Arc<Mutex<()>> = Arc::default();
        // Locked before anyone else can see it.
        let opened = gate.lock().unwrap();
        let earlier = {
            let mut all = self.0.opened.lock().unwrap();
            match all.get(id) {
                Some(earlier) => Some(earlier.clone()),
                None => {
                    all.insert(id.to_string(), gate.clone());
                    None
                }
            }
        };
        if let Some(earlier) = earlier {
            drop(opened);
            // Waits for that first reopen to finish.
            drop(earlier.lock().unwrap_or_else(|p| p.into_inner()));
            return;
        }
        if self.is_deleted(id) {
            return;
        }
        let busy = self
            .0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|s| s.running || s.parked.is_some());
        if busy {
            return;
        }
        let dir = self.0.home.join("runs").join(id);
        let repaired = log::repair(&dir).unwrap_or(false);
        let Ok(items) = log::read(&dir) else { return };
        // A park of either kind is as dead as the server that held it.
        let crashed = crate::turn::open_turn(&items).is_some() || session_awaiting(&items);
        if crashed {
            // A turn the old server held waiting out a usage
            // limit lived in its memory only; it ends as stopped, not as a
            // crash.
            let reason = if waiting_left_open(&items) {
                "aborted"
            } else if guard_left_open(&items) {
                "usage_guard"
            } else {
                "crash"
            };
            let _ = log::append_item_existing(
                &dir,
                "turn.done",
                json!({"stop": {"type": "other", "reason": reason}, "ts": crate::ids::now_string()}),
            );
        }
        drop(opened);
        if repaired || crashed {
            self.notify(id);
        }
    }

    /// The broadcast sender for `id`, creating a fresh one if the server has
    /// no record of it yet: a session that existed before this process
    /// started, reached through `GET .../events` with no turn running.
    pub fn sender(&self, id: &str) -> broadcast::Sender<LogEvent> {
        let mut guard = self.0.sessions.lock().unwrap();
        // Checked under the sessions lock, as `try_start_turn` does: a
        // tombstone landing between a check and the insert would otherwise
        // bring the deleted id's state back for the life of the process.
        if self.is_deleted(id) {
            return broadcast::channel(1).0;
        }
        guard
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh)
            .tx
            .clone()
    }

    /// `true` and marks the session running when it was idle; `false` when
    /// a turn is already in flight or the session is waiting on a decision,
    /// the caller's signal to answer 409. Registers the session first if
    /// this server has no record of it, so a turn on a session that
    /// outlived a restart still starts. Clears any stale abort flag from a
    /// previous turn, so a turn started after an abort is never stopped
    /// before it does anything. Notifies the firehose on a real start (a
    /// turn beginning, or a decision resuming one), never on the 409 case.
    pub fn try_start_turn(&self, id: &str) -> bool {
        self.reopen(id);
        let started = {
            let mut guard = self.0.sessions.lock().unwrap();
            // Checked under the sessions lock, which `tombstone` holds too:
            // a turn either starts before a delete sees it or never starts.
            if self.is_deleted(id) {
                return false;
            }
            let session = guard
                .entry(id.to_string())
                .or_insert_with(SessionState::fresh);
            if session.running || session.parked.is_some() {
                false
            } else {
                session.running = true;
                session.generation += 1;
                session.stop.store(false, Ordering::Relaxed);
                session.auto_spend = Arc::default();
                true
            }
        };
        if started {
            self.notify(id);
        }
        started
    }

    /// Notes that the running turn's `turn.done` is about to be logged and
    /// sent (`turn.rs`'s `record`), before the log's lock is taken, so a
    /// client that sees it and posts the next turn at once is waited for
    /// (`serve.rs`'s `await_turn_end`) rather than refused. A no-op on a
    /// session that is not running a turn, an undo or redo's hold included.
    pub fn mark_ending(&self, id: &str) {
        if let Some(s) = self.0.sessions.lock().unwrap().get_mut(id)
            && s.running
            && !s.undoing
        {
            s.ending = Some(s.generation);
        }
    }

    /// Whether `id` runs a turn whose `turn.done` is already logged
    /// (`mark_ending`) and that its owner has not ended yet: a post for the
    /// next turn waits on this. False once the turn ends (every end clears
    /// the mark), under a hold, while parked, and once a steer chained
    /// under it (a new generation), so those answer 409 at once.
    pub fn ending(&self, id: &str) -> bool {
        self.0.sessions.lock().unwrap().get(id).is_some_and(|s| {
            s.running && !s.undoing && s.parked.is_none() && s.ending == Some(s.generation)
        })
    }

    /// Marks the calling thread as driving one of `id`'s turns until the
    /// guard drops (`turn.rs`'s `drive` callers), so a resumed decision can
    /// tell a turn whose owner still runs from one that ended at its park.
    pub fn driving(&self, id: &str) -> DriveGuard {
        self.0
            .sessions
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh)
            .drivers += 1;
        DriveGuard {
            sessions: self.clone(),
            id: id.to_string(),
        }
    }

    /// Whether a turn is in flight right now, for the session list a
    /// client draws its background tasks from.
    pub fn is_running(&self, id: &str) -> bool {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|s| s.running && !s.undoing)
    }

    /// Holds `id` for an undo or redo, or says why it cannot:
    /// another undo or redo, a turn running, or one parked. Unlike
    /// `try_start_turn` it bumps no generation, clears no stop flag and
    /// notifies no one, since no turn starts.
    pub fn hold(&self, id: &str) -> Result<(), &'static str> {
        let mut guard = self.0.sessions.lock().unwrap();
        if self.is_deleted(id) {
            return Err("this session is deleted");
        }
        let session = guard
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh);
        if session.undoing {
            return Err("another undo or redo is running");
        }
        if session.parked.is_some() {
            return Err("a turn is waiting for approval");
        }
        if session.running {
            return Err("a turn is running");
        }
        session.running = true;
        session.undoing = true;
        session.ending = None;
        Ok(())
    }

    /// Ends what `hold` started.
    pub fn release(&self, id: &str) {
        if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id) {
            session.running = false;
            session.undoing = false;
        }
    }

    /// Whether this server process has run `id`'s prompt hooks yet
    /// (`mark_prompted`): a session whose log shows the own loop started (a
    /// `user` item with `session_start`) and that has not is one reopened
    /// after a restart, Claude Code's SessionStart `resume`.
    pub fn prompted_here(&self, id: &str) -> bool {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|s| s.prompted)
    }

    /// Records that `id`'s prompt hooks ran for a prompt they let through,
    /// so a blocked turn leaves SessionStart owed and a CLI-only turn in
    /// between changes nothing.
    pub fn mark_prompted(&self, id: &str) {
        let mut sessions = self.0.sessions.lock().unwrap();
        // Checked under the sessions lock `tombstone` takes first, so a
        // delete cannot slip in and leave a deleted id's state behind.
        if self.is_deleted(id) {
            return;
        }
        sessions
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh)
            .prompted = true;
    }

    /// `id`'s workspace instructions, `load`ed on the first call this
    /// server makes for it and the same text on every later one until the
    /// session log's compaction count (`compactions`) moves: Claude Code
    /// reads CLAUDE.md files and auto memory once, as a session starts or
    /// resumes, and again after a compaction, so another session writing
    /// MEMORY.md mid-session leaves this one's system prompt, and its prompt
    /// cache, as they were until a compaction restarts that cache anyway. A
    /// session reopened after a restart reads them again, as a resume does.
    /// The copy stays until `tombstone` or the server exits, one per session
    /// this server has run a turn for: CLAUDE.md files and at most 25 KB of
    /// memory each, accepted since a server runs the sessions one person
    /// opens, and dropping it would change the system prompt mid-session.
    pub fn instructions(
        &self,
        id: &str,
        compactions: usize,
        load: impl FnOnce() -> Instructions,
    ) -> Instructions {
        let cached = |s: &SessionState| {
            s.instructions
                .as_ref()
                .filter(|(at, _)| *at == compactions)
                .map(|(_, i)| i.clone())
        };
        if let Some(i) = self.0.sessions.lock().unwrap().get(id).and_then(cached) {
            return i;
        }
        // Read outside the lock; a racing call's copy for the same count
        // wins.
        let loaded = load();
        let mut sessions = self.0.sessions.lock().unwrap();
        // A session deleted while its turn read the files gets no state
        // back: the check shares `tombstone`'s sessions lock.
        if self.is_deleted(id) {
            return loaded;
        }
        let session = sessions
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh);
        if let Some(i) = cached(session) {
            return i;
        }
        session.instructions = Some((compactions, loaded.clone()));
        loaded
    }

    /// Ends the turn and drops any steer it never took: an aborted turn,
    /// or one that could not start.
    pub fn finish_turn(&self, id: &str) {
        if self.is_deleted(id) {
            self.remove_folder(id);
            return;
        }
        let bridge = self
            .0
            .sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .and_then(|session| {
                session.running = false;
                session.ending = None;
                session.turn = None;
                session.pin = TurnPin::default();
                session.steers.clear();
                session.parked.take_if(|p| p.bridge)
            });
        self.end_bridge_park(bridge);
        self.notify(id);
    }

    /// The bridge requests' waiters, one map with `ServeState`'s.
    /// This server's MCP servers.
    pub fn mcp(&self) -> &Arc<omnix::mcp_client::Manager> {
        &self.0.mcp
    }

    /// Sends a server wide event on the firehose (`Fire::event`).
    pub fn broadcast(&self, kind: &str, data: Value) {
        let _ = self.0.firehose.send(Fire::event(kind, data));
    }

    pub fn bridge_waiters(&self) -> crate::turn::BridgeWaiters {
        self.0.waiters.clone()
    }

    /// A turn ended with a bridge park still set: its CLI is gone, so the
    /// park was taken with the end, and its waiter is answered with a
    /// refusal rather than left to the bridge's 10 minute wait.
    fn end_bridge_park(&self, parked: Option<Parked>) {
        let Some(parked) = parked else {
            return;
        };
        let waiter = self
            .0
            .waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&parked.tool_call_id);
        if let Some(tx) = waiter {
            let reason = "the turn ended before a decision";
            let _ = tx.send(
                json!({"content": reason, "is_error": true, "allow": false, "reason": reason}),
            );
        }
    }

    /// Ends the turn, unless a steer came in too late for it (on
    /// `claude_code` or `codex`, any steer; on the own loop, one that
    /// arrived after its last step): then the session stays running and
    /// the oldest such steer is returned, for the caller to run as the
    /// next turn, under the same turn id. Taken under the lock `steer`
    /// takes, so an accepted steer is always either returned here or taken
    /// by a turn still running, never lost. A stop `request_stop` set
    /// before this took the lock drops every steer instead, as
    /// `finish_turn` does: the client hands them back on the `turn.done`
    /// already logged, so a chained turn would log the same text twice.
    pub fn finish_or_next_steer(&self, id: &str) -> Option<Steer> {
        if self.is_deleted(id) {
            self.remove_folder(id);
            return None;
        }
        let next = {
            let mut guard = self.0.sessions.lock().unwrap();
            let session = guard.get_mut(id)?;
            if session.stop.load(Ordering::Relaxed) {
                session.steers.clear();
            }
            let next = session.steers.pop_front();
            session.ending = None;
            // The CLI is gone either way: a bridge park it left is taken
            // and its waiter answered, and a chained steer runs as this
            // session's turn, running again (the park had cleared it).
            let bridge = session.parked.take_if(|p| p.bridge);
            if next.is_none() {
                session.running = false;
                session.turn = None;
                session.pin = TurnPin::default();
            } else {
                // A new generation: a decision resumed before the chain
                // (`finish_resume`) no longer owns this turn.
                session.running = true;
                session.generation += 1;
            }
            (next, bridge)
        };
        let (next, bridge) = next;
        self.end_bridge_park(bridge);
        if next.is_none() {
            self.notify(id);
        }
        next
    }

    /// Names the turn `try_start_turn` just started, for `steer`'s
    /// `expected_turn`, and keeps its pins for `turn_pin`.
    pub fn set_turn(&self, id: &str, turn: &str, pin: TurnPin) {
        if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id) {
            session.turn = Some(turn.to_string());
            session.pin = pin;
        }
    }

    /// Records `plugin` as the starter of `id`'s turn `turn`, unless that
    /// turn already ended.
    pub fn set_starter(&self, id: &str, turn: &str, plugin: &str) {
        if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id)
            && session.turn.as_deref() == Some(turn)
        {
            session.starter = Some((turn.to_string(), plugin.to_string()));
        }
    }

    /// The plugin that started `id`'s turn in flight, if one did
    /// (`set_starter`): `turn.rs` logs it on that turn's `user` item.
    pub fn starter_now(&self, id: &str) -> Option<String> {
        let sessions = self.0.sessions.lock().unwrap();
        let session = sessions.get(id)?;
        let (turn, plugin) = session.starter.as_ref()?;
        (session.turn.as_deref() == Some(turn.as_str())).then(|| plugin.clone())
    }

    /// Records that `plugin` created session `id` or started a turn in it
    /// (`drives`).
    pub fn mark_driven(&self, plugin: &str, id: &str) {
        self.0
            .driven
            .lock()
            .unwrap()
            .insert((plugin.to_string(), id.to_string()));
    }

    /// Whether `plugin` created session `id` or started a turn in it
    /// through its `Host`, or did so for one of its ancestors: a child
    /// agent's approvals are its root's driver's too. This process's own
    /// record first, else the log: the `session`
    /// item's `plugin`, or any `user` item's, so a restart keeps it, a hit
    /// kept in memory for this run. The walk follows each `session` item's
    /// `parent`, at most `DRIVES_DEPTH` steps.
    pub fn drives(&self, plugin: &str, id: &str) -> bool {
        let mut current = id.to_string();
        for _ in 0..DRIVES_DEPTH {
            let owned = self
                .0
                .driven
                .lock()
                .unwrap()
                .contains(&(plugin.to_string(), current.clone()));
            if owned {
                return true;
            }
            let dir = self.0.home.join("runs").join(&current);
            let items = log::read(&dir).ok().unwrap_or_default();
            let logged = items.iter().any(|i| {
                (i["item"] == "session" || i["item"] == "user") && i["data"]["plugin"] == plugin
            });
            if logged {
                // Kept for this run, so a plugin polling its sessions reads
                // each log once, not at every ask.
                self.mark_driven(plugin, &current);
                self.mark_driven(plugin, id);
                return true;
            }
            let parent = items
                .iter()
                .find(|i| i["item"] == "session")
                .and_then(|i| i["data"]["parent"].as_str())
                .map(String::from);
            match parent {
                Some(parent) if crate::ids::is_run_id(&parent) => current = parent,
                _ => return false,
            }
        }
        false
    }

    /// The sessions whose turn in flight (running or parked) `plugin`
    /// started (`set_starter`), each with that turn's id.
    pub fn started_by(&self, plugin: &str) -> Vec<(String, String)> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| {
                s.starter
                    .as_ref()
                    .is_some_and(|(turn, p)| p == plugin && s.turn.as_ref() == Some(turn))
            })
            .filter_map(|(id, s)| Some((id.clone(), s.turn.clone()?)))
            .collect()
    }

    /// `take_parked` and `request_stop` in one lock, only while `turn` is
    /// still `id`'s turn in flight: `None`, touching nothing, once it is
    /// not, so a later turn is never stopped; else the park taken, if any.
    pub fn stop_turn(&self, id: &str, turn: &str) -> Option<Option<Parked>> {
        let mut guard = self.0.sessions.lock().unwrap();
        if self.is_deleted(id) {
            return None;
        }
        let session = guard.get_mut(id)?;
        // A turn whose park the user already stopped keeps its id on an
        // idle row: there is nothing left to stop.
        if session.turn.as_deref() != Some(turn) || !(session.running || session.parked.is_some()) {
            return None;
        }
        if session.parked.is_some() {
            session.generation += 1;
        }
        session.stop.store(true, Ordering::Relaxed);
        session.stop_seq += 1;
        Some(session.parked.take())
    }

    /// The id `POST .../turns` answered for the turn in flight, `None` when
    /// none runs or the turn was not started by that route (a child's).
    pub fn turn_id(&self, id: &str) -> Option<String> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .and_then(|s| s.turn.clone())
    }

    /// Keeps `pending` as the checkpoint of `id`'s turn in flight.
    pub fn set_checkpoint(&self, id: &str, pending: crate::checkpoint::Pending) {
        if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id) {
            session.checkpoint = Some(Arc::new(Mutex::new(pending)));
        }
    }

    /// The checkpoint `set_checkpoint` kept for `id`'s latest turn.
    pub fn checkpoint(&self, id: &str) -> Option<Arc<Mutex<crate::checkpoint::Pending>>> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .and_then(|s| s.checkpoint.clone())
    }

    /// The pins `POST .../turns` set on the turn in flight, kept across a
    /// park: a steer that turn never took runs on them after a resume too.
    pub fn turn_pin(&self, id: &str) -> TurnPin {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.pin.clone())
            .unwrap_or_default()
    }

    /// Raises the running turn's effort to `level`
    /// when it ranks above the effort the turn runs at, the pin's, else
    /// `running` (the route the turn started on). True when it did, which
    /// is the one case the loop's next request and a chained steer's turn
    /// read it from the pin; the session's own effort is never touched.
    #[cfg(test)]
    pub fn raise_effort(&self, id: &str, level: &str, running: Option<&str>) -> bool {
        let mut guard = self.0.sessions.lock().unwrap();
        let Some(session) = guard.get_mut(id).filter(|s| s.running) else {
            return false;
        };
        raise_in(session, level, running)
    }

    /// Queues `steer` for the running turn (`POST /sessions/{id}/steer`, or
    /// a parent's `agent_send`). The refusal is the 409's reason: no turn
    /// is running (a turn parked on a decision is not), or `expected` names
    /// another turn.
    pub fn steer(
        &self,
        id: &str,
        steer: Steer,
        expected: Option<&str>,
    ) -> Result<(), &'static str> {
        let mut guard = self.0.sessions.lock().unwrap();
        let session = guard
            .get_mut(id)
            .filter(|s| s.running && !s.undoing && !self.is_deleted(id))
            .ok_or("no turn is running")?;
        if expected.is_some_and(|t| session.turn.as_deref() != Some(t)) {
            return Err("another turn is running");
        }
        session.steers.push_back(steer);
        Ok(())
    }

    /// [`Sessions::steer`] that also raises the turn's effort
    /// (`raise_effort`) in the same lock, before the steer is queued: the
    /// request that carries the steer's text already runs at the level, and
    /// a refused steer raises nothing. `raise` is the level and the effort
    /// the turn started on; true when it raised.
    pub fn steer_raising(
        &self,
        id: &str,
        steer: Steer,
        expected: Option<&str>,
        raise: (&str, Option<&str>),
    ) -> Result<bool, &'static str> {
        let mut guard = self.0.sessions.lock().unwrap();
        let session = guard
            .get_mut(id)
            .filter(|s| s.running && !s.undoing && !self.is_deleted(id))
            .ok_or("no turn is running")?;
        if expected.is_some_and(|t| session.turn.as_deref() != Some(t)) {
            return Err("another turn is running");
        }
        let raised = raise_in(session, raise.0, raise.1);
        session.steers.push_back(steer);
        Ok(raised)
    }

    /// Every steer the running turn has not taken yet, oldest first, for
    /// `run.rs`'s step boundary (`RunLog::with_steers`).
    pub fn take_steers(&self, id: &str) -> Vec<Steer> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .map(|s| s.steers.drain(..).collect())
            .unwrap_or_default()
    }

    /// Returns steers `take_steers` handed out but nobody delivered, ahead
    /// of any that came in since.
    pub fn put_back_steers(&self, id: &str, steers: Vec<Steer>) {
        if let Some(s) = self.0.sessions.lock().unwrap().get_mut(id) {
            for steer in steers.into_iter().rev() {
                s.steers.push_front(steer);
            }
        }
    }

    /// Marks a session parked on a decision, no longer `running`: a turn
    /// that ended `RunStatus::Parked` calls this instead of `finish_turn`.
    /// False when the session was deleted: nothing parks, and a bridge
    /// caller answers its own request, since the delete never saw it.
    pub fn park(&self, id: &str, tool_call_id: &str) -> bool {
        self.park_as(id, tool_call_id, false)
    }

    /// `park` for a bridge request, whose turn's own thread still drives
    /// its CLI while the call waits (`Parked::bridge`).
    pub fn park_bridge(&self, id: &str, tool_call_id: &str) -> bool {
        self.park_as(id, tool_call_id, true)
    }

    fn park_as(&self, id: &str, tool_call_id: &str, bridge: bool) -> bool {
        {
            let mut guard = self.0.sessions.lock().unwrap();
            // Under the sessions lock, which `tombstone` holds too: a park
            // either lands before a delete, which then answers its bridge
            // waiter, or never lands.
            // The removal retries with sleeps on a locked folder, and a
            // bridge route parks from an async worker: it runs on its own
            // thread so that worker never stalls.
            if self.is_deleted(id) {
                drop(guard);
                let (sessions, id) = (self.clone(), id.to_string());
                std::thread::spawn(move || sessions.remove_folder(&id));
                return false;
            }
            let session = guard
                .entry(id.to_string())
                .or_insert_with(SessionState::fresh);
            session.running = false;
            session.ending = None;
            session.parked = Some(Parked {
                tool_call_id: tool_call_id.to_string(),
                bridge,
            });
        }
        self.notify(id);
        true
    }

    /// The pending decision, if `id` is parked and waiting for one.
    pub fn parked(&self, id: &str) -> Option<Parked> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .and_then(|s| s.parked.clone())
    }

    /// Notes that a Stop answered `tool_call_id`'s bridge permission park
    /// as an `aborted` denial. The CLI may still write its own
    /// result for that call before the stop kills it, and that result is
    /// then the server's close (`take_stop_answered`).
    pub fn stop_answered(&self, id: &str, tool_call_id: &str) {
        if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id) {
            session.stop_answered.insert(tool_call_id.to_string());
        }
    }

    /// Whether a Stop answered `tool_call_id`'s park, forgetting it.
    pub fn take_stop_answered(&self, id: &str, tool_call_id: &str) -> bool {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .is_some_and(|session| session.stop_answered.remove(tool_call_id))
    }

    /// Takes the parked call, clearing the flag, when `id` is parked on
    /// `tool_call_id` (any call for `None`): a decision takes it before the
    /// resuming thread starts (which then calls `try_start_turn` itself,
    /// since a resume is a turn like any other), and a Stop takes it to
    /// cancel the call. The check and the clear share one lock,
    /// so a decision and a Stop landing together never both take it.
    pub fn take_parked(&self, id: &str, tool_call_id: Option<&str>) -> Option<Parked> {
        let mut guard = self.0.sessions.lock().unwrap();
        let session = guard.get_mut(id)?;
        let matches = session
            .parked
            .as_ref()
            .is_some_and(|p| tool_call_id.is_none_or(|t| t == p.tool_call_id));
        if !matches {
            return None;
        }
        session.generation += 1;
        session.parked.take()
    }

    /// A decision's start: takes the park on `tool_call_id` and marks the
    /// session running in one lock, so a turn's end can never land between
    /// the two and leave a resumed decision running with nobody to end it.
    /// Returns the park and the generation the resume ends against
    /// (`finish_resume`), or the 409's reason.
    pub fn resume_parked(
        &self,
        id: &str,
        tool_call_id: &str,
    ) -> Result<(Parked, u64), &'static str> {
        let resumed = {
            let mut guard = self.0.sessions.lock().unwrap();
            // A deleted session answers as it did before the park and the
            // start shared a lock.
            if self.is_deleted(id) {
                return Err("a turn is already running");
            }
            let session = guard.get_mut(id).ok_or("this session is not parked")?;
            match &session.parked {
                None => return Err("this session is not parked"),
                Some(p) if p.tool_call_id != tool_call_id => {
                    return Err("this session is parked on a different tool call");
                }
                Some(_) => {}
            }
            let parked = session.parked.take().expect("checked above");
            session.running = true;
            session.generation += 1;
            session.stop.store(false, Ordering::Relaxed);
            (parked, session.generation)
        };
        self.notify(id);
        Ok(resumed)
    }

    /// Whether the turn a decision resumed at `generation` is still the
    /// current one: `Some(true)` while a thread drives it, `Some(false)`
    /// when none does (the resume owns its end), `None` once a chained
    /// steer, a newer turn or park moved the generation.
    pub fn resume_state(&self, id: &str, generation: u64) -> Option<bool> {
        let guard = self.0.sessions.lock().unwrap();
        let session = guard.get(id)?;
        (session.generation == generation).then_some(session.drivers > 0)
    }

    /// Ends a resumed bridge decision's turn when no thread drives it (its
    /// CLI ended while the decision ran) and nothing started since
    /// `generation`; under a live driver, or after a newer turn or park,
    /// the turn is its owner's to end, so this does nothing. True only when
    /// it ended a running turn: one its drive already ended (the CLI died,
    /// `turn.done` written) is left as it is, a stop flag left on that idle
    /// row cleared, so the caller writes no second end.
    pub fn finish_resume(&self, id: &str, generation: u64) -> bool {
        if self.is_deleted(id) {
            self.remove_folder(id);
            return false;
        }
        let ended = {
            let mut guard = self.0.sessions.lock().unwrap();
            match guard.get_mut(id) {
                Some(session) if session.drivers == 0 && session.generation == generation => {
                    session.stop.store(false, Ordering::Relaxed);
                    session.ending = None;
                    if session.running {
                        session.running = false;
                        session.turn = None;
                        session.pin = TurnPin::default();
                        session.steers.clear();
                        Some(session.parked.take_if(|p| p.bridge))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        let Some(bridge) = ended else {
            return false;
        };
        self.end_bridge_park(bridge);
        self.notify(id);
        true
    }

    /// Takes back a bridge park whose decision wait timed out and, in the
    /// same lock, marks the session `running` again while a thread still
    /// drives its turn (its CLI goes on with the denial, so a new turn is a
    /// 409 until that thread's turn ends), idle when none does (the turn already
    /// ended). The stop flag is left as it is. False when no such park was
    /// there (a decision, an abort or the turn's end took it first).
    pub fn unpark_running(&self, id: &str, tool_call_id: &str) -> bool {
        let mut guard = self.0.sessions.lock().unwrap();
        let Some(session) = guard.get_mut(id) else {
            return false;
        };
        if !session
            .parked
            .as_ref()
            .is_some_and(|p| p.tool_call_id == tool_call_id)
        {
            return false;
        }
        session.parked = None;
        session.running = session.drivers > 0;
        session.generation += 1;
        drop(guard);
        self.notify(id);
        true
    }

    /// `(running, parked, generation)` for `fork`'s busy check, read under
    /// one lock. An undo or redo holding the session is not a running turn,
    /// so a fork goes ahead: a fork's copied turns offer no undo, so an
    /// `undo` item it misses changes nothing it could do.
    fn busy(&self, id: &str) -> (bool, Option<Parked>, u64) {
        let guard = self.0.sessions.lock().unwrap();
        guard.get(id).map_or((false, None, 0), |s| {
            (s.running && !s.undoing, s.parked.clone(), s.generation)
        })
    }

    /// The turn in flight's auto mode spend: the
    /// classifier adds to it, and `drive` folds what it spent into the
    /// turn's `usage` item.
    pub fn auto_spend(&self, id: &str) -> Arc<Mutex<omnix::conventions::auto::Spend>> {
        let mut guard = self.0.sessions.lock().unwrap();
        // A deleted id's state is never brought back, as `stop_flag` keeps.
        if self.is_deleted(id) {
            return Arc::default();
        }
        guard
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh)
            .auto_spend
            .clone()
    }

    /// The abort flag for `id`, handed to `run.rs`'s `Limits::should_stop`;
    /// creating a fresh, unset one if the server has no record of the
    /// session yet.
    pub fn stop_flag(&self, id: &str) -> Arc<AtomicBool> {
        let mut guard = self.0.sessions.lock().unwrap();
        // Checked under the sessions lock, as `try_start_turn` does: a
        // tombstone landing between a check and the insert would otherwise
        // bring the deleted id's state back for the life of the process.
        if self.is_deleted(id) {
            return Arc::new(AtomicBool::new(true));
        }
        guard
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh)
            .stop
            .clone()
    }

    /// Flips the abort flag, registering the session first if this server
    /// has no record of it (a session that outlived a restart): the caller
    /// (`POST .../abort`) already checked the log on disk for the 404 case,
    /// so reaching here means the id is real even if this process never
    /// saw it before. Set under the sessions lock, so `finish_or_next_steer` either sees
    /// it and drops the steers or has already handed one on.
    pub fn request_stop(&self, id: &str) {
        let mut guard = self.0.sessions.lock().unwrap();
        if self.is_deleted(id) {
            return;
        }
        let session = guard
            .entry(id.to_string())
            .or_insert_with(SessionState::fresh);
        session.stop.store(true, Ordering::Relaxed);
        session.stop_seq += 1;
    }

    /// How many Stops `id` has had (`request_stop`, `stop_turn`).
    pub fn stop_count(&self, id: &str) -> u64 {
        let guard = self.0.sessions.lock().unwrap();
        guard.get(id).map_or(0, |s| s.stop_seq)
    }

    /// Notes a plan window's latest reading, from any session, so
    /// a new turn can be held, or asked harder, at the window's share.
    pub fn note_plan(&self, provider: &str, window: &str, percent: f64, resets_at: Option<i64>) {
        let mut plan = self.0.plan.lock().unwrap_or_else(|p| p.into_inner());
        let key = (provider.to_string(), window.to_string());
        let moved = plan
            .get(&key)
            .is_none_or(|(old, at, _)| old.floor() != percent.floor() || *at != resets_at);
        plan.insert(
            key,
            (percent, resets_at, omnix::providers::limits::now_secs()),
        );
        if !moved {
            return;
        }
        // Written under the lock, to a name of its own and renamed over, so
        // a kill leaves the whole old file or the whole new one.
        let rows: Vec<_> = plan
            .iter()
            .map(|((p, w), (pct, at, seen))| (p, w, pct, at, seen))
            .collect();
        if let Ok(text) = serde_json::to_string(&rows) {
            let tmp = self
                .0
                .home
                .join(format!("{PLAN_FILE}.{}.tmp", crate::ids::new_run_id()));
            if std::fs::write(&tmp, text).is_ok()
                && std::fs::rename(&tmp, self.0.home.join(PLAN_FILE)).is_err()
            {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    /// The fullest plan window of one of `providers` still in force at
    /// `now`: its provider, name and percent. A reading is dropped at its
    /// reset, and one with no reset after six hours.
    pub fn plan_peak(&self, now: i64, providers: &[String]) -> Option<(String, String, f64)> {
        let plan = self.0.plan.lock().unwrap_or_else(|p| p.into_inner());
        plan.iter()
            .filter(|((provider, _), _)| providers.contains(provider))
            .filter(|(_, (_, resets, seen))| match resets {
                Some(at) => *at > now,
                None => now - seen < 6 * 3600,
            })
            .max_by(|a, b| a.1.0.total_cmp(&b.1.0))
            .map(|((provider, window), (pct, ..))| (provider.clone(), window.clone(), *pct))
    }

    /// Sets `id`'s own title (`POST /sessions/{id}/rename`), already
    /// trimmed and checked by the caller. Written to a temporary file and
    /// renamed over, so a row read never sees half a title; the temporary
    /// name is this call's own, so two renames at once never share it.
    /// `id`'s sandbox state, its choice read from [`SANDBOX_FILE`] the first
    /// time this server touches it.
    fn sandbox_state<R>(&self, id: &str, f: impl FnOnce(&mut SandboxState) -> R) -> R {
        let mut all = self.0.sandbox.lock().unwrap_or_else(|p| p.into_inner());
        let state = all.entry(id.to_string()).or_default();
        if !state.loaded {
            state.loaded = true;
            let path = self.0.home.join("runs").join(id).join(SANDBOX_FILE);
            state.choice = std::fs::read_to_string(path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v["mode"].as_str().and_then(Mode::parse));
        }
        f(state)
    }

    /// Records `mode` as `id`'s own choice, on disk and here.
    pub fn set_sandbox(&self, id: &str, mode: Mode) -> std::io::Result<()> {
        let dir = self.0.home.join("runs").join(id);
        let tmp = dir.join(format!("{SANDBOX_FILE}.{}.tmp", crate::ids::new_run_id()));
        std::fs::write(&tmp, json!({"mode": mode.as_str()}).to_string())?;
        std::fs::rename(&tmp, dir.join(SANDBOX_FILE))?;
        self.sandbox_state(id, |s| s.choice = Some(mode));
        Ok(())
    }

    /// What `id`'s commands run under in `cwd` now: its own choice, else
    /// `OMNIX_SANDBOX`, else the settings' mode held to the narrowest one
    /// they named for it while this server runs; `denyRead` from the
    /// settings, and the server's own token files hidden.
    pub fn sandbox_policy(&self, id: &str, cwd: &Path) -> Policy {
        self.sandbox_policy_in(id, cwd, &crate::turn::user_home())
    }

    /// [`Sessions::sandbox_policy`] with the user's home given.
    fn sandbox_policy_in(&self, id: &str, cwd: &Path, user_home: &Path) -> Policy {
        self.policy_with(id, cwd, sandbox::resolve(cwd, user_home))
    }

    /// [`Sessions::sandbox_policy`] with the settings already resolved.
    fn policy_with(&self, id: &str, cwd: &Path, settings: sandbox::FromSettings) -> Policy {
        let mode = self.sandbox_state(id, |s| {
            s.choice
                .or_else(sandbox::env_mode)
                .unwrap_or_else(|| s.floor.apply_settings(&settings))
        });
        let home = &self.0.home;
        Policy {
            mode,
            root: cwd.to_path_buf(),
            temp: home.join("runs").join(id).join("tmp"),
            deny_read: settings.deny_read,
            hidden: vec![
                home.join(crate::serve::BOOT_FILE),
                home.join(omnix::tools::sandbox::DESKTOP_HANDOFF_FILE),
                std::env::temp_dir().join("omnix-mcp"),
            ],
            omnix_home: Some(home.clone()),
        }
    }

    /// Starts `to` (a fork or a spawned child) from `from`'s sandbox: its
    /// own choice when it made one, and the narrowest settings mode it had.
    pub fn inherit_sandbox(&self, from: &str, to: &str) {
        let parent = self.sandbox_state(from, |s| *s);
        if let Some(mode) = parent.choice {
            let _ = self.set_sandbox(to, mode);
        }
        self.sandbox_state(to, |s| s.floor = Floor::new(parent.floor.get()));
    }

    pub fn rename(&self, id: &str, title: &str) -> std::io::Result<()> {
        let dir = self.0.home.join("runs").join(id);
        let tmp = dir.join(format!("{TITLE_FILE}.{}.tmp", crate::ids::new_run_id()));
        std::fs::write(&tmp, title)?;
        std::fs::rename(&tmp, dir.join(TITLE_FILE))?;
        self.forget_row(id);
        self.notify(id);
        Ok(())
    }

    /// `POST /sessions/{id}/fork`: a new top level session
    /// whose log is `source`'s items `1..=at_item` (the whole log without
    /// one) under its own header, then one `fork` item `{source, at_item,
    /// title}`, then an error `tool.result` for every call the copy left
    /// open, so the next turn's `turn::rebuild_messages` pairs every tool
    /// use and a client closes every card, then, when the copy ends inside a
    /// streamed reply, an `assistant` item holding the words streamed so far
    /// (as an abort keeps them), so the model sees what the transcript
    /// shows, then an `agent_done` pair for each background child that
    /// reports to the source. The `session` item keeps cwd and tools but
    /// loses `parent` and an `agent` kind, and is copied right after the
    /// header even when the cut comes before it (`at_item` 0); each
    /// attachment is copied into the fork's own folder and its `user` item
    /// points there, so deleting the source never breaks the fork. Titled
    /// `Fork of <title>`. The source's sandbox choice is carried over
    /// (`inherit_sandbox`, run after `place`). Nothing provider side is
    /// shared: every provider keys its CLI session or thread on the session
    /// id, so the fork's first turn starts fresh from the rebuilt messages.
    ///
    /// While the source runs a turn, or is parked on a bridge approval (a
    /// `claude_code` CLI still alive, whose other delegated calls may still
    /// run), only a cut before that turn's own `user` item (`turn_start`,
    /// never a steer's) is taken (`ForkError::Running` otherwise): a call
    /// still in flight may yet change the shared cwd, and no result the
    /// fork could write for it would be true. Both flags and a turn
    /// generation are read before and after the log read, so a turn that
    /// starts, ends or parks in between, even one over by the second read,
    /// counts as busy (a cut past its `user` item, or past the last one read
    /// when the item came too late, is refused); a park whose
    /// `approval.needed` the read missed counts as a bridge park.
    ///
    /// No lock is held while the fork is built: its folder is written under
    /// `<home>/forking/<id>`, where no listing or route looks, then renamed
    /// into `runs/` under the tombstone lock once the source is checked
    /// still there, so a delete either lands first (404, the staged folder
    /// removed) or after the fork exists. A copy of a large attachment set
    /// never stalls another session's turn, row or delete. A failed write
    /// removes the staged folder.
    pub fn fork(&self, source: &str, at_item: Option<u64>) -> Result<String, ForkError> {
        if self.is_deleted(source) {
            return Err(ForkError::NotFound);
        }
        let before = self.busy(source);
        let src = self.0.home.join("runs").join(source);
        let items = log::read(&src).map_err(|_| ForkError::NotFound)?;
        let after = self.busy(source);
        let bridge_parked = |parked: Option<Parked>| {
            parked.is_some_and(|p| {
                !items.iter().any(|i| {
                    i["item"] == "approval.needed"
                        && i["data"]["tool_call_id"] == p.tool_call_id.as_str()
                        && i["data"]["bridge"] != true
                })
            })
        };
        // A changed generation is a turn that started, or a park that was
        // answered, while the log was read, even one already over.
        let running = before.0
            || after.0
            || before.2 != after.2
            || bridge_parked(before.1)
            || bridge_parked(after.1);
        // `at_item` counts in the array `GET /sessions/{id}` returns, where
        // each run of deltas is one item (`log::read_coalesced`): the cut
        // falls after the last row of the item it names.
        let ends = log::merged_ends(&items);
        let Some(last) = ends.len().checked_sub(1) else {
            return Err(ForkError::NotFound);
        };
        let named = match at_item {
            None => last,
            Some(n) if n as usize > last => {
                return Err(ForkError::BadIndex(format!(
                    "at_item {n} is past the last item, {last}"
                )));
            }
            Some(n) => n as usize,
        };
        let at = ends[named];
        if running {
            let turn = turn_start(&items);
            if turn.is_none_or(|turn| at >= turn) {
                return Err(ForkError::Running);
            }
        }
        let title = title_of(&src, &items);
        let id = crate::ids::new_run_id();
        let stage = self.0.home.join("forking").join(&id);
        let dir = self.0.home.join("runs").join(&id);
        let written = fork_log(
            &stage,
            &dir,
            &id,
            source,
            &items,
            (at, named),
            title.as_deref(),
            None,
        );
        match written {
            Ok(()) => self.place(source, &stage, &dir)?,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&stage);
                return Err(ForkError::Io(e.to_string()));
            }
        }
        self.inherit_sandbox(source, &id);
        self.create(&id);
        Ok(id)
    }

    /// `agent_fork`: a child session `id` whose
    /// log is the parent's up to `at_item` (the whole log without one), as
    /// `fork` writes a fork, but with the child's own `session` item and
    /// the `agent_fork` call closed as where it forked. Taken while the
    /// parent's turn runs, since that turn made the call: a call of it
    /// still in flight is closed as an unknown outcome, as a fork closes it.
    pub(crate) fn fork_child(
        &self,
        source: &str,
        at_item: Option<u64>,
        id: &str,
        child: ChildFork,
    ) -> Result<(), ForkError> {
        if self.is_deleted(source) {
            return Err(ForkError::NotFound);
        }
        let src = self.0.home.join("runs").join(source);
        let items = log::read(&src).map_err(|_| ForkError::NotFound)?;
        let ends = log::merged_ends(&items);
        let Some(last) = ends.len().checked_sub(1) else {
            return Err(ForkError::NotFound);
        };
        let named = match at_item {
            None => last,
            Some(n) if n as usize > last => {
                return Err(ForkError::BadIndex(format!(
                    "from {n} is past the last item, {last}"
                )));
            }
            Some(n) => n as usize,
        };
        let title = title_of(&src, &items);
        let stage = self.0.home.join("forking").join(id);
        let dir = self.0.home.join("runs").join(id);
        let written = fork_log(
            &stage,
            &dir,
            id,
            source,
            &items,
            (ends[named], named),
            title.as_deref(),
            Some(&child),
        );
        if let Err(e) = written {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(ForkError::Io(e.to_string()));
        }
        self.place(source, &stage, &dir)?;
        self.create(id);
        Ok(())
    }

    /// Renames a staged fork into `runs/`, unless `source` was deleted
    /// meanwhile (`NotFound`). Retried 20 times, 50 ms apart, the tombstone
    /// lock taken per attempt, as `remove_run_dir` is: on Windows a scanner
    /// holding a just written file open fails the first rename. A refusal
    /// removes the staged folder.
    fn place(&self, source: &str, stage: &Path, dir: &Path) -> Result<(), ForkError> {
        let mut tries = 0;
        let placed = loop {
            let deleted = self.0.deleted.lock().unwrap();
            if deleted.contains(source) {
                drop(deleted);
                let _ = std::fs::remove_dir_all(stage);
                return Err(ForkError::NotFound);
            }
            let placed = std::fs::rename(stage, dir);
            drop(deleted);
            if placed.is_ok() || tries >= 20 {
                break placed;
            }
            tries += 1;
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        placed.map_err(|e| {
            let _ = std::fs::remove_dir_all(stage);
            ForkError::Io(e.to_string())
        })
    }

    pub fn is_deleted(&self, id: &str) -> bool {
        self.0.deleted.lock().unwrap().contains(id)
    }

    /// Runs `write` unless `id` is deleted, under the lock `tombstone`
    /// takes, so a delete lands wholly before or after it; `None` when
    /// deleted. The plugin host's log writer (`plugins.rs`) goes through it.
    pub fn unless_deleted<T>(&self, id: &str, write: impl FnOnce() -> T) -> Option<T> {
        let deleted = self.0.deleted.lock().unwrap();
        (!deleted.contains(id)).then(write)
    }

    /// Tombstones `ids` together (`DELETE /sessions/{id}`): every lookup
    /// reads each as absent from now on, a turn still running has its abort
    /// flag set, its broadcast channel is dropped (a following `GET
    /// .../events` stream ends) and `GET /events` hears `session.deleted`.
    /// Refuses, touching nothing, with `Refusal::Busy` when any of them is
    /// running or parked and `force` is `Force::No`, and with
    /// `Refusal::Undoing` while an undo holds one (`hold`) and `force` is
    /// not `Force::All`: its files are still being written and its `undo`
    /// item would be lost. Both are decided under the same lock
    /// `try_start_turn` and `hold` take, so nothing starts between the check
    /// and the tombstone and each refusal names its own reason. Returns the
    /// tool calls they were parked on, so the caller can answer a bridge
    /// request still waiting on one.
    pub fn tombstone(&self, ids: &[String], force: Force) -> Result<Vec<String>, Refusal> {
        self.tombstone_if(ids, force, &|| true)
    }

    /// [`Sessions::tombstone`], also refusing with `Refusal::Changed` when
    /// `still` answers false. It runs under the same lock, after the busy
    /// checks and before anything is tombstoned, so a caller that planned
    /// earlier (the boot retention sweep) rechecks what it planned on with
    /// nothing able to start a turn in between.
    pub fn tombstone_if(
        &self,
        ids: &[String],
        force: Force,
        still: &dyn Fn() -> bool,
    ) -> Result<Vec<String>, Refusal> {
        let mut fresh = Vec::new();
        let mut parked = Vec::new();
        {
            let mut guard = self.0.sessions.lock().unwrap();
            let any = |held: fn(&SessionState) -> bool| {
                ids.iter().any(|id| guard.get(id).is_some_and(held))
            };
            if force != Force::All && any(|s| s.undoing) {
                return Err(Refusal::Undoing);
            }
            if force == Force::No && any(|s| s.running || s.parked.is_some()) {
                return Err(Refusal::Busy);
            }
            // Lock order: sessions, then flags, then deleted (`update_flags`
            // takes flags, then deleted). Held through the insert below, so
            // a pin or unarchive is wholly before `still` reads the disk,
            // or finds the id deleted and is refused.
            let _flags = self.0.flags.lock().unwrap_or_else(|p| p.into_inner());
            if !still() {
                return Err(Refusal::Changed);
            }
            let mut deleted = self.0.deleted.lock().unwrap();
            let mut unwinding = Vec::new();
            for id in ids {
                if deleted.insert(id.clone()) {
                    fresh.push(id);
                }
                if let Some(s) = guard.remove(id) {
                    s.stop.store(true, Ordering::Relaxed);
                    if s.running || s.parked.is_some() {
                        unwinding.push(id.clone());
                    }
                    parked.extend(s.parked.map(|p| p.tool_call_id));
                }
            }
            // A stopped turn may still finish its step and append to the
            // log, recreating the folder after the delete removed it; listed
            // before the delete answers, the id stays deleted across a
            // restart that lands before the turn's own cleanup, and the next
            // boot's sweep removes whatever the step wrote back.
            if !unwinding.is_empty() {
                let mut pending = read_pending(&self.0.home);
                for id in unwinding {
                    if !pending.contains(&id) {
                        pending.push(id);
                    }
                }
                let _ = write_pending(&self.0.home, &pending);
            }
        }
        for id in fresh {
            let _ = self
                .0
                .firehose
                .send(Fire::new(json!({"id": id, "deleted": true})));
        }
        Ok(parked)
    }

    /// `id`'s flags, read from [`FLAGS_FILE`] the first time
    /// and held after, since only this server writes them.
    pub fn flags(&self, id: &str) -> Flags {
        let mut all = self.0.flags.lock().unwrap_or_else(|p| p.into_inner());
        *self.held_flags(&mut all, id)
    }

    fn held_flags<'a>(&self, all: &'a mut HashMap<String, Flags>, id: &str) -> &'a mut Flags {
        all.entry(id.to_string()).or_insert_with(|| {
            std::fs::read_to_string(self.0.home.join("runs").join(id).join(FLAGS_FILE))
                .map(|t| Flags::parse(&t))
                .unwrap_or_default()
        })
    }

    /// Changes `id`'s flags by `change` and writes them through a
    /// temporary file renamed over the old one, all under the flags' lock,
    /// so two writers never interleave; the held flags stay as they were
    /// when the write fails, and a deleted session takes none.
    fn update_flags(&self, id: &str, change: impl FnOnce(&mut Flags)) -> std::io::Result<Flags> {
        // The goal, loop and worktree keys share this file: the writers'
        // lock first (the global order), the file read and merged, never
        // replaced by this file's three keys alone.
        let _writers = crate::goals::flags::lock();
        let mut all = self.0.flags.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_deleted(id) {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let mut flags = *self.held_flags(&mut all, id);
        change(&mut flags);
        let dir = self.0.home.join("runs").join(id);
        let tmp = dir.join(format!("{FLAGS_FILE}.{}.tmp", crate::ids::new_run_id()));
        let mut merged = crate::goals::flags::load(&dir)?;
        if let Value::Object(own) = flags.to_json() {
            merged.extend(own);
        }
        std::fs::write(&tmp, Value::Object(merged).to_string())?;
        std::fs::rename(&tmp, dir.join(FLAGS_FILE)).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        all.insert(id.to_string(), flags);
        Ok(flags)
    }

    /// Sets or clears one flag of `id` (`POST .../archive`, `unarchive`,
    /// `pin`, `unpin`) and tells the firehose; the flags as they now stand.
    pub fn set_flag(&self, id: &str, flag: Flag) -> std::io::Result<Flags> {
        let flags = self.update_flags(id, |f| match flag {
            Flag::Archived(on) => f.archived = on,
            Flag::Pinned(on) => f.pinned = on,
        })?;
        self.notify(id);
        Ok(flags)
    }

    /// Records that a client read `id` up to `seq` (`POST .../read`): kept
    /// at the highest any client posted, never past the log's last `seq`;
    /// the stored `read` and whether the row still reads unread.
    pub fn mark_read(&self, id: &str, seq: u64) -> std::io::Result<(u64, bool)> {
        let last = log::last_seq(&self.0.home.join("runs").join(id));
        let flags = self.update_flags(id, |f| {
            f.read = Some(f.read.unwrap_or(0).max(seq.min(last)))
        })?;
        self.notify(id);
        let unread = self.row(id).is_some_and(|r| r["unread"] == true);
        Ok((flags.read.unwrap_or(0), unread))
    }

    /// The word indexes `search.rs` keeps for this server.
    pub fn search_cache(&self) -> &crate::search::Cache {
        &self.0.search
    }

    /// Notes that `id`'s running turn waits out a usage limit until `until`
    /// (unix seconds), clearing an old `continue`.
    pub fn begin_wait(&self, id: &str, until: i64) {
        if let Some(s) = self.0.sessions.lock().unwrap().get_mut(id) {
            s.waiting = Some(until);
            s.resume_now = false;
        }
    }

    /// `POST .../continue`: asks the waiting turn to go on at once; its
    /// `until`, or `None` when it is not waiting.
    pub fn continue_wait(&self, id: &str) -> Option<i64> {
        let mut guard = self.0.sessions.lock().unwrap();
        let s = guard.get_mut(id)?;
        let until = s.waiting?;
        s.resume_now = true;
        Some(until)
    }

    /// Whether a `continue` is waiting to be taken, taking it.
    pub fn take_continue(&self, id: &str) -> bool {
        self.0
            .sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .is_some_and(|s| std::mem::take(&mut s.resume_now))
    }

    /// The wait is over, whichever way it ended.
    pub fn end_wait(&self, id: &str) {
        if let Some(s) = self.0.sessions.lock().unwrap().get_mut(id) {
            s.waiting = None;
            s.resume_now = false;
        }
    }

    /// Removes a tombstoned session's run folder. One still locked after the
    /// retries (a Windows handle) is listed in `deleted-runs`, so it stays
    /// deleted across a restart and goes at a turn's end or the next boot.
    /// An id `tombstone` listed because its turn was still unwinding stays
    /// listed even once its folder goes: the boot sweep prunes it.
    /// The session's temp folder, the one folder the Windows sandbox grants
    /// per session, goes with it, and its grant with the folder.
    pub fn remove_folder(&self, id: &str) {
        self.0
            .sandbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        // Its flags and its word index go with it.
        self.0
            .flags
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        self.0.search.forget(id);
        crate::search::forget(&self.0.home.join("runs"), id);
        if remove_run_dir(&self.0.home.join("runs").join(id)).is_ok() {
            return;
        }
        let _guard = self.0.deleted.lock().unwrap();
        let mut ids = read_pending(&self.0.home);
        if !ids.iter().any(|p| p == id) {
            ids.push(id.to_string());
            let _ = write_pending(&self.0.home, &ids);
        }
    }

    /// Boot's sweep of `deleted-runs`: removes each listed folder and keeps
    /// only those still locked. Returns how many went and how many are left.
    /// Also removes `<home>/forking` whole: a fork staged there by a server
    /// that died mid-copy is never finished, and nothing lists it.
    pub fn sweep_pending(&self) -> (usize, usize) {
        let _ = std::fs::remove_dir_all(self.0.home.join("forking"));
        let _guard = self.0.deleted.lock().unwrap();
        let ids = read_pending(&self.0.home);
        let left: Vec<String> = ids
            .iter()
            .filter(|id| remove_run_dir(&self.0.home.join("runs").join(id)).is_err())
            .cloned()
            .collect();
        let _ = write_pending(&self.0.home, &left);
        (ids.len() - left.len(), left.len())
    }
}

/// How far `Sessions::tombstone` goes past what holds a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Force {
    /// Refuse while a turn runs or waits on a decision.
    No,
    /// Stop a running or parked turn first (`?force=1`).
    Turns,
    /// Also go through a running undo, whose `release` then finds no state
    /// and whose `undo` item never lands (`record` reads the tombstone).
    /// Only for an id whose parent is already tombstoned.
    All,
}

/// A thread's mark on a session it drives a turn of (`Sessions::driving`),
/// taken back when it drops, a panic's unwinding included.
pub struct DriveGuard {
    sessions: Sessions,
    id: String,
}

impl Drop for DriveGuard {
    fn drop(&mut self) {
        let mut guard = self
            .sessions
            .0
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(state) = guard.get_mut(&self.id) {
            state.drivers = state.drivers.saturating_sub(1);
        }
    }
}

/// Why `Sessions::tombstone` refused, each its own 409 on the route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    Undoing,
    /// A recheck the caller passed to `tombstone_if` failed.
    Changed,
}

/// Why `Sessions::fork` refused: 404, 400 with the reason, 409 while the
/// source runs the turn the cut falls in, or 500.
#[derive(Debug)]
pub enum ForkError {
    NotFound,
    BadIndex(String),
    Running,
    Io(String),
}

/// A session's title: its title file whole (a rename, or a spawn's
/// `description`), otherwise the first message's (`session_title`).
fn title_of(dir: &Path, items: &[Value]) -> Option<String> {
    std::fs::read_to_string(dir.join(TITLE_FILE))
        .ok()
        .or_else(|| {
            items
                .iter()
                .find(|i| i["item"] == "user")
                .and_then(|i| i["data"]["text"].as_str())
                .map(session_title)
        })
}

/// Writes a fork's folder into `stage`, `Sessions::fork`'s whole job on
/// disk: the title, the attachments, then the log. Attachment paths name
/// `dir`, where the caller renames `stage` to once it is whole. The copy
/// takes `items[1..=at]`; `named` is the `at_item` the client gave (its
/// index in the merged array), which the `fork` item records.
#[allow(clippy::too_many_arguments)]
fn fork_log(
    stage: &Path,
    dir: &Path,
    id: &str,
    source: &str,
    items: &[Value],
    (at, named): (usize, usize),
    title: Option<&str>,
    child: Option<&ChildFork>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(stage)?;
    let capability = items[0]["capability"].as_str().unwrap_or_default();
    let mut lines = vec![log::header(
        id,
        capability,
        "",
        "pending",
        &crate::ids::now_string(),
    )];
    // Calls opened in the copy and not yet answered, in order.
    let mut open: Vec<Value> = Vec::new();
    // Words streamed since the last message item: a reply the cut split.
    let mut streamed = String::new();
    // Calls an `assistant` item named: the own loop's, whose results end a
    // reply. A delegated or MCP bridge call sits inside one CLI reply,
    // logged whole only at its end, so the words around it stay one reply.
    let mut replied: Vec<Value> = Vec::new();
    // The `session` item carries the cwd and tools every turn reads: a cut
    // before it still takes it, right after the header.
    let session = items.iter().position(|i| i["item"] == "session");
    let early = session.filter(|&s| s > at).map(|s| &items[s]);
    for item in early.into_iter().chain(&items[1..=at]) {
        let mut item = item.clone();
        let kind = item["item"].as_str().unwrap_or_default().to_string();
        let data = &mut item["data"];
        // A fork is the user's: the plugin that made or drove the source
        // drives none of it (`drives`).
        if matches!(kind.as_str(), "session" | "user")
            && let Some(fields) = data.as_object_mut()
        {
            fields.remove("plugin");
        }
        match kind.as_str() {
            // A fork child's own `session` item replaces its source's.
            "session" if child.is_some() => {
                *data = child.map(|c| c.session.clone()).unwrap_or_default();
            }
            "session" => {
                // The worktree and the best of N stay the source's: a fork
                // that held them could apply or discard the source's
                // branch.
                if let Some(fields) = data.as_object_mut() {
                    fields.remove("worktree");
                    fields.remove("best_of");
                    // A fork is no agent hook's child.
                    fields.remove("hook_agent");
                }
                if !data["parent"].is_null() {
                    data["parent"] = Value::Null;
                }
                if data["kind"].as_str().is_some_and(|k| k != "session") {
                    data["kind"] = json!("session");
                }
            }
            "user" => {
                streamed.clear();
                let list = data.get_mut("attachments").and_then(Value::as_array_mut);
                for a in list.into_iter().flatten() {
                    a["path"] = json!(copy_attachment(a["path"].as_str(), stage, dir)?);
                }
            }
            // The `tool.call` item wins over the assistant's `tool_use`
            // block: it carries `delegated` and `agent`.
            "tool.call" if data["id"].is_string() => {
                match open.iter_mut().find(|c| c["id"] == data["id"]) {
                    Some(call) => *call = data.clone(),
                    None => open.push(data.clone()),
                }
            }
            "assistant" => {
                streamed.clear();
                for block in data["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_use" {
                        replied.push(block["id"].clone());
                    }
                    let fresh = !open.iter().any(|c| c["id"] == block["id"]);
                    if block["type"] == "tool_use" && block["id"].is_string() && fresh {
                        open.push(block.clone());
                    }
                }
            }
            "tool.result" => {
                if replied.contains(&data["id"]) {
                    streamed.clear();
                }
                open.retain(|c| c["id"] != data["id"]);
            }
            "text.delta" => streamed.push_str(data["text"].as_str().unwrap_or_default()),
            _ => {}
        }
        lines.push(item);
    }
    lines.push(json!({"item": "fork", "data": {
        "source": source,
        "at_item": named,
        "title": title,
    }}));
    for call in open {
        // Known not to have run: a call the source asked approval for and
        // never allowed, and one the source log never names in a
        // `tool.call` (the loop logs every call of a batch before any
        // starts, so that is one the stuck guard cut). Any other ran, or
        // was running, in the working tree the fork shares: one allowed,
        // one whose result came after the cut, one a stopped server never
        // finished, one beside a parked call in its batch (every handler of
        // a batch runs before the loop parks, and the park drops the rest's
        // results).
        let started = items
            .iter()
            .any(|i| i["item"] == "tool.call" && i["data"]["id"] == call["id"]);
        let asked = items
            .iter()
            .any(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == call["id"]);
        let first = items.iter().find(|i| {
            matches!(i["item"].as_str(), Some("tool.result" | "decision"))
                && (i["data"]["id"] == call["id"] || i["data"]["tool_call_id"] == call["id"])
        });
        let denied = first.is_none_or(|f| f["item"] == "decision" && f["data"]["allow"] == false);
        let own_call = child.is_some_and(|c| call["id"].as_str() == c.call_id.as_deref());
        let (content, forked) = if own_call {
            (FORKED_HERE, "child")
        } else if (asked && denied) || (!started && first.is_none()) {
            (NOT_RUN, "not_run")
        } else {
            (UNKNOWN_OUTCOME, "unknown")
        };
        let data = json!({
            "id": call["id"],
            "name": call["name"],
            "is_error": true,
            "content": content,
            "forked": forked,
        });
        let mut data = crate::turn::attach_ts("tool.result", data);
        for key in ["delegated", "agent"] {
            if !call[key].is_null() {
                data[key] = call[key].clone();
            }
        }
        lines.push(json!({"item": "tool.result", "data": data}));
    }
    // The words the cut split came before any hand back below.
    if !streamed.is_empty() {
        lines.push(json!({"item": "assistant", "data": {
            "role": "assistant",
            "content": [{"type": "text", "text": streamed}],
        }}));
    }
    // A background child hands back to its parent, the source, never to
    // this fork: settle each one the copy started and never heard from, so
    // the fork's model waits on no result that cannot come.
    for child in unreported_children(&lines) {
        let call = json!({"id": crate::ids::new_run_id(), "name": "agent_done"});
        let mut started = call.clone();
        started["input"] = json!({"child_id": child});
        let mut result = call;
        result["is_error"] = json!(true);
        result["content"] = json!(REPORTS_TO_SOURCE);
        result["forked"] = json!("source");
        for (kind, data) in [("tool.call", started), ("tool.result", result)] {
            let data = crate::turn::attach_ts(kind, data);
            lines.push(json!({"item": kind, "data": data}));
        }
    }
    // Cut to the rename limit, so a fork of a long title stays editable; a
    // fork child is titled with its spawn's description.
    let fork_title: String = match child {
        Some(c) => c.title.clone(),
        None => format!("Fork of {}", title.unwrap_or("New session")),
    }
    .chars()
    .take(TITLE_MAX)
    .collect();
    std::fs::write(stage.join(TITLE_FILE), fork_title)?;
    // Every item numbered from 1 as the log writer numbers them; the header keeps none.
    for (n, line) in lines.iter_mut().enumerate().skip(1) {
        line["seq"] = json!(n);
    }
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(stage.join(log::FILE_NAME), text)
}

/// The closing result of the `agent_fork` call a fork child was made
/// by: where its own context ends.
const FORKED_HERE: &str = "This is where the session forked: you are the forked agent, and the next message is your task.";

/// What makes `fork_log` write a fork child (`agent_fork`) rather than a fork:
/// its own `session` item in place of the source's, the call that made it
/// closed as its own, and its title.
pub(crate) struct ChildFork {
    pub session: Value,
    pub call_id: Option<String>,
    pub title: String,
}

/// The closing result of a call the source never ran: asked about and
/// never allowed, parked on its approval at the cut or denied, or never
/// logged in a `tool.call` at all (the stuck guard cut it, or a crash
/// stopped the batch, before it started).
const NOT_RUN: &str = "Not run: the session was forked before this call finished.";

/// The closing result of any other call the cut left open: it ran, or was
/// running, in the shared cwd, whether or not the source logged a result.
const UNKNOWN_OUTCOME: &str = "Outcome unknown: the session was forked before this call's result, and it may have run in the source session.";

/// The closing result of a background child the copy started: its
/// `agent_done` reaches the source session, the child's parent.
const REPORTS_TO_SOURCE: &str = "This background agent belongs to the source session: its result reaches that session, never this fork.";

/// The children of background spawns in `lines` that no `agent_done` call
/// in `lines` names yet. A spawn is background when the input it ran with
/// asked for it (`omnix::tools::spawn::is_background`): a foreground child
/// that logged no reply (a provider error, an abort) returns the same
/// `text: null` shape, and it already finished. The input it ran with is
/// its `approval.needed` input when it parked, which carries a PreToolUse
/// hook's `updatedInput`, else its `tool.call` input, the model's own: a
/// hook that rewrote the flag on a call that never parked is not seen, so
/// the fork misjudges that one child (a known gap).
pub(crate) fn unreported_children(lines: &[Value]) -> Vec<String> {
    let mut background = HashMap::new();
    let mut done = HashSet::new();
    for item in lines {
        let data = &item["data"];
        if item["item"] == "tool.call" && data["name"] == "spawn_agent" {
            if let Some(id) = data["id"].as_str() {
                background
                    .entry(id)
                    .or_insert(omnix::tools::spawn::is_background(&data["input"]));
            }
        } else if item["item"] == "approval.needed" {
            let id = data["tool_call_id"].as_str().unwrap_or_default();
            if let Some(flag) = background.get_mut(id) {
                *flag = omnix::tools::spawn::is_background(&data["input"]);
            }
        } else if item["item"] == "tool.call" && data["name"] == "agent_done" {
            done.extend(data["input"]["child_id"].as_str());
        }
    }
    lines
        .iter()
        .filter(|i| i["item"] == "tool.result")
        .filter(|i| i["data"]["id"].as_str().and_then(|id| background.get(id)) == Some(&true))
        .map(|i| &i["data"]["content"])
        .filter(|c| c.get("text").is_some_and(Value::is_null))
        .filter_map(|c| c["child_id"].as_str())
        .filter(|child| !done.contains(child))
        .map(str::to_owned)
        .collect()
}

/// Copies one stored attachment into `<stage>/attachments/` under its own
/// name and returns its path once the stage is renamed to `fork`. A file
/// that is gone keeps that path with no file behind it, so the fork's
/// turns say it is missing (`turn.rs`'s `attachment_block`) as the
/// source's do, and one lost file never blocks every later fork. A name
/// that is not a plain stored name is an error: the fork would otherwise
/// point into another folder.
fn copy_attachment(path: Option<&str>, stage: &Path, fork: &Path) -> std::io::Result<String> {
    let path = Path::new(path.unwrap_or_default());
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !crate::ids::is_plain_name(name) {
        return Err(std::io::Error::other(format!(
            "attachment {} is not a stored file",
            path.display()
        )));
    }
    let folder = stage.join("attachments");
    std::fs::create_dir_all(&folder)?;
    match std::fs::copy(path, folder.join(name)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok(fork.join("attachments").join(name).display().to_string())
}

fn read_pending(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join(PENDING_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|id| crate::ids::is_plain_name(id))
        .map(String::from)
        .collect()
}

fn write_pending(home: &Path, ids: &[String]) -> std::io::Result<()> {
    let path = home.join(PENDING_FILE);
    if ids.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::write(path, ids.join("\n") + "\n")
}

/// Removes a run folder, absent already counting as done. Retried briefly:
/// on Windows a turn's append or a log read holding a handle for a moment
/// makes the first attempt fail.
fn remove_run_dir(dir: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if tries >= 20 => return Err(e),
            Err(_) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Whether the log's last turn ended waiting out a usage
/// limit, a `turn.waiting` with no `turn.resumed`, `turn.done` or `user`
/// after it.
fn waiting_left_open(items: &[Value]) -> bool {
    items
        .iter()
        .rev()
        .find_map(|i| match i["item"].as_str() {
            Some("turn.waiting") => Some(true),
            Some("turn.resumed" | "turn.done" | "user") => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Whether the log ends on the usage guard's unanswered proposal.
fn guard_left_open(items: &[Value]) -> bool {
    items
        .iter()
        .rev()
        .find_map(|i| match i["item"].as_str() {
            Some("approval.needed") => Some(i["data"]["kind"] == "guard"),
            Some("decision" | "turn.done" | "user") => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Whether a row reads unread. An unanswered ask always
/// does, whatever a client posted (a read mark never clears one); else the
/// last `turn.done` or `approval.needed` above the stored `read`, or, with
/// no mark at all (a session from before read state, an `omnix run` log),
/// a last `turn.done` newer than the log's header.
fn unread(fold: &rowcache::Fold, read: Option<u64>, awaiting: bool) -> bool {
    if awaiting {
        return true;
    }
    match read {
        Some(read) => fold.attention().is_some_and(|seq| seq > read),
        None => {
            let secs = |t: Option<&str>| t.and_then(|t| t.parse::<u64>().ok());
            match (secs(fold.last_done_ts()), secs(fold.started_at())) {
                (Some(done), Some(started)) => done > started,
                _ => false,
            }
        }
    }
}

/// `GET /sessions`: every row but the archived ones, or
/// only those with `?archived=true`.
pub fn list_route(sessions: &Sessions, query: &BTreeMap<String, String>) -> crate::desk::Answer {
    let archived = match query.get("archived").map(String::as_str) {
        None => false,
        Some("true") => true,
        Some(_) => return (400, json!({"error": "archived must be true when given"})),
    };
    let rows: Vec<Value> = sessions
        .list_rows()
        .into_iter()
        .filter(|r| (r["archived"] == true) == archived)
        .collect();
    (200, json!(rows))
}

/// `POST /sessions/{id}/archive`, `unarchive`, `pin` and `unpin`: the flag set
/// or cleared, idempotent.
pub fn flag_route(sessions: &Sessions, id: &str, verb: &str) -> crate::desk::Answer {
    let flag = match verb {
        "archive" => Flag::Archived(true),
        "unarchive" => Flag::Archived(false),
        "pin" => Flag::Pinned(true),
        _ => Flag::Pinned(false),
    };
    match sessions.set_flag(id, flag) {
        Ok(f) => (
            200,
            json!({"id": id, "archived": f.archived, "pinned": f.pinned}),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (404, Value::Null),
        Err(e) => (
            500,
            json!({"error": format!("the flags could not be written: {e}")}),
        ),
    }
}

/// `POST /sessions/{id}/read {seq}`.
pub fn read_route(sessions: &Sessions, id: &str, body: &[u8]) -> crate::desk::Answer {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return (400, json!({"error": "bad json"}));
    };
    let Some(seq) = body.get("seq").and_then(Value::as_u64) else {
        return (400, json!({"error": "seq must be a non-negative integer"}));
    };
    match sessions.mark_read(id, seq) {
        Ok((read, unread)) => (200, json!({"id": id, "read": read, "unread": unread})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (404, Value::Null),
        Err(e) => (
            500,
            json!({"error": format!("the read state could not be written: {e}")}),
        ),
    }
}

/// `POST /sessions/{id}/continue`: the waiting turn goes
/// on at once.
pub fn continue_route(sessions: &Sessions, id: &str) -> crate::desk::Answer {
    match sessions.continue_wait(id) {
        Some(until) => (202, json!({"until": until})),
        None => (
            409,
            json!({"error": "the session is not waiting on a usage limit"}),
        ),
    }
}

/// A derived title: `text`'s first line, cut to 60 characters with an
/// ellipsis when it runs longer, for the first message and a spawn's `description`.
fn session_title(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("").trim();
    let mut chars = first_line.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Whether a session's log ends in an approval nobody has answered: the
/// last `approval.needed` item sits after the last `decision`, `turn.done`,
/// `error` or `fork` item (a fork copied mid approval is not parked on it).
/// A hook's own line (`error` with `hook: true`, such as what a
/// Notification hook shows as the card appears) settles nothing, nor does a
/// notice (`notice: true`, the env scrub's as that hook runs).
pub(crate) fn session_awaiting(items: &[Value]) -> bool {
    let last = |pred: &dyn Fn(&Value) -> bool| items.iter().rposition(pred);
    match last(&|i| i["item"] == "approval.needed") {
        None => false,
        Some(asked) => last(&|i| {
            matches!(i["item"].as_str(), Some("decision" | "turn.done" | "fork"))
                || (i["item"] == "error"
                    && i["data"]["hook"] != true
                    && i["data"]["notice"] != true)
        })
        .is_none_or(|settled| settled < asked),
    }
}

/// `[server] resume_warn_mins` and `resume_warn_tokens`,
/// set once at boot (`serve::run`), the defaults until then.
static RESUME_WARN: (AtomicU64, AtomicU64) = (AtomicU64::new(60), AtomicU64::new(50_000));

pub(crate) fn set_resume_warn(mins: u64, tokens: u64) {
    RESUME_WARN.0.store(mins, Ordering::Relaxed);
    RESUME_WARN.1.store(tokens, Ordering::Relaxed);
}

/// The unix second after which a send on this idle
/// session should ask first, `None` when the warning is off, the route is
/// no plan CLI, no turn has ended (a running or awaiting row has no
/// `ended_at`), or its last turn sent a small transcript. Codex counts
/// `cached_input_tokens` inside `input_tokens`, so its size is `input`
/// alone; `claude_code` reports the two apart.
fn resume_warn_at(
    provider: Option<&str>,
    ended_at: Option<&str>,
    (input, cache_read): (u64, u64),
) -> Option<i64> {
    let (mins, tokens) = (
        RESUME_WARN.0.load(Ordering::Relaxed),
        RESUME_WARN.1.load(Ordering::Relaxed),
    );
    warn_at(mins, tokens, provider, ended_at, input, cache_read)
}

fn warn_at(
    mins: u64,
    tokens: u64,
    provider: Option<&str>,
    ended_at: Option<&str>,
    input: u64,
    cache_read: u64,
) -> Option<i64> {
    let size = match provider {
        Some("claude_code") => input + cache_read,
        Some("codex") => input,
        _ => return None,
    };
    if mins == 0 || size <= tokens {
        return None;
    }
    Some(ended_at?.parse::<i64>().ok()? + mins as i64 * 60)
}

/// One `usage` item's `tokens` contribution: input plus output, the model's
/// own work, never `cache_read`, `cache_write` or `reasoning` folded in
/// (`docs/omnix.md` 4.10): those three are bookkeeping a
/// person never means by "how many tokens did this turn take", and summing
/// all five made a small turn's card read 243k instead of a few hundred.
/// `cache_read` is still worth showing, as its own separate row field
/// (`row`, below).
pub(crate) fn usage_tokens(data: &Value) -> u64 {
    ["input", "output"]
        .iter()
        .map(|k| data[k].as_u64().unwrap_or(0))
        .sum()
}

/// A row's `state` (`docs/omnix.md` 4.16): `running`, then `awaiting`, then
/// `error`, then `idle` win in that order when several could apply;
/// `"error"` names a turn that ended in one, read from the last item on the
/// log rather than a lingering flag, so the very next turn starting (or
/// another approval landing) always overrides it the same way `running` and
/// `awaiting` already do. A plugin's item (`omnix::plugin::kind_owner`)
/// never counts as that last item, so a plugin writing after a failed turn
/// cannot hide it, nor does a turn's checkpoint or a later undo or redo of
/// one, which rewrite files but end no turn, nor a terminal `!`
/// line's `shell` item. Otherwise idle
/// with no turn ever finished reads as `"idle"`, idle with at least one
/// `turn.done` as `"done"`.
#[cfg(test)]
fn session_state(items: &[Value], running: bool, awaiting: bool) -> &'static str {
    rowcache::Fold::of(items).state(running, awaiting)
}

/// The position of the latest turn's own `user` item: the first one after
/// the last `turn.done` or `fork` item, so a steer's `user` item mid turn
/// is never taken for the turn's start, while a turn a late steer chained
/// after a `turn.done` starts at that steer. With no `user` item past that
/// boundary yet (a turn just started), the last `user` item of the log.
fn turn_start(items: &[Value]) -> Option<usize> {
    let from = items
        .iter()
        .rposition(|i| i["item"] == "turn.done" || i["item"] == "fork")
        .map_or(0, |i| i + 1);
    items[from..]
        .iter()
        .position(|i| i["item"] == "user")
        .map(|i| from + i)
        .or_else(|| items.iter().rposition(|i| i["item"] == "user"))
}

#[cfg(test)]
mod fork_tests {
    use super::*;

    /// A session folder is claimed whole or not at all: an id whose folder
    /// already exists (another process's session in the same clock tick)
    /// is refused, never written into, and a fresh id is taken instead.
    #[test]
    fn a_taken_session_folder_is_never_written_into_and_a_fresh_id_is_taken() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let taken = crate::ids::new_run_id();
        let theirs = home.path().join("runs").join(&taken);
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("log.jsonl"), "theirs\n").unwrap();

        let refused = sessions.create_session_as(
            taken.clone(),
            "default",
            None,
            &[],
            None,
            "session",
            None,
            None,
            &[],
        );
        assert!(refused.is_err(), "{refused:?}");

        let made = sessions
            .create_session_from(
                taken.clone(),
                "default",
                None,
                &[],
                None,
                "session",
                None,
                None,
                &[],
            )
            .unwrap();
        assert_ne!(made, taken);
        assert!(
            home.path()
                .join("runs")
                .join(&made)
                .join("log.jsonl")
                .is_file()
        );
        assert_eq!(
            std::fs::read_to_string(theirs.join("log.jsonl")).unwrap(),
            "theirs\n"
        );
    }

    /// A session a plugin made is its
    /// by the log after a restart, and that hit is kept for the run, so a
    /// later ask reads no log: one whose log is gone still answers.
    #[test]
    fn a_drives_hit_the_log_gives_is_kept_for_the_run() {
        let home = tempfile::tempdir().unwrap();
        let id = Sessions::new(home.path().to_path_buf())
            .create_plugin_session("p", "default", None, &[], None)
            .unwrap();
        let restarted = Sessions::new(home.path().to_path_buf());
        assert!(!restarted.drives("q", &id), "another plugin drives nothing");
        assert!(restarted.drives("p", &id), "the log says p made it");
        std::fs::remove_dir_all(home.path().join("runs").join(&id)).unwrap();
        assert!(restarted.drives("p", &id), "kept for the run, no log read");
        let fresh = Sessions::new(home.path().to_path_buf());
        assert!(
            !fresh.drives("p", &id),
            "a run that never read it reads the log"
        );
    }

    /// A turn that read its instructions or ran its prompt hooks after its
    /// session was deleted leaves no state behind for the deleted id.
    #[test]
    fn a_deleted_session_gets_no_state_back_from_a_late_turn() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = "gone".to_string();
        let _ = sessions.tombstone(std::slice::from_ref(&id), Force::Turns);

        sessions.instructions(&id, 0, Instructions::default);
        sessions.mark_prompted(&id);

        assert!(!sessions.0.sessions.lock().unwrap().contains_key(&id));
    }

    /// A child agent's session with one finished exchange, a compaction,
    /// then a turn cut mid call: `user`, an assistant `tool_use`, its
    /// `tool.call`, a parked `approval.needed`, and an image attachment.
    fn source(sessions: &Sessions, home: &Path) -> (String, Vec<Value>) {
        let id = sessions
            .create_session(
                "default",
                Some("/w"),
                &[],
                Some("parent0"),
                "agent",
                None,
                None,
            )
            .unwrap();
        let dir = home.join("runs").join(&id);
        let image = dir.join("attachments").join("t1-1-a.png");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        std::fs::write(&image, b"png").unwrap();
        let items = [
            (
                "user",
                json!({"text": "first", "attachments": [
                {"name": "a.png", "mime": "image/png", "path": image.display().to_string(), "bytes": 3}]}),
            ),
            (
                "assistant",
                json!({"role": "assistant", "content": [{"type": "text", "text": "one"}]}),
            ),
            ("turn.done", json!({"stop": {"reason": "end_turn"}})),
            (
                "compaction",
                json!({"content": "summary so far", "own": true, "model": "m"}),
            ),
            ("user", json!({"text": "second"})),
            (
                "assistant",
                json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "c1", "name": "run_command", "input": {}}]}),
            ),
            (
                "tool.call",
                json!({"id": "c1", "name": "run_command", "input": {}, "ts": 1}),
            ),
            (
                "approval.needed",
                json!({"approval_id": "a", "tool_call_id": "c1", "name": "run_command", "input": {}}),
            ),
        ];
        for (kind, data) in items {
            log::append_item(&dir, kind, data).unwrap();
        }
        (id.clone(), log::read(&dir).unwrap())
    }

    /// The rebuilt context minus each image's stored path, which a fork
    /// points at its own copy.
    fn messages(items: &[Value]) -> Value {
        let mut messages = json!(crate::turn::rebuild_messages(items));
        for m in messages.as_array_mut().unwrap() {
            for block in m["content"].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("path");
            }
        }
        messages
    }

    #[test]
    fn a_fork_cut_mid_call_closes_the_call_and_rebuilds_the_source_context() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, items) = source(&sessions, home.path());
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();

        assert_eq!(forked[0]["id"], fork.as_str());
        assert_eq!(forked[1]["data"]["kind"], "session");
        assert!(forked[1]["data"]["parent"].is_null());
        assert_eq!(forked[1]["data"]["cwd"], "/w");
        let marker = &forked[items.len()];
        assert_eq!(marker["item"], "fork");
        assert_eq!(marker["data"]["source"], src.as_str());
        assert_eq!(marker["data"]["at_item"], items.len() - 1);
        let closed = &forked[items.len() + 1];
        assert_eq!(closed["item"], "tool.result");
        assert_eq!(closed["data"]["id"], "c1");
        assert_eq!(closed["data"]["is_error"], true);
        assert_eq!(closed["data"]["content"], NOT_RUN, "parked on its approval");
        assert_eq!(closed["data"]["forked"], "not_run");
        assert_eq!(forked.len(), items.len() + 2, "one result per open call");

        // The attachment now lives in the fork's own folder.
        let path = forked[2]["data"]["attachments"][0]["path"]
            .as_str()
            .unwrap();
        assert!(
            Path::new(path).starts_with(home.path().join("runs").join(&fork)),
            "{path}"
        );
        assert_eq!(std::fs::read(path).unwrap(), b"png");

        // The rebuilt context is the source's, compaction replayed, plus
        // the closed call's error result; the image reads from its copy.
        let mut rebuilt = messages(&forked);
        let last = rebuilt.as_array_mut().unwrap().pop().unwrap();
        assert_eq!(rebuilt, messages(&items));
        assert_eq!(last["content"][0]["type"], "tool_result");

        let row = sessions.row(&fork).unwrap();
        assert_eq!(
            row["awaiting"], false,
            "a fork is never parked on the copy's approval"
        );
        assert_eq!(row["kind"], "session");
        assert_eq!(row["title"], "Fork of first");
    }

    /// `at_item` counts in the array `GET /sessions/{id}`
    /// returns, where a run of deltas is one item, so a fork at the index
    /// past that run copies the whole reply and its `turn.done`.
    #[test]
    fn a_fork_index_past_a_merged_run_copies_the_whole_reply() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let src = sessions
            .create_session("default", Some("/w"), &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&src);
        for (kind, data) in [
            ("user", json!({"text": "first"})),
            ("text.delta", json!({"text": "half "})),
            ("text.delta", json!({"text": "said"})),
            (
                "assistant",
                json!({"role": "assistant", "content": [{"type": "text", "text": "half said"}]}),
            ),
            ("turn.done", json!({"stop": {"type": "end_turn"}})),
            ("user", json!({"text": "second"})),
        ] {
            log::append_item(&dir, kind, data).unwrap();
        }
        let opened = log::read_coalesced(&dir).unwrap();
        // header, session, user, the merged delta, assistant, turn.done, user
        let at = opened
            .iter()
            .position(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(at, 5);
        let fork = sessions.fork(&src, Some(at as u64)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let kinds: Vec<&str> = forked[1..]
            .iter()
            .filter_map(|i| i["item"].as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "session",
                "user",
                "text.delta",
                "text.delta",
                "assistant",
                "turn.done",
                "fork"
            ]
        );
        assert_eq!(forked.last().unwrap()["data"]["at_item"], at);
    }

    #[test]
    fn a_fork_at_an_index_stops_there_and_refuses_past_the_end() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, items) = source(&sessions, home.path());
        let fork = sessions.fork(&src, Some(4)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        assert_eq!(forked.len(), 6, "header, items 1..=4, the marker");
        assert_eq!(forked[4], items[4]);
        assert_eq!(messages(&forked), messages(&items[..=4]));

        // At the header only the `session` item is copied, so the fork
        // keeps the source's cwd and tools, then the marker.
        let empty = sessions.fork(&src, Some(0)).unwrap();
        let empty = log::read(&home.path().join("runs").join(&empty)).unwrap();
        assert_eq!(empty.len(), 3, "{empty:?}");
        assert_eq!(empty[1]["item"], "session");
        assert_eq!(empty[1]["data"]["cwd"], "/w");
        assert_eq!(empty[2]["item"], "fork");
        assert_eq!(empty[0]["capability"], items[0]["capability"]);

        let past = items.len() as u64;
        assert!(matches!(
            sessions.fork(&src, Some(past)),
            Err(ForkError::BadIndex(_))
        ));
        assert!(matches!(
            sessions.fork("abc123", None),
            Err(ForkError::NotFound)
        ));
    }

    /// A turn's pins outlive a park, so a steer its resumed run leaves over
    /// runs on them, and go when the turn ends.
    #[test]
    fn a_turns_pin_outlives_a_park_and_ends_with_the_turn() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let pin = TurnPin {
            model: Some("model-b".into()),
            provider: Some("local".into()),
            effort: Some("low".into()),
            mode: Some("plan".into()),
        };
        sessions.set_turn("s1", "t", pin.clone());
        assert!(sessions.park("s1", "c1"));
        assert_eq!(sessions.turn_pin("s1"), pin);
        sessions.finish_turn("s1");
        assert_eq!(sessions.turn_pin("s1"), TurnPin::default());
    }

    /// An undo holds the session: no turn starts and no steer is taken
    /// (one would be dropped when the undo ends), yet the row never reads
    /// as running.
    #[test]
    fn an_undo_holds_the_session_without_taking_a_steer_or_reading_as_running() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert_eq!(sessions.hold("s1"), Ok(()));
        assert_eq!(
            sessions.hold("s1"),
            Err("another undo or redo is running"),
            "two undos never race"
        );
        assert!(!sessions.try_start_turn("s1"));
        assert!(!sessions.is_running("s1"));
        assert_eq!(
            sessions.steer("s1", Steer::user("late"), None),
            Err("no turn is running")
        );
        sessions.release("s1");
        assert!(sessions.try_start_turn("s1"));
        assert_eq!(sessions.hold("s1"), Err("a turn is running"));
    }

    /// A delete never lands while an undo writes, forced or not, and says
    /// so rather than blaming a turn; it goes through once the undo ends. A
    /// busy turn refuses a plain delete with its own reason.
    #[test]
    fn a_tombstone_waits_out_an_undo_even_when_forced() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let ids = ["s1".to_string()];
        assert_eq!(sessions.hold("s1"), Ok(()));
        assert_eq!(sessions.tombstone(&ids, Force::No), Err(Refusal::Undoing));
        assert_eq!(
            sessions.tombstone(&ids, Force::Turns),
            Err(Refusal::Undoing)
        );
        assert!(!sessions.is_deleted("s1"));
        sessions.release("s1");
        assert!(sessions.try_start_turn("s1"));
        assert_eq!(sessions.tombstone(&ids, Force::No), Err(Refusal::Busy));
        assert_eq!(sessions.tombstone(&ids, Force::Turns), Ok(vec![]));
    }

    /// `Force::All` goes through a running undo: the undo's own `release`
    /// then finds no state and the id stays deleted.
    #[test]
    fn a_tombstone_forced_through_everything_goes_through_an_undo() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let ids = ["s1".to_string()];
        assert_eq!(sessions.hold("s1"), Ok(()));
        assert_eq!(sessions.tombstone(&ids, Force::All), Ok(vec![]));
        sessions.release("s1");
        assert!(sessions.is_deleted("s1"));
        assert!(!sessions.try_start_turn("s1"));
    }

    /// A turn starts at its own `user` item, never at a steer's mid turn,
    /// but a turn a late steer chained after a `turn.done` starts at it.
    #[test]
    fn a_turn_starts_at_its_message_not_at_a_steer_inside_it() {
        let item = |kind: &str, data: Value| json!({"item": kind, "data": data});
        let mut items = vec![
            item("user", json!({"text": "old"})),
            item("turn.done", json!({})),
            item("user", json!({"text": "go"})),
            item("tool.result", json!({"id": "t1"})),
            item("user", json!({"text": "also", "steer": true})),
        ];
        assert_eq!(turn_start(&items), Some(2));
        items.push(item("turn.done", json!({})));
        items.push(item("user", json!({"text": "late", "steer": true})));
        assert_eq!(turn_start(&items), Some(6));
        items.push(item("turn.done", json!({})));
        assert_eq!(turn_start(&items), Some(6), "no new turn yet: the last one");
    }

    #[test]
    fn a_turn_or_an_answered_park_moves_the_generation() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let start = sessions.busy("s1").2;
        assert!(sessions.try_start_turn("s1"));
        sessions.finish_turn("s1");
        let (running, parked, turned) = sessions.busy("s1");
        assert!(!running && parked.is_none());
        assert_ne!(turned, start, "a turn over by the second read still shows");
        assert!(sessions.park("s1", "c1"));
        assert!(sessions.take_parked("s1", Some("c2")).is_none());
        assert!(sessions.take_parked("s1", Some("c1")).is_some());
        assert_ne!(sessions.busy("s1").2, turned);
    }

    #[test]
    fn an_undo_holding_the_session_does_not_read_as_busy_to_a_fork() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        sessions.hold("s1").unwrap();
        assert!(!sessions.busy("s1").0);
        sessions.release("s1");
        assert!(sessions.try_start_turn("s1"));
        assert!(sessions.busy("s1").0);
    }

    #[test]
    fn a_fork_at_the_header_keeps_the_source_cwd_and_tools() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let src = sessions
            .create_session(
                "default",
                Some("/proj"),
                &["run_command"],
                None,
                "session",
                None,
                None,
            )
            .unwrap();
        let dir = home.path().join("runs").join(&src);
        log::append_item(&dir, "user", json!({"text": "hi"})).unwrap();
        let fork = sessions.fork(&src, Some(0)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let (cwd, allow_command) = crate::turn::session_settings(&forked, Path::new("/server"));
        assert_eq!(cwd, PathBuf::from("/proj"));
        assert!(allow_command, "run_command is still offered");
        assert_eq!(sessions.row(&fork).unwrap()["cwd"], "/proj");
    }

    #[test]
    fn a_rename_that_never_succeeds_fails_the_fork_in_bounded_time() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let stage = home.path().join("forking").join("f1");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("log.jsonl"), "{}").unwrap();
        // A non-empty folder already at the target: every rename fails.
        let dir = home.path().join("runs").join("f1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), "x").unwrap();

        let placing = {
            let (sessions, stage, dir) = (sessions.clone(), stage.clone(), dir.clone());
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                (sessions.place("src", &stage, &dir), started.elapsed())
            })
        };
        // The tombstone lock is free between tries, so a delete never waits
        // out the retries.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let asked = std::time::Instant::now();
        assert!(!sessions.is_deleted("src"));
        assert!(asked.elapsed() < std::time::Duration::from_millis(200));

        let (placed, elapsed) = placing.join().unwrap();
        assert!(matches!(placed, Err(ForkError::Io(_))), "{placed:?}");
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
        assert!(!stage.exists(), "the staged fork is removed");
        assert!(dir.join("keep").exists(), "the target is left alone");
    }

    fn plain(sessions: &Sessions, home: &Path, items: &[(&str, Value)]) -> (String, PathBuf) {
        let id = sessions
            .create_session("default", Some("/w"), &[], None, "session", None, None)
            .unwrap();
        let dir = home.join("runs").join(&id);
        for (kind, data) in items {
            log::append_item(&dir, kind, data.clone()).unwrap();
        }
        (id, dir)
    }

    #[test]
    fn a_fork_counts_only_its_own_usage_and_keeps_the_copied_route() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let usage = json!({"input": 10, "output": 5, "cache_read": 7, "cost_usd": 2.0});
        let (src, _) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "hi"})),
                (
                    "route",
                    json!({"provider": "anthropic", "model": "m1", "effort": "high"}),
                ),
                ("usage", usage.clone()),
                ("turn.done", json!({"stop": {"reason": "end_turn"}})),
            ],
        );
        let fork = sessions.fork(&src, None).unwrap();
        let row = sessions.row(&fork).unwrap();
        assert!(row["cost_usd"].is_null(), "{row}");
        assert_eq!(row["tokens"], 0, "{row}");
        assert_eq!(row["cache_read"], 0, "{row}");
        assert_eq!(
            (row["model"].clone(), row["effort"].clone()),
            (json!("m1"), json!("high"))
        );
        assert_eq!(
            row["provider"], "anthropic",
            "the row names the model's provider"
        );
        assert_eq!(sessions.row(&src).unwrap()["cost_usd"], 2.0);

        let dir = home.path().join("runs").join(&fork);
        log::append_item(
            &dir,
            "usage",
            json!({"input": 1, "output": 1, "cost_usd": 0.5}),
        )
        .unwrap();
        let row = sessions.row(&fork).unwrap();
        assert_eq!(row["cost_usd"], 0.5, "{row}");
        assert_eq!(row["tokens"], 2, "{row}");
    }

    #[test]
    fn a_cut_between_a_call_and_its_result_says_the_outcome_is_unknown_and_keeps_a_split_reply() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, dir) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "go"})),
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "run_command", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": "c1", "name": "run_command", "input": {}, "delegated": true}),
                ),
                (
                    "tool.result",
                    json!({"id": "c1", "name": "run_command", "is_error": false, "content": "ok"}),
                ),
                ("text.delta", json!({"text": "half "})),
                ("text.delta", json!({"text": "said"})),
                (
                    "assistant",
                    json!({"role": "assistant", "content": [{"type": "text", "text": "half said"}]}),
                ),
            ],
        );
        let items = log::read(&dir).unwrap();
        let call = items.iter().position(|i| i["item"] == "tool.call").unwrap();
        let fork = sessions.fork(&src, Some(call as u64)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let closed = forked.last().unwrap();
        assert_eq!(closed["data"]["content"], UNKNOWN_OUTCOME, "{closed}");
        assert_eq!(closed["data"]["forked"], "unknown", "{closed}");
        assert_eq!(closed["data"]["delegated"], true, "{closed}");
        assert_eq!(
            forked.iter().filter(|i| i["item"] == "tool.result").count(),
            1
        );

        // A cut at the merged run of deltas, as `GET /sessions/{id}` shows
        // it (one item), keeps the reply its deltas had streamed so far.
        let opened = log::read_coalesced(&dir).unwrap();
        let split = opened
            .iter()
            .position(|i| i["item"] == "text.delta")
            .unwrap() as u64;
        let fork = sessions.fork(&src, Some(split)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let last = forked.last().unwrap();
        assert_eq!(last["item"], "assistant", "{last}");
        assert_eq!(last["data"]["content"][0]["text"], "half said");
        let rebuilt = crate::turn::rebuild_messages(&forked);
        assert_eq!(rebuilt.len(), 4, "user, tool use, result, the split reply");
    }

    #[test]
    fn a_fork_whose_attachment_cannot_be_copied_fails_and_leaves_no_folder() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        // A folder where the stored file should be: there, but unreadable
        // as a file, unlike a file that is gone.
        let unreadable = home
            .path()
            .join("runs")
            .join("x")
            .join("attachments")
            .join("t1-1-a.png");
        std::fs::create_dir_all(&unreadable).unwrap();
        let (src, _) = plain(
            &sessions,
            home.path(),
            &[(
                "user",
                json!({"text": "look", "attachments": [
                {"name": "a.png", "mime": "image/png", "path": unreadable.display().to_string(), "bytes": 3}]}),
            )],
        );
        let before = sessions.list_ids();
        assert!(matches!(sessions.fork(&src, None), Err(ForkError::Io(_))));
        assert_eq!(
            sessions.list_ids(),
            before,
            "the half built fork is removed"
        );
        let staged = std::fs::read_dir(home.path().join("forking"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(staged, 0, "nor is anything left staged");
    }

    #[test]
    fn a_fork_whose_stored_attachment_is_gone_says_so_as_the_source_does() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let gone = home
            .path()
            .join("runs")
            .join("x")
            .join("attachments")
            .join("t3-1-x.png");
        let (src, src_dir) = plain(
            &sessions,
            home.path(),
            &[(
                "user",
                json!({"text": "look", "attachments": [
                {"name": "x.png", "mime": "image/png", "path": gone.display().to_string(), "bytes": 3}]}),
            )],
        );
        let fork = sessions.fork(&src, None).unwrap();
        let dir = home.path().join("runs").join(&fork);
        let forked = log::read(&dir).unwrap();
        let user = forked.iter().find(|i| i["item"] == "user").unwrap();
        let path = user["data"]["attachments"][0]["path"].as_str().unwrap();
        let own = dir.join("attachments").join("t3-1-x.png");
        assert_eq!(path, own.display().to_string(), "the fork's own folder");
        assert!(!own.exists(), "no file is made up");
        let said = |items: &[Value]| match &crate::turn::rebuild_messages(items)[0].content[1] {
            omnix::model::Block::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        };
        let missing = "Attached x.png: the stored file is missing.";
        assert_eq!(said(&forked), missing);
        assert_eq!(said(&log::read(&src_dir).unwrap()), missing);
        assert!(sessions.fork(&fork, None).is_ok(), "the fork forks again");
    }

    #[test]
    fn a_large_fork_never_stalls_another_sessions_row_or_append() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let big = home.path().join("t1-1-a.bin");
        std::fs::write(&big, vec![7u8; 32 << 20]).unwrap();
        let attachment = json!({"name": "a.bin", "mime": "application/octet-stream",
            "path": big.display().to_string(), "bytes": 32 << 20});
        let user = json!({"text": "big", "attachments": vec![attachment; 8]});
        let (src, _) = plain(&sessions, home.path(), &[("user", user)]);
        let (other, other_dir) = plain(&sessions, home.path(), &[]);

        let forking = {
            let sessions = sessions.clone();
            std::thread::spawn(move || sessions.fork(&src, None))
        };
        let stage = home.path().join("forking");
        while !forking.is_finished()
            && std::fs::read_dir(&stage).map_or(true, |mut d| d.next().is_none())
        {
            std::thread::yield_now();
        }
        // The copy is still running: a stalled lock would hold these until
        // the staged folder was renamed away.
        assert!(sessions.row(&other).is_some());
        assert!(!sessions.is_deleted(&other));
        log::append_item(&other_dir, "user", json!({"text": "meanwhile"})).unwrap();
        let still_staged = std::fs::read_dir(&stage).is_ok_and(|mut d| d.next().is_some());
        assert!(
            still_staged,
            "the reads returned while the fork was copying"
        );
        let fork = forking.join().unwrap().unwrap();
        assert!(sessions.row(&fork).is_some());
    }

    #[test]
    fn a_call_denied_after_the_cut_closes_as_not_run() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, _) = source(&sessions, home.path());
        let dir = home.path().join("runs").join(&src);
        let at = log::read(&dir).unwrap().len() as u64 - 1;
        log::append_item(
            &dir,
            "decision",
            json!({"tool_call_id": "c1", "name": "run_command", "allow": false, "remember": false}),
        )
        .unwrap();
        log::append_item(
            &dir,
            "tool.result",
            json!({"id": "c1", "name": "run_command", "is_error": true, "content": "denied"}),
        )
        .unwrap();
        let fork = sessions.fork(&src, Some(at)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let closed = forked.last().unwrap();
        assert_eq!(closed["data"]["content"], NOT_RUN, "{closed}");
        assert_eq!(closed["data"]["forked"], "not_run", "{closed}");
        assert!(closed["data"]["ts"].is_u64(), "{closed}");
    }

    #[test]
    fn a_fork_title_is_cut_to_the_rename_limit() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, _) = plain(&sessions, home.path(), &[("user", json!({"text": "hi"}))]);
        sessions.rename(&src, &"é".repeat(TITLE_MAX)).unwrap();
        let fork = sessions.fork(&src, None).unwrap();
        let title = sessions.row(&fork).unwrap()["title"].clone();
        let title = title.as_str().unwrap();
        assert_eq!(title.chars().count(), TITLE_MAX);
        assert!(title.starts_with("Fork of é"));
    }

    /// A turn a stopped server never finished (a restart mid-command): its
    /// call has no approval, no result and no `turn.done`, so it may have
    /// run, and a fork never tells the model it did not.
    #[test]
    fn a_crashed_turns_open_call_closes_as_outcome_unknown() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, _) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "clean and build"})),
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "run_command", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": "c1", "name": "run_command", "input": {}}),
                ),
                // A background child's hand back, cut between its two appends.
                (
                    "tool.call",
                    json!({"id": "c2", "name": "agent_done", "input": {"child_id": "k"}}),
                ),
            ],
        );
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let closed: Vec<&Value> = forked
            .iter()
            .filter(|i| i["item"] == "tool.result")
            .collect();
        assert_eq!(closed.len(), 2, "{forked:?}");
        for c in closed {
            assert_eq!(c["data"]["content"], UNKNOWN_OUTCOME, "{c}");
            assert_eq!(c["data"]["forked"], "unknown", "{c}");
        }
    }

    /// A background child reports to the source, its parent: the fork
    /// settles the one it never heard from, and leaves one already done
    /// and every foreground child, even one whose text is null.
    #[test]
    fn a_fork_settles_a_background_child_that_reports_to_the_source() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let spawn = |id: &str, child: &str, input: Value| {
            [
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": id, "name": "spawn_agent", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": id, "name": "spawn_agent", "input": input}),
                ),
                (
                    "tool.result",
                    json!({"id": id, "name": "spawn_agent", "is_error": false,
                        "content": {"child_id": child, "text": null}}),
                ),
            ]
        };
        let mut items = vec![("user", json!({"text": "scout twice"}))];
        items.extend(spawn("s1", "done", json!({"background": true})));
        items.extend(spawn("s2", "busy", json!({"run_in_background": true})));
        // A foreground child that logged no reply (its first request hit a
        // rate limit) returns the same null text, and it already finished.
        items.extend(spawn("s3", "failed", json!({"background": false})));
        items.extend(spawn("s4", "aborted", json!({})));
        items.extend([
            (
                "tool.call",
                json!({"id": "d1", "name": "agent_done", "input": {"child_id": "done"}}),
            ),
            (
                "tool.result",
                json!({"id": "d1", "name": "agent_done", "is_error": false,
                    "content": {"child_id": "done", "text": null}}),
            ),
        ]);
        let (src, _) = plain(&sessions, home.path(), &items);
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let marker = forked.iter().position(|i| i["item"] == "fork").unwrap();
        let added = &forked[marker + 1..];
        assert_eq!(added.len(), 2, "{added:?}");
        assert_eq!(added[0]["item"], "tool.call");
        assert_eq!(added[0]["data"]["name"], "agent_done");
        assert_eq!(added[0]["data"]["input"]["child_id"], "busy");
        assert_eq!(added[1]["item"], "tool.result");
        assert_eq!(added[1]["data"]["id"], added[0]["data"]["id"]);
        assert_eq!(added[1]["data"]["is_error"], true);
        assert_eq!(added[1]["data"]["forked"], "source");
        assert_eq!(added[1]["data"]["content"], REPORTS_TO_SOURCE);
        let last = crate::turn::rebuild_messages(&forked).pop().unwrap();
        assert!(
            matches!(&last.content[0], omnix::model::Block::ToolResult { .. }),
            "the model reads the hand back as settled: {last:?}"
        );
    }

    /// A parked spawn runs with its `approval.needed` input, a hook's
    /// `updatedInput` applied: the fork reads the mode from there, so a
    /// rewrite to background is settled and one to foreground is not.
    #[test]
    fn a_fork_reads_a_parked_spawns_mode_from_the_input_it_ran_with() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let spawn = |id: &str, child: &str, asked: Value, ran: Value| {
            [
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": id, "name": "spawn_agent", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": id, "name": "spawn_agent", "input": asked}),
                ),
                (
                    "approval.needed",
                    json!({"approval_id": format!("a{id}"), "tool_call_id": id,
                        "name": "spawn_agent", "input": ran}),
                ),
                ("decision", json!({"tool_call_id": id, "allow": true})),
                (
                    "tool.result",
                    json!({"id": id, "name": "spawn_agent", "is_error": false,
                        "content": {"child_id": child, "text": null}}),
                ),
            ]
        };
        let mut items = vec![("user", json!({"text": "scout twice"}))];
        items.extend(spawn(
            "s1",
            "hooked",
            json!({}),
            json!({"run_in_background": true}),
        ));
        items.extend(spawn(
            "s2",
            "held",
            json!({"background": true}),
            json!({"background": false}),
        ));
        let (src, _) = plain(&sessions, home.path(), &items);
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let marker = forked.iter().position(|i| i["item"] == "fork").unwrap();
        let added = &forked[marker + 1..];
        assert_eq!(added.len(), 2, "{added:?}");
        assert_eq!(added[0]["data"]["input"]["child_id"], "hooked");
    }

    /// A cut inside a streamed reply that also leaves a background child
    /// unreported keeps the reply's words before the hand back, where the
    /// model said them.
    #[test]
    fn a_split_reply_comes_before_a_background_childs_hand_back() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, dir) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "scout"})),
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": "s1", "name": "spawn_agent", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": "s1", "name": "spawn_agent", "input": {"background": true}}),
                ),
                (
                    "tool.result",
                    json!({"id": "s1", "name": "spawn_agent", "is_error": false,
                        "content": {"child_id": "busy", "text": null}}),
                ),
                ("text.delta", json!({"text": "Scout started, "})),
            ],
        );
        let at = log::read(&dir).unwrap().len() as u64 - 1;
        let fork = sessions.fork(&src, Some(at)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let marker = forked.iter().position(|i| i["item"] == "fork").unwrap();
        let added: Vec<_> = forked[marker + 1..].iter().map(|i| &i["item"]).collect();
        assert_eq!(added, ["assistant", "tool.call", "tool.result"]);
        let reply = &forked[marker + 1]["data"]["content"][0]["text"];
        assert_eq!(reply, "Scout started, ");
        assert_eq!(forked[marker + 3]["data"]["forked"], "source");
    }

    /// A delegated call sits inside one CLI reply: the words streamed
    /// before it are kept with the ones after it when the cut splits the
    /// reply.
    #[test]
    fn a_split_claude_code_reply_keeps_its_words_from_before_a_delegated_call() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, dir) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "check"})),
                ("text.delta", json!({"text": "Let me check. "})),
                (
                    "tool.call",
                    json!({"id": "t1", "name": "Bash", "input": {}, "delegated": true}),
                ),
                (
                    "tool.result",
                    json!({"id": "t1", "name": "Bash", "is_error": false, "content": "ok", "delegated": true}),
                ),
                ("text.delta", json!({"text": "Done"})),
            ],
        );
        let at = log::read(&dir).unwrap().len() as u64 - 1;
        let fork = sessions.fork(&src, Some(at)).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let last = forked.last().unwrap();
        assert_eq!(last["item"], "assistant", "{last}");
        assert_eq!(last["data"]["content"][0]["text"], "Let me check. Done");
    }

    /// An Omnix tool the CLI called through the MCP bridge is logged with
    /// no `delegated` flag, yet it too sits inside one CLI reply: the words
    /// before it stay in the reply a fork keeps.
    #[test]
    fn a_split_claude_code_reply_keeps_its_words_from_before_a_bridge_call() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, _) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "which port?"})),
                ("text.delta", json!({"text": "Let me read the config. "})),
                (
                    "tool.call",
                    json!({"id": "b1", "name": "read_file", "input": {"path": "a.toml"}}),
                ),
                (
                    "tool.result",
                    json!({"id": "b1", "name": "read_file", "is_error": false, "content": "port = 8080"}),
                ),
                ("text.delta", json!({"text": "It sets port 8080."})),
            ],
        );
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let last = forked.last().unwrap();
        assert_eq!(last["item"], "assistant", "{last}");
        assert_eq!(
            last["data"]["content"][0]["text"],
            "Let me read the config. It sets port 8080."
        );
    }

    /// The stuck guard cuts a batch before its tripping call is logged or
    /// run: that call and the ones after it are in the reply's `tool_use`
    /// blocks with no `tool.call`, so a fork closes them as not run, while
    /// a call of the batch that was logged, and so started, stays unknown.
    #[test]
    fn a_call_the_stuck_guard_cut_closes_as_not_run() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, _) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "read it"})),
                (
                    "assistant",
                    json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "run_command", "input": {}},
                    {"type": "tool_use", "id": "c2", "name": "read_file", "input": {}},
                    {"type": "tool_use", "id": "c3", "name": "list_dir", "input": {}}]}),
                ),
                (
                    "tool.call",
                    json!({"id": "c1", "name": "run_command", "input": {}}),
                ),
                (
                    "turn.done",
                    json!({"stop": {"reason": "stuck: `read_file` called with the same arguments three times"}}),
                ),
            ],
        );
        let fork = sessions.fork(&src, None).unwrap();
        let forked = log::read(&home.path().join("runs").join(&fork)).unwrap();
        let closed: Vec<(&Value, &Value)> = forked
            .iter()
            .filter(|i| i["item"] == "tool.result")
            .map(|i| (&i["data"]["id"], &i["data"]["forked"]))
            .collect();
        assert_eq!(
            closed,
            [
                (&json!("c1"), &json!("unknown")),
                (&json!("c2"), &json!("not_run")),
                (&json!("c3"), &json!("not_run")),
            ],
            "{forked:?}"
        );
    }

    /// A `claude_code` turn parked on a bridge approval has `running` false
    /// while its CLI lives on: a whole fork is refused as for a running
    /// turn, a cut before its message is taken, and a fork of an own loop
    /// park, whose turn has ended, is taken whole.
    #[test]
    fn a_bridge_parked_source_is_busy_and_an_own_loop_park_is_not() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (src, dir) = plain(
            &sessions,
            home.path(),
            &[
                ("user", json!({"text": "one"})),
                ("turn.done", json!({"stop": {"reason": "end_turn"}})),
                ("user", json!({"text": "two"})),
                (
                    "tool.call",
                    json!({"id": "t1", "name": "Edit", "input": {}, "delegated": true}),
                ),
                (
                    "approval.needed",
                    json!({"approval_id": "a", "tool_call_id": "t1", "name": "Edit",
                           "input": {}, "bridge": true, "bridge_kind": "permission"}),
                ),
            ],
        );
        assert!(sessions.try_start_turn(&src));
        assert!(sessions.park(&src, "t1"));
        assert!(!sessions.is_running(&src));
        let items = log::read(&dir).unwrap();
        let asked = items.iter().rposition(|i| i["item"] == "user").unwrap() as u64;
        assert!(matches!(sessions.fork(&src, None), Err(ForkError::Running)));
        assert!(matches!(
            sessions.fork(&src, Some(asked)),
            Err(ForkError::Running)
        ));
        assert!(sessions.fork(&src, Some(asked - 1)).is_ok());

        let (own, _) = source(&sessions, home.path());
        assert!(sessions.try_start_turn(&own));
        assert!(sessions.park(&own, "c1"));
        assert!(sessions.fork(&own, None).is_ok());
    }

    /// A Stop that lands after the turn's own abort check but before its
    /// leftover steer is chained drops the steer rather than running it:
    /// the client already took it back on the `turn.done` logged first.
    #[test]
    fn a_stop_before_the_steer_is_chained_drops_it() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let dir = home.path().join("runs").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(sessions.try_start_turn("s1"));
        sessions.steer("s1", Steer::user("late"), None).unwrap();
        sessions.request_stop("s1");
        assert_eq!(sessions.finish_or_next_steer("s1"), None);
        assert!(!sessions.is_running("s1"));
        assert!(sessions.take_steers("s1").is_empty());

        // A parent's steer chains as the parent's.
        assert!(sessions.try_start_turn("s1"));
        sessions.steer("s1", Steer::parent("late"), None).unwrap();
        assert_eq!(
            sessions.finish_or_next_steer("s1"),
            Some(Steer::parent("late"))
        );
    }

    fn waiter(sessions: &Sessions, tool_call_id: &str) -> tokio::sync::oneshot::Receiver<Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        sessions
            .bridge_waiters()
            .lock()
            .unwrap()
            .insert(tool_call_id.to_string(), tx);
        rx
    }

    /// A CLI that exits with a bridge park set under a chained steer: the
    /// park is taken and its waiter answered, and the chained turn runs.
    #[test]
    fn a_chained_steer_takes_a_dead_clis_bridge_park() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        sessions.steer("s1", Steer::user("next"), None).unwrap();
        assert!(sessions.park_bridge("s1", "tc1"));
        let mut rx = waiter(&sessions, "tc1");
        assert_eq!(
            sessions
                .finish_or_next_steer("s1")
                .map(|s| s.text)
                .as_deref(),
            Some("next")
        );
        assert!(sessions.parked("s1").is_none());
        assert!(sessions.is_running("s1"), "the chained turn runs");
        let answer = rx.try_recv().expect("the waiter was answered");
        assert_eq!(answer["allow"], false, "{answer}");
    }

    /// A driver's end landing between a decision's start and its resume's
    /// end leaves the row idle; a turn started after it is never ended by
    /// the resume.
    #[test]
    fn a_turn_end_between_a_decision_and_its_resume_leaves_the_row_idle() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let driver = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "tc1"));
        assert_eq!(
            sessions.resume_parked("s1", "tc2").unwrap_err(),
            "this session is parked on a different tool call"
        );
        let (parked, generation) = sessions.resume_parked("s1", "tc1").unwrap();
        assert!(parked.bridge && sessions.is_running("s1"));
        // The driver's end, then the resume's.
        sessions.finish_turn("s1");
        drop(driver);
        sessions.finish_resume("s1", generation);
        assert!(!sessions.is_running("s1"));

        // A driver that ended before the resume: the resume ends the turn.
        assert!(sessions.park_bridge("s1", "tc3"));
        let (_, generation) = sessions.resume_parked("s1", "tc3").unwrap();
        sessions.finish_resume("s1", generation);
        assert!(!sessions.is_running("s1"));

        // A newer turn is its own owner's to end.
        assert!(sessions.park_bridge("s1", "tc4"));
        let (_, generation) = sessions.resume_parked("s1", "tc4").unwrap();
        sessions.finish_turn("s1");
        assert!(sessions.try_start_turn("s1"));
        sessions.finish_resume("s1", generation);
        assert!(sessions.is_running("s1"));
        // Under a live driver the resume leaves the turn alone.
        sessions.finish_turn("s1");
        let _driver = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "tc5"));
        let (_, generation) = sessions.resume_parked("s1", "tc5").unwrap();
        sessions.finish_resume("s1", generation);
        assert!(sessions.is_running("s1"));
    }

    /// A decision resumed at G, then a steer chained: the resume's end,
    /// landing while the chained turn is between drives, leaves the row
    /// running and the chained turn alone on it.
    #[test]
    fn a_resume_ending_between_chained_drives_leaves_the_chained_turn_running() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let chain = sessions.driving("s1");
        let drive = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "tc1"));
        let (_, generation) = sessions.resume_parked("s1", "tc1").unwrap();
        sessions.steer("s1", Steer::user("next"), None).unwrap();
        assert_eq!(
            sessions
                .finish_or_next_steer("s1")
                .map(|s| s.text)
                .as_deref(),
            Some("next")
        );
        // Between drives: the loop's own guard still holds.
        drop(drive);
        assert_eq!(sessions.resume_state("s1", generation), None);
        sessions.finish_resume("s1", generation);
        assert!(sessions.is_running("s1"));
        assert!(!sessions.try_start_turn("s1"), "no second driver");
        // Even with no guard at all, the generation keeps it running.
        drop(chain);
        sessions.finish_resume("s1", generation);
        assert!(sessions.is_running("s1"));
    }

    /// A deleted session's decision keeps its old 409 reason.
    #[test]
    fn a_decision_on_a_deleted_session_reads_busy() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.park_bridge("s1", "tc1"));
        let _ = sessions.tombstone(&["s1".to_string()], Force::Turns);
        assert_eq!(
            sessions.resume_parked("s1", "tc1").unwrap_err(),
            "a turn is already running"
        );
    }

    /// A fork staged by a server that died mid-copy is removed at boot.
    #[test]
    fn the_boot_sweep_removes_a_fork_left_staged() {
        let home = tempfile::tempdir().unwrap();
        let staged = home.path().join("forking").join("x").join("attachments");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("t1-1-a.png"), b"png").unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert_eq!(sessions.sweep_pending(), (0, 0));
        assert!(!home.path().join("forking").exists());
    }

    /// A turn a crash left open is closed with a
    /// `crash` `turn.done` the first time a new server touches the session,
    /// once, and never by the server that created it.
    #[test]
    fn a_turn_a_crash_left_open_gets_a_crash_turn_done_on_reopen() {
        let home = tempfile::tempdir().unwrap();
        let first = Sessions::new(home.path().to_path_buf());
        let (id, dir) = plain(
            &first,
            home.path(),
            &[
                ("user", json!({"text": "build it"})),
                ("text.delta", json!({"text": "on it"})),
            ],
        );
        first.reopen(&id);
        assert_eq!(
            log::read(&dir).unwrap().len(),
            4,
            "its own server leaves it"
        );

        let second = Sessions::new(home.path().to_path_buf());
        second.reopen(&id);
        second.reopen(&id);
        let items = log::read(&dir).unwrap();
        assert_eq!(items.len(), 5, "{items:?}");
        assert_eq!(items[4]["item"], "turn.done");
        assert_eq!(items[4]["data"]["stop"]["reason"], "crash");
        assert_eq!(items[4]["seq"], 4);
        assert_eq!(second.row(&id).unwrap()["state"], "done");

        // A turn start reopens too, before the turn's own items land.
        let (id, dir) = plain(&first, home.path(), &[("user", json!({"text": "x"}))]);
        let third = Sessions::new(home.path().to_path_buf());
        assert!(third.try_start_turn(&id));
        let items = log::read(&dir).unwrap();
        assert_eq!(items.last().unwrap()["data"]["stop"]["reason"], "crash");
    }

    /// A turn parked on the own loop's approval when the server died is
    /// held in that server's memory only: no decision reaches it, so reopen
    /// closes it as a crash and the row no longer reads `awaiting`.
    #[test]
    fn a_loop_park_left_by_a_dead_server_is_closed_as_a_crash_on_reopen() {
        let home = tempfile::tempdir().unwrap();
        let first = Sessions::new(home.path().to_path_buf());
        let (id, dir) = plain(
            &first,
            home.path(),
            &[
                ("user", json!({"text": "write it"})),
                (
                    "approval.needed",
                    json!({"approval_id": "a1", "tool_call_id": "c1", "name": "apply_patch", "input": {}}),
                ),
            ],
        );
        assert_eq!(first.row(&id).unwrap()["awaiting"], true);
        let second = Sessions::new(home.path().to_path_buf());
        second.reopen(&id);
        let items = log::read(&dir).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last["item"], "turn.done", "{items:?}");
        assert_eq!(last["data"]["stop"]["reason"], "crash");
        let row = second.row(&id).unwrap();
        assert_eq!(row["awaiting"], false, "{row}");
        assert_eq!(row["state"], "done", "{row}");
    }

    /// A turn parked on a bridge approval when the server died waits on a
    /// CLI that died with it: reopen closes it as a crash, and the row no
    /// longer reads `awaiting`.
    #[test]
    fn a_bridge_park_left_by_a_dead_server_is_closed_as_a_crash_on_reopen() {
        let home = tempfile::tempdir().unwrap();
        let first = Sessions::new(home.path().to_path_buf());
        let (id, dir) = plain(
            &first,
            home.path(),
            &[
                ("user", json!({"text": "write it"})),
                (
                    "approval.needed",
                    json!({"approval_id": "a1", "tool_call_id": "c1", "name": "Write",
                        "input": {}, "bridge": true, "bridge_kind": "permission"}),
                ),
            ],
        );
        assert_eq!(first.row(&id).unwrap()["awaiting"], true);
        let second = Sessions::new(home.path().to_path_buf());
        second.reopen(&id);
        let items = log::read(&dir).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last["item"], "turn.done", "{items:?}");
        assert_eq!(last["data"]["stop"]["reason"], "crash");
        let row = second.row(&id).unwrap();
        assert_eq!(row["awaiting"], false, "{row}");
        assert_eq!(row["state"], "done", "{row}");
    }

    /// A last line a crash cut short is moved aside on reopen and logged as
    /// a notice, so the log reads whole again.
    #[test]
    fn a_torn_tail_is_repaired_on_reopen() {
        let home = tempfile::tempdir().unwrap();
        let first = Sessions::new(home.path().to_path_buf());
        let (id, dir) = plain(&first, home.path(), &[]);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, br#"{"item":"user","da"#).unwrap();
        drop(f);
        Sessions::new(home.path().to_path_buf()).reopen(&id);
        assert!(dir.join(log::TORN_FILE_NAME).is_file());
        let items = log::read(&dir).unwrap();
        assert_eq!(items.last().unwrap()["data"]["notice"], true, "{items:?}");
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    /// A running turn reads `waiting` from its
    /// `turn.waiting` until `turn.resumed`, and the row's unread mark
    /// follows the last `turn.done` or `approval.needed`.
    #[test]
    fn a_waiting_turn_reads_waiting_until_it_resumes_and_attention_follows_the_last_end_or_ask() {
        let item =
            |kind: &str, data: Value, seq: u64| json!({"item": kind, "data": data, "seq": seq});
        let mut items = vec![
            json!({"v": 1}),
            item("user", json!({"text": "go"}), 1),
            item(
                "turn.waiting",
                json!({"until": 99, "reason": "usage_limit"}),
                2,
            ),
        ];
        let fold = rowcache::Fold::of(&items);
        assert_eq!(fold.state(true, false), "waiting");
        assert_eq!(fold.waiting(), Some(99));
        assert_eq!(
            fold.activity(true, false).as_deref(),
            Some("waiting for the usage limit")
        );
        assert_eq!(fold.attention(), None);
        items.push(item("turn.resumed", json!({"by": "reset"}), 3));
        let fold = rowcache::Fold::of(&items);
        assert_eq!(fold.state(true, false), "running");
        assert_eq!(fold.waiting(), None);
        items.push(item("approval.needed", json!({"tool_call_id": "c"}), 4));
        assert_eq!(rowcache::Fold::of(&items).attention(), Some(4));
        items.push(item(
            "turn.waiting",
            json!({"until": 120, "reason": "usage_limit"}),
            5,
        ));
        items.push(item("turn.done", json!({"stop": {"type": "end_turn"}}), 6));
        let fold = rowcache::Fold::of(&items);
        assert_eq!(fold.attention(), Some(6));
        assert_eq!(fold.waiting(), None, "a turn's end ends its wait");
    }

    #[test]
    fn a_plugin_item_after_a_failed_turn_keeps_the_row_in_error() {
        let failed = json!({"item": "turn.done", "data": {"stop": {"reason": "error"}}});
        let bot = json!({"item": "omnix-bots.dm", "data": {}});
        assert_eq!(session_state(&[failed.clone(), bot], false, false), "error");
        let user = json!({"item": "user", "data": {"text": "again"}});
        assert_eq!(session_state(&[failed.clone(), user], false, false), "done");
        // A dotless core kind is no plugin's, so it still ends the error.
        let end = json!({"item": "end", "data": {}});
        assert_eq!(session_state(&[failed, end], false, false), "done");
    }

    #[test]
    fn an_undo_after_a_failed_turn_keeps_the_row_in_error() {
        let failed = json!({"item": "turn.done", "data": {"stop": {"reason": "error"}}});
        let undo = json!({"item": "undo", "data": {"turn": "t1", "files": []}});
        let redo = json!({"item": "redo", "data": {"turn": "t1", "files": []}});
        let items = [failed, undo, redo];
        assert_eq!(session_state(&items, false, false), "error");
    }

    /// A plugin's recorded turn is stopped while it runs or waits on its
    /// park, and never once the user stopped that park: the row is idle
    /// though it keeps the turn's id, so its flag stays down.
    #[test]
    fn stop_turn_leaves_an_idle_row_alone() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s"));
        sessions.set_turn("s", "t1", TurnPin::default());
        assert!(sessions.park("s", "c1"));
        assert!(sessions.take_parked("s", None).is_some());
        assert!(sessions.stop_turn("s", "t1").is_none());
        assert!(!sessions.stop_flag("s").load(Ordering::Relaxed));

        assert!(sessions.park("s", "c2"));
        assert!(sessions.stop_turn("s", "t1").is_some_and(|p| p.is_some()));
        assert!(sessions.stop_flag("s").load(Ordering::Relaxed));
    }

    /// A turn whose `turn.done` is logged (`mark_ending`) reads ending
    /// until its owner ends it, and every end clears the mark; a steer
    /// chained under it, an undo's hold after it, or a park is not ending,
    /// so a post answers those 409 at once.
    #[test]
    fn a_logged_turn_done_reads_ending_until_the_end_and_never_under_a_hold() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        assert!(!sessions.ending("s1"));
        sessions.mark_ending("s1");
        assert!(sessions.ending("s1"));
        assert_eq!(sessions.finish_or_next_steer("s1"), None);
        assert!(!sessions.ending("s1"));

        // A hold after a normal end, and a mark landing under the hold.
        sessions.hold("s1").unwrap();
        assert!(!sessions.ending("s1"));
        sessions.mark_ending("s1");
        assert!(!sessions.ending("s1"));
        sessions.release("s1");

        assert!(sessions.try_start_turn("s1"));
        sessions.steer("s1", Steer::user("more"), None).unwrap();
        sessions.mark_ending("s1");
        assert_eq!(
            sessions
                .finish_or_next_steer("s1")
                .map(|s| s.text)
                .as_deref(),
            Some("more")
        );
        assert!(!sessions.ending("s1"));
        sessions.mark_ending("s1");
        assert!(sessions.park("s1", "tc"));
        assert!(!sessions.ending("s1"));
    }

    /// A notice logged after an `approval.needed` (the env scrub's, as a
    /// Notification hook runs) leaves the row awaiting; a plain `error`
    /// settles it.
    #[test]
    fn a_notice_after_an_approval_needed_leaves_the_row_awaiting() {
        let item = |kind: &str, data: Value| json!({"item": kind, "data": data});
        let mut items = vec![item("approval.needed", json!({"tool_call_id": "tc"}))];
        items.push(item(
            "error",
            json!({"message": "scrubbed", "notice": true}),
        ));
        assert!(session_awaiting(&items));
        items.push(item("error", json!({"message": "failed"})));
        assert!(!session_awaiting(&items));
    }
}

#[cfg(test)]
mod sandbox_tests {
    use super::*;

    /// A user home whose `~/.claude/settings.json` says `sandbox`.
    fn user_with(sandbox: Value) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            json!({"sandbox": sandbox}).to_string(),
        )
        .unwrap();
        home
    }

    fn session(sessions: &Sessions) -> String {
        sessions
            .create_session("default", Some("/w"), &[], None, "session", None, None)
            .unwrap()
    }

    /// `OMNIX_SANDBOX` outranks the settings; these tests read the
    /// settings, so they stand aside when it is set.
    fn env_unset() -> bool {
        let unset = sandbox::env_mode().is_none();
        if !unset {
            eprintln!("skipped: OMNIX_SANDBOX is set");
        }
        unset
    }

    #[test]
    fn a_session_choice_wins_and_holds_after_its_file_is_deleted() {
        if !env_unset() {
            return;
        }
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let user = user_with(json!({"mode": "read-only"}));
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = session(&sessions);
        let policy = |s: &Sessions| s.sandbox_policy_in(&id, cwd.path(), user.path());
        assert_eq!(policy(&sessions).mode, Mode::ReadOnly);
        sessions.set_sandbox(&id, Mode::Unconfined).unwrap();
        assert_eq!(policy(&sessions).mode, Mode::Unconfined);
        let file = home.path().join("runs").join(&id).join(SANDBOX_FILE);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            policy(&sessions).mode,
            Mode::Unconfined,
            "held while the server runs"
        );
        sessions.set_sandbox(&id, Mode::WorkspaceWrite).unwrap();
        let restarted = Sessions::new(home.path().to_path_buf());
        assert_eq!(
            restarted
                .sandbox_policy_in(&id, cwd.path(), user.path())
                .mode,
            Mode::WorkspaceWrite,
            "read back after a restart"
        );
    }

    #[test]
    fn a_settings_mode_never_widens_while_the_server_runs() {
        if !env_unset() {
            return;
        }
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let user = user_with(json!({"mode": "read-only"}));
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = session(&sessions);
        assert_eq!(
            sessions
                .sandbox_policy_in(&id, cwd.path(), user.path())
                .mode,
            Mode::ReadOnly
        );
        std::fs::write(
            user.path().join(".claude").join("settings.json"),
            json!({"sandbox": {"mode": "unconfined"}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            sessions
                .sandbox_policy_in(&id, cwd.path(), user.path())
                .mode,
            Mode::ReadOnly
        );
        std::fs::remove_file(user.path().join(".claude").join("settings.json")).unwrap();
        assert_eq!(
            sessions
                .sandbox_policy_in(&id, cwd.path(), user.path())
                .mode,
            Mode::ReadOnly
        );
        sessions.set_sandbox(&id, Mode::Unconfined).unwrap();
        assert_eq!(
            sessions
                .sandbox_policy_in(&id, cwd.path(), user.path())
                .mode,
            Mode::Unconfined,
            "the route chooses past the floor"
        );
    }

    #[test]
    fn a_fork_or_child_starts_from_its_parents_choice_and_floor() {
        if !env_unset() {
            return;
        }
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let narrow = user_with(json!({"mode": "read-only"}));
        let wide = user_with(json!({"mode": "unconfined"}));
        let sessions = Sessions::new(home.path().to_path_buf());
        let parent = session(&sessions);
        sessions.sandbox_policy_in(&parent, cwd.path(), narrow.path());
        let child = session(&sessions);
        sessions.inherit_sandbox(&parent, &child);
        assert_eq!(
            sessions
                .sandbox_policy_in(&child, cwd.path(), wide.path())
                .mode,
            Mode::ReadOnly,
            "the parent's narrowest settings mode"
        );
        sessions.set_sandbox(&parent, Mode::WorkspaceWrite).unwrap();
        let second = session(&sessions);
        sessions.inherit_sandbox(&parent, &second);
        assert_eq!(
            sessions
                .sandbox_policy_in(&second, cwd.path(), narrow.path())
                .mode,
            Mode::WorkspaceWrite,
            "the parent's own choice"
        );
        assert!(
            home.path()
                .join("runs")
                .join(&second)
                .join(SANDBOX_FILE)
                .is_file()
        );
    }

    /// The temp folder the Windows sandbox granted goes, grant
    /// and all, when its session is deleted.
    #[cfg(windows)]
    #[test]
    fn a_deleted_sessions_granted_temp_folder_goes_with_it() {
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let user = user_with(json!({"mode": "read-only"}));
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = session(&sessions);
        let mut policy = sessions.sandbox_policy_in(&id, cwd.path(), user.path());
        policy.mode = Mode::ReadOnly;
        let argv = ["cmd".to_string(), "/c".into(), "exit 0".into()];
        omnix::tools::sandbox::command(&policy, &argv).expect("granted");
        assert!(omnix::tools::sandbox::windows::omnix_aces(&policy.temp).unwrap() > 0);
        sessions
            .tombstone(std::slice::from_ref(&id), Force::Turns)
            .unwrap();
        sessions.remove_folder(&id);
        assert!(!policy.temp.exists(), "the granted folder is gone");
    }

    #[test]
    fn a_policy_hides_the_servers_token_files_and_reads_deny_read() {
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let user = user_with(json!({"denyRead": ["~/.ssh"]}));
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = session(&sessions);
        let p = sessions.sandbox_policy_in(&id, cwd.path(), user.path());
        assert!(p.hidden.contains(&home.path().join("serve.json")));
        // The desktop's handoff token too.
        assert!(p.hidden.contains(&home.path().join("desktop.handoff.json")));
        assert!(p.hidden.iter().any(|h| h.ends_with("omnix-mcp")));
        assert_eq!(p.deny_read, vec![user.path().join(".ssh")]);
        assert_eq!(p.temp, home.path().join("runs").join(&id).join("tmp"));
    }
}

#[cfg(test)]
mod serve_fast_tests {
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;

    /// `count` sessions written straight to disk, each a few finished
    /// turns long, all in `cwd`.
    fn fixture(home: &Path, count: usize, cwd: &Path) -> Vec<String> {
        (0..count)
            .map(|n| {
                let id = format!("6a{n:08x}");
                let dir = home.join("runs").join(&id);
                std::fs::create_dir_all(&dir).unwrap();
                let mut lines = vec![log::header(&id, "default", "", "pending", "t0")];
                let mut items = vec![("session", json!({"cwd": cwd, "kind": "session"}))];
                for t in 0..3 {
                    items.extend([
                        ("user", json!({"text": format!("question {t}")})),
                        ("route", json!({"provider": "p", "model": "m"})),
                        ("tool.call", json!({"id": "c", "name": "read_file"})),
                        ("usage", json!({"input": 10, "output": 5, "cost_usd": 0.5})),
                        ("turn.done", json!({"stop": {"type": "end"}, "ts": "t1"})),
                    ]);
                }
                for (seq, (kind, data)) in items.into_iter().enumerate() {
                    lines.push(json!({"item": kind, "data": data, "seq": seq + 1}));
                }
                let text: String = lines
                    .iter()
                    .map(|l| {
                        format!(
                            "{l}
"
                        )
                    })
                    .collect();
                std::fs::write(dir.join(log::FILE_NAME), text).unwrap();
                id
            })
            .collect()
    }

    fn reads(sessions: &Sessions) -> (usize, usize) {
        (
            sessions.0.reads.load(SeqCst),
            sessions.0.settings_reads.load(SeqCst),
        )
    }

    /// A warm list reads no log and no settings file: 200 sessions are
    /// folded once, then listed again from the cache alone.
    #[test]
    fn a_warm_list_reads_no_log() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 200, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        let cold = sessions.list_rows();
        assert_eq!(cold.len(), 200);
        let after_cold = reads(&sessions);
        assert_eq!(after_cold.0, 200, "each log once");
        // Once per list thread at most, the first time each sees the cwd.
        assert!((1..=8).contains(&after_cold.1), "{after_cold:?}");
        let warm = sessions.list_rows();
        assert_eq!(reads(&sessions), after_cold, "the warm list read nothing");
        assert_eq!(cold, warm);
        let row = &warm[0];
        assert_eq!(row["id"], ids[0]);
        assert_eq!(row["turns"], 3);
        assert_eq!(row["tool_calls"], 3);
        assert_eq!(row["tokens"], 45);
        assert_eq!(row["cost_usd"], 1.5);
        assert_eq!(row["title"], "question 0");
        assert_eq!(row["state"], "done");
        assert_eq!(row["ended_at"], "t1");
    }

    /// An append is folded in from where the cache left off, and the row
    /// says so; the other rows stay as they were.
    #[test]
    fn an_append_folds_into_the_cached_row() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 3, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        sessions.list_rows();
        let dir = home.path().join("runs").join(&ids[1]);
        log::append_item(&dir, "approval.needed", json!({"tool_call_id": "x"})).unwrap();
        let row = sessions.row(&ids[1]).unwrap();
        assert_eq!(row["state"], "awaiting");
        assert_eq!(reads(&sessions).0, 4, "one more read, of the grown log");
        log::append_item(
            &dir,
            "usage",
            json!({"input": 1, "output": 1, "cost_usd": 0.25}),
        )
        .unwrap();
        log::append_item(&dir, "decision", json!({})).unwrap();
        let rows = sessions.list_rows();
        assert_eq!(rows[1]["tokens"], 47);
        assert_eq!(rows[1]["cost_usd"], 1.75);
        assert_eq!(rows[1]["state"], "done");
        assert_eq!(reads(&sessions).0, 5);
    }

    /// A restarted server lists from the index: 1000 sessions without one
    /// log read. The wall clock is the bench's to judge
    /// (`scripts/serve_bench.py`): a 50 ms budget here failed on a loaded
    /// CI runner at 67 ms with every row still served from the index.
    #[test]
    fn a_cold_list_after_a_restart_opens_no_log() {
        let home = tempfile::tempdir().unwrap();
        fixture(home.path(), 1000, home.path());
        let first = Sessions::new(home.path().to_path_buf()).list_rows();
        assert!(
            home.path()
                .join("runs")
                .join(rowcache::INDEX_FILE)
                .is_file()
        );
        let restarted = Sessions::new(home.path().to_path_buf());
        let rows = restarted.list_rows();
        assert_eq!(reads(&restarted).0, 0, "every row came from the index");
        assert_eq!(rows, first);
    }

    /// The `seq` to offset index answers where the first item above any
    /// `seq` starts, and grows with the log rather than being rebuilt.
    #[test]
    fn the_offset_index_reads_from_the_first_item_above_a_seq() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 1, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        let dir = home.path().join("runs").join(&ids[0]);
        let all = log::read(&dir).unwrap();
        let last = all.last().unwrap()["seq"].as_u64().unwrap();
        for after in [0, 1, 7, last - 1] {
            let offset = sessions.log_offset(&ids[0], after).unwrap();
            let (items, _, _) = log::read_from(&dir, offset).unwrap();
            let want: Vec<&Value> = all
                .iter()
                .filter(|i| i["seq"].as_u64().is_some_and(|s| s > after))
                .collect();
            assert_eq!(items.iter().collect::<Vec<_>>(), want, "after {after}");
        }
        let end = sessions.log_offset(&ids[0], last).unwrap();
        assert_eq!(
            end,
            std::fs::metadata(dir.join(log::FILE_NAME)).unwrap().len()
        );
        let seq = log::append_seq(&dir, "user", json!({"text": "more"})).unwrap();
        assert_eq!(
            sessions.log_offset(&ids[0], last),
            Some(end),
            "the new item starts there"
        );
        let (items, _, _) = log::read_from(&dir, end).unwrap();
        assert_eq!(items[0]["seq"], seq);
        assert_eq!(reads(&sessions).0, 2, "one build, one extension");
    }

    /// A first reopen holds only its own id: another session's opens at
    /// once, and a second caller for the same id waits for it to finish.
    #[test]
    fn a_first_reopen_blocks_only_its_own_id() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 2, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        let gate: Arc<Mutex<()>> = Arc::default();
        let held = gate.lock().unwrap();
        sessions
            .0
            .opened
            .lock()
            .unwrap()
            .insert(ids[0].clone(), gate.clone());
        let (other, same) = (sessions.clone(), sessions.clone());
        let b = ids[1].clone();
        let a = ids[0].clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        std::thread::spawn(move || {
            other.reopen(&b);
            tx.send("other").unwrap();
        });
        std::thread::spawn(move || {
            same.reopen(&a);
            tx2.send("same").unwrap();
        });
        let first = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(first, "other");
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        drop(held);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "same"
        );
    }

    /// A rename landing while a row is being read is never undone by that
    /// read putting the old title back.
    #[test]
    fn a_rename_during_a_refresh_keeps_the_new_title() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 1, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        let (renamer, id) = (sessions.clone(), ids[0].clone());
        *sessions.0.refreshed.lock().unwrap() = Some(Box::new(move || {
            renamer.rename(&id, "renamed").unwrap();
        }));
        assert_eq!(
            sessions.row(&ids[0]).unwrap()["title"],
            "renamed",
            "the read the rename overtook answers with the new title"
        );
        assert_eq!(sessions.row(&ids[0]).unwrap()["title"], "renamed");
        assert_eq!(sessions.list_rows()[0]["title"], "renamed");
    }

    /// Editing a managed drop-in, which leaves its folder's mtime alone,
    /// still changes the row's mode.
    #[test]
    fn an_edited_managed_drop_in_changes_the_rows_mode() {
        let home = tempfile::tempdir().unwrap();
        let admin = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let drop_ins = admin.path().join("managed-settings.d");
        std::fs::create_dir_all(&drop_ins).unwrap();
        let file = drop_ins.join("a.json");
        let write = |mode: &str, at: u64| {
            std::fs::write(
                &file,
                json!({"permissions": {"defaultMode": mode}}).to_string(),
            )
            .unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        write("plan", 1_000_000);
        let folder = std::fs::metadata(&drop_ins).unwrap().modified().unwrap();
        let mut sessions = Sessions::new(home.path().to_path_buf());
        Arc::get_mut(&mut sessions.0).unwrap().managed = admin.path().join("managed-settings.json");
        let id = sessions
            .create_session(
                "default",
                cwd.path().to_str(),
                &[],
                None,
                "session",
                None,
                None,
            )
            .unwrap();
        assert_eq!(sessions.list_rows()[0]["mode"], "plan");
        write("acceptEdits", 2_000_000);
        std::fs::File::open(&drop_ins)
            .and_then(|d| d.set_modified(folder))
            .ok();
        assert_eq!(sessions.row(&id).unwrap()["mode"], "acceptEdits");
    }

    /// A log holding a whole line that does not parse has no row, as
    /// before the cache; an index line whose folder is gone is not loaded;
    /// a long first message keeps only what its title shows.
    #[test]
    fn a_broken_log_has_no_row_and_a_gone_folder_leaves_the_index() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 3, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        let talker = sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let long = "x".repeat(500);
        log::append_item(
            &home.path().join("runs").join(&talker),
            "user",
            json!({"text": long}),
        )
        .unwrap();
        assert_eq!(sessions.list_rows().len(), 4);
        sessions.save_rows(std::time::Duration::ZERO);
        let path = home.path().join("runs").join(&ids[0]).join(log::FILE_NAME);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(
            &mut f,
            b"not json
",
        )
        .unwrap();
        drop(f);
        assert!(sessions.row(&ids[0]).is_none(), "a broken line, no row");
        std::fs::remove_dir_all(home.path().join("runs").join(&ids[1])).unwrap();
        let loaded = rowcache::load(&home.path().join("runs"));
        assert!(!loaded.contains_key(&ids[1]), "its folder is gone");
        let kept = serde_json::to_string(&loaded[&talker]).unwrap();
        assert!(kept.contains(&"x".repeat(61)), "{kept}");
        assert!(
            !kept.contains(&"x".repeat(62)),
            "only the title's characters"
        );
        let title = format!("{}…", "x".repeat(60));
        assert_eq!(sessions.row(&talker).unwrap()["title"], title);
        assert!(sessions.row(&ids[2]).is_some());
    }

    /// A crash does not disarm the plan gate: a plan reading is written the
    /// moment it moves, not at shutdown, so a process killed right after
    /// it still knows the window at boot.
    #[test]
    fn a_killed_process_still_knows_the_plan_windows_it_last_saw() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let later = omnix::providers::limits::now_secs() + 3600;
        sessions.note_plan("claude_code", "five_hour", 85.0, Some(later));
        // No save_rows, no shutdown: the old process is simply gone.
        let reborn = Sessions::new(home.path().to_path_buf());
        let now = omnix::providers::limits::now_secs();
        let peak = reborn
            .plan_peak(now, &["claude_code".to_string()])
            .expect("seeded");
        assert_eq!(
            (peak.0.as_str(), peak.1.as_str()),
            ("claude_code", "five_hour")
        );
        assert!((peak.2 - 85.0).abs() < 1e-9, "{peak:?}");
        assert!(reborn.plan_peak(now, &["codex".to_string()]).is_none());
    }

    /// A rename landing under every one of a row's tries (each writes the
    /// title and forgets the row, its own broadcast still to come): the row
    /// answers with the title as it is after the last of them, never one a
    /// try read before it.
    #[test]
    fn a_storm_of_renames_never_answers_an_old_title() {
        fn storm(sessions: &Sessions, id: &str, n: usize) {
            let (renamer, id) = (sessions.clone(), id.to_string());
            *sessions.0.refreshed.lock().unwrap() = Some(Box::new(move || {
                if n > 0 {
                    storm(&renamer, &id, n - 1);
                }
                let dir = renamer.0.home.join("runs").join(&id);
                std::fs::write(dir.join(TITLE_FILE), format!("renamed {n}")).unwrap();
                renamer.forget_row(&id);
            }));
        }
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 1, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        storm(&sessions, &ids[0], ENTRY_TRIES + 2);
        let title = sessions.row(&ids[0]).unwrap()["title"].clone();
        let dir = home.path().join("runs").join(&ids[0]);
        let now = std::fs::read_to_string(dir.join(TITLE_FILE)).unwrap();
        assert_eq!(title, now.as_str(), "every try was overtaken");
        // One rename per try, counting down from the storm's start.
        let last = ENTRY_TRIES + 2 - (ENTRY_TRIES - 1);
        assert_eq!(now, format!("renamed {last}"), "every try overtaken");
    }

    /// The last try's newer entry, put back by a rename's own `notify`, is
    /// not answered once the log grew past it: the row counts what was
    /// appended after it.
    #[test]
    fn the_last_tries_newer_entry_is_checked_against_the_log() {
        fn storm(sessions: &Sessions, id: &str, n: usize) {
            let (renamer, id) = (sessions.clone(), id.to_string());
            *sessions.0.refreshed.lock().unwrap() = Some(Box::new(move || {
                let dir = renamer.0.home.join("runs").join(&id);
                if n > 1 {
                    storm(&renamer, &id, n - 1);
                    std::fs::write(dir.join(TITLE_FILE), format!("renamed {n}")).unwrap();
                    renamer.forget_row(&id);
                } else {
                    renamer.rename(&id, "last").unwrap();
                    log::append_item(&dir, "turn.done", json!({"stop": {}, "ts": "t9"})).unwrap();
                }
            }));
        }
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 1, home.path());
        let sessions = Sessions::new(home.path().to_path_buf());
        storm(&sessions, &ids[0], ENTRY_TRIES);
        let row = sessions.row(&ids[0]).unwrap();
        assert_eq!(row["title"], "last");
        assert_eq!(row["turns"], 4, "the turn appended after the newer entry");
    }

    /// A log changed under the index (here rewritten shorter) is read
    /// again, never served from the stale line.
    #[test]
    fn a_stale_index_line_is_rebuilt() {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture(home.path(), 2, home.path());
        Sessions::new(home.path().to_path_buf()).list_rows();
        let dir = home.path().join("runs").join(&ids[0]);
        let header = log::header(&ids[0], "default", "", "pending", "t0");
        std::fs::write(
            dir.join(log::FILE_NAME),
            format!(
                "{header}
"
            ),
        )
        .unwrap();
        let restarted = Sessions::new(home.path().to_path_buf());
        let rows = restarted.list_rows();
        assert_eq!(reads(&restarted).0, 1);
        assert_eq!(rows[0]["turns"], 0);
        assert_eq!(rows[1]["turns"], 3);
    }
}

#[cfg(test)]
mod resume_warn_tests {
    use super::*;

    #[test]
    fn zero_minutes_a_small_transcript_or_a_running_row_reads_null() {
        let at = |mins, provider, ended: Option<&str>, input, cache| {
            warn_at(mins, 50_000, provider, ended, input, cache)
        };
        assert_eq!(
            at(60, Some("claude_code"), Some("1000"), 10, 80_000),
            Some(4600)
        );
        assert_eq!(at(0, Some("claude_code"), Some("1000"), 10, 80_000), None);
        assert_eq!(at(60, Some("claude_code"), Some("1000"), 10, 100), None);
        // A running or awaiting row has no `ended_at`.
        assert_eq!(at(60, Some("claude_code"), None, 10, 80_000), None);
        assert_eq!(at(60, Some("local"), Some("1000"), 80_000, 0), None);
    }

    #[test]
    fn codex_counts_its_input_alone_since_the_cache_is_inside_it() {
        let at = |input, cache| warn_at(60, 50_000, Some("codex"), Some("1000"), input, cache);
        assert_eq!(at(10, 80_000), None);
        assert_eq!(at(60_000, 59_000), Some(4600));
    }

    #[test]
    fn an_awaiting_row_reads_null() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = sessions
            .create_session("default", Some("/w"), &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        for (kind, data) in [
            ("route", json!({"provider": "claude_code", "model": "m"})),
            (
                "usage",
                json!({"input": 10, "output": 5, "cache_read": 80_000}),
            ),
            (
                "turn.done",
                json!({"stop": {"type": "end_turn"}, "ts": "1000"}),
            ),
        ] {
            log::append_item(&dir, kind, data).unwrap();
        }
        sessions.forget_row(&id);
        assert_eq!(sessions.row(&id).unwrap()["resume_warn_at"], 4600);
        log::append_item(&dir, "approval.needed", json!({"tool_call_id": "c1"})).unwrap();
        sessions.forget_row(&id);
        let row = sessions.row(&id).unwrap();
        assert_eq!(row["awaiting"], true, "{row}");
        assert!(row["resume_warn_at"].is_null(), "{row}");
    }
}

//! Child processes Omnix starts and must be able to end: a subscription
//! transport's CLI run (`providers::claude_code`, `providers::codex`) and a
//! terminal's shell (`apps/omnix`'s `terminal`). One way to kill a whole
//! tree, and one record of every CLI run in flight, keyed or not, so
//! `Provider::forget_session` can end a deleted session's run and
//! `Provider::shutdown` can end them all on the way out. A turn's
//! Stop flag ends a CLI run mid way: `claude_code` and `codex` pass it
//! (`providers::cancel_flag`) to [`LiveRuns::start`], whose watcher kills
//! the tree ([`Tree::spawn_cli`]) the moment the flag is set (a whole CLI run is one step of the
//! loop, so the loop's own check between steps would only see it once the
//! CLI had finished on its own). The same watcher runs the silence watchdog of
//! a table made [`LiveRuns::with_stall`] (`omnix serve`'s).
//!
//! This is the one module for process groups and tree kills: the hooks
//! runner and `apps/omnix`'s `account` login probe spawn through
//! [`own_group`] and kill through [`kill_tree`], and the terminal kills
//! through [`kill_tree`] too (its shell leads its own session through the
//! pty's `setsid`, so it needs no [`own_group`]). The delegated calls a
//! killed CLI leaves open are a stream shape, not a process concern, and
//! stay with the providers (`providers::open_calls`).

use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The one way Omnix builds a child process: a `Command` for `program`
/// that never opens a console window. On Windows, when this process has no
/// console window of its own (the desktop app, or `omnix serve` the app
/// started), it sets `CREATE_NO_WINDOW`, so a console program gets a hidden
/// console instead of a fresh visible one, and every console grandchild it
/// starts inherits that hidden console. A process run from a console (the
/// terminal client, `omnix serve` or `omnix setup` typed in a terminal)
/// sets nothing, so its child shares that console: a Ctrl+C
/// there reaches it, and closing the window ends it. `creation_flags`
/// replaces the flags rather than adding to them, so a caller that sets
/// its own ors in [`window_flags`] ([`Tree::spawn`] does). Nothing on
/// other platforms. Every spawn in `crates/omnix`, `apps/omnix` and
/// `apps/omnix-desktop` goes through here; each crate's guard test
/// ([`raw_commands`]) fails on any other.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(window_flags());
    }
    #[cfg(not(windows))]
    let _ = &mut cmd;
    cmd
}

/// The creation flags [`command`] sets: `CREATE_NO_WINDOW` when this
/// process has no console window, none when it has one.
#[cfg(windows)]
pub fn window_flags() -> u32 {
    window_flags_with(|| {
        // SAFETY: no arguments; returns null when there is no console window.
        !unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null()
    })
}

/// [`window_flags`] with the console check passed in, so a test can fake it.
#[cfg(windows)]
fn window_flags_with(has_console_window: impl FnOnce() -> bool) -> u32 {
    if has_console_window() {
        0
    } else {
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
    }
}

/// Every `file:line` under `src` (a crate's source folder) that builds a
/// process without [`command`]: a `std` or `tokio` `Command` built with
/// its own `new`, with any whitespace around the path separator and before
/// the parenthesis (a call split over lines included), and the same call
/// through every alias of `Command` the file declares with `as`. Each crate's guard test reads its own sources through
/// this and expects none, the library one (this file's constructor). Text
/// only: a call through a function that returns a `Command` built
/// elsewhere passes.
#[doc(hidden)]
pub fn raw_commands(src: &std::path::Path) -> Vec<String> {
    let alias = regex::Regex::new(r"\bCommand\s+as\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    let mut found = Vec::new();
    let mut dirs = vec![src.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let name = path.strip_prefix(src).unwrap_or(&path).display();
                let names = std::iter::once("Command".to_string())
                    .chain(alias.captures_iter(&text).map(|c| c[1].to_string()));
                for n in names {
                    let call = regex::Regex::new(&format!(r"\b{n}\s*::\s*new\s*\(")).unwrap();
                    for m in call.find_iter(&text) {
                        let line = text[..m.start()].matches('\n').count() + 1;
                        found.push(format!("{name}:{line}").replace('\\', "/"));
                    }
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Makes the spawned process its own process group leader on Unix, so
/// `kill_tree` on its pid reaches every descendant (a Bash tool's test run,
/// a dev server) that did not move itself to another group. Windows needs
/// nothing: `taskkill /T` walks the tree by parent pid. The group also
/// leaves the terminal's foreground group, so a Ctrl+C there no longer
/// reaches it: whoever spawns one kills it on the way out
/// (`LiveRuns::kill_all` through `Provider::shutdown`).
pub fn own_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Kills `pid` and everything it started: `taskkill /T /F` on Windows, a
/// SIGKILL to the process group `pid` leads on Unix (`own_group`, or a
/// `setsid` session leader). Best effort: a process already gone is fine.
/// The Unix side runs the shell's own `kill` builtin, which a slim image
/// has even with no `kill` binary (the `libc` this crate takes on Unix is
/// for [`Tree`]'s `killpg` and a job's death signal);
/// the cost is one `sh` spawn per kill. Dash's builtin refuses `--` and
/// `-s KILL` before a negative pid, while `-9` works in dash and bash alike.
pub fn kill_tree(pid: u32) {
    // Pid 0 or one past `i32` would turn the negative group into `-0` (the
    // caller's own group) or wrap to `-1` (every process it may signal).
    if pid == 0 || i32::try_from(pid).is_err() {
        return;
    }
    let pid = pid.to_string();
    #[cfg(windows)]
    let _ = command("taskkill")
        .args(["/PID", pid.as_str(), "/T", "/F"])
        .output();
    #[cfg(not(windows))]
    let _ = command("sh")
        .args(["-c", "kill -9 \"-$1\"", "sh", pid.as_str()])
        .output();
}

/// Every CLI run in flight, and the session keys forgotten for good. Every
/// check and change is made under one lock, so a forget can never slip
/// between a run's check and its spawn, or between its exit and the resume
/// id it keeps. Every kill is sent under that lock too, and a pid leaves
/// the table before it is reaped ([`LiveRuns::reap`]), so a kill never
/// reaches a pid Unix may have handed to another process. A run with no key
/// (`omnix bench`, `omnix setup`'s probe, `compact::own_summarize`, every
/// `Request` built with `..Default::default()`) is tracked the same, so
/// `kill_all` reaches it. `forgotten` only grows, one short id per deleted
/// session for the life of the process, which is left unbounded on purpose.
#[derive(Default)]
pub struct LiveRuns {
    table: Arc<Mutex<Live>>,
    stall: Option<Stall>,
}

/// The silence watchdog on CLI runs: a run whose
/// stdout gave no line for `warn` calls `on_stall` once with its key and
/// the silent seconds, again only after a line re-arms it; with `kill`, a
/// run silent that long is killed as a stop would kill it, and
/// [`Run::stalled`] says so. While `paused` says a keyed run's session
/// waits on a decision its CLI asked for (a bridge park), the clock stands
/// still: each pass counts as a line, so it starts from zero when the park
/// clears.
#[derive(Clone)]
pub struct Stall {
    pub warn: Duration,
    pub kill: Option<Duration>,
    pub on_stall: OnStall,
    pub paused: Option<Paused>,
}

/// Whether the run keyed by this session id is waiting on purpose.
pub type Paused = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// What a [`Stall`] calls on a run's first crossing of `warn`: the run's
/// key (`Request::cache_key`, a server session's id) and its silent
/// seconds.
pub type OnStall = Arc<dyn Fn(Option<&str>, u64) + Send + Sync>;

#[derive(Default)]
struct Live {
    next: u64,
    runs: HashMap<u64, Spawned>,
    forgotten: HashSet<String>,
    /// Set by `kill_all`: the process is exiting and no run may start.
    closed: bool,
}

struct Spawned {
    key: Option<String>,
    tree: Tree,
    killed: Arc<AtomicBool>,
}

/// One tracked CLI run, handed out by [`LiveRuns::start`] and given back to
/// [`LiveRuns::finish`]. Dropping it ends its stop watcher, and waits
/// out an `on_stall` call in progress, so no warning lands after the run.
pub struct Run {
    id: u64,
    key: Option<String>,
    /// Set as the run is dropped; the watcher holds the lock across its
    /// check of it and its `on_stall` call, so the two never overlap.
    done: Arc<Mutex<bool>>,
    killed: Arc<AtomicBool>,
    started: Instant,
    /// When the CLI last wrote a line, in milliseconds since `started`.
    last_output: Arc<AtomicU64>,
    /// Set once, by the watchdog's kill, to the silent seconds it saw.
    stalled: Arc<OnceLock<u64>>,
}

/// Why [`LiveRuns::start`] refused a run. Its text is the reason the
/// transport's turn fails with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The run's session was deleted since the turn began.
    Forgotten,
    /// `kill_all` ran: the process is exiting and no run may start.
    ShuttingDown,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Forgotten => "the session was deleted while its turn ran",
            Refused::ShuttingDown => "omnix is shutting down",
        })
    }
}

impl Run {
    /// Marks output: the CLI wrote a line, so its silence starts again.
    /// Both transports' readers call it on every stdout line.
    pub fn touch(&self) {
        let ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_output.store(ms, Ordering::Relaxed);
    }

    /// The seconds of silence after which the watchdog killed the run, or
    /// `None` when it did not; such a run reads [`Run::killed`] too.
    pub fn stalled(&self) -> Option<u64> {
        self.stalled.get().copied()
    }

    /// Whether Omnix killed the CLI (a stop flag, a forget, a shutdown or
    /// the silence watchdog, [`Run::stalled`]) rather than the CLI ending on
    /// its own: the transport then closes the run's open calls as
    /// aborted (`providers::close_reason`).
    pub fn killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        *self.done.lock().unwrap_or_else(|p| p.into_inner()) = true;
    }
}

fn lock(table: &Mutex<Live>) -> std::sync::MutexGuard<'_, Live> {
    table.lock().unwrap_or_else(|p| p.into_inner())
}

impl LiveRuns {
    /// A table whose runs the silence watchdog watches.
    pub fn with_stall(stall: Stall) -> LiveRuns {
        LiveRuns {
            table: Arc::default(),
            stall: Some(stall),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Live> {
        lock(&self.table)
    }

    pub fn is_forgotten(&self, key: &str) -> bool {
        self.lock().forgotten.contains(key)
    }

    /// Records a just spawned CLI, its tree from [`Tree::spawn_cli`].
    /// Refused when the process is shutting
    /// down or the run's session was forgotten since it began, each with its
    /// own [`Refused`] reason: the CLI is killed here and the run must stop.
    /// With a `stop` flag, a watcher thread kills the CLI's tree the moment
    /// the flag is set, until the `Run` is dropped or [`LiveRuns::reap`] has
    /// taken the pid out of the table. On Windows the kill ends the tree's
    /// Job Object in one call, the CLI and its children together: a kill
    /// that ends the children first (`taskkill /T`) leaves the CLI a moment,
    /// seconds under load, to read a child's death as the end of a command
    /// and finish its turn. `claude_code` and `codex` pass the
    /// turn's Stop flag (`providers::cancel_flag`), so a Stop or the usage
    /// guard's trip cuts their CLI mid run. A table made
    /// [`LiveRuns::with_stall`]
    /// runs the same watcher for every run, flag or not: the first time a
    /// run has been silent for `warn` (no [`Run::touch`]) it calls
    /// `on_stall` once, and a later line re-arms it; silent for `kill`, the
    /// run is taken out and killed under the lock, as a stop would.
    pub fn start(
        &self,
        key: Option<&str>,
        tree: Tree,
        stop: Option<Arc<AtomicBool>>,
    ) -> Result<Run, Refused> {
        let killed = Arc::new(AtomicBool::new(false));
        let id = {
            let mut live = self.lock();
            let refused = if live.closed {
                Some(Refused::ShuttingDown)
            } else if key.is_some_and(|k| live.forgotten.contains(k)) {
                Some(Refused::Forgotten)
            } else {
                None
            };
            if let Some(refused) = refused {
                drop(live);
                tree.kill();
                return Err(refused);
            }
            live.next += 1;
            let id = live.next;
            live.runs.insert(
                id,
                Spawned {
                    key: key.map(str::to_string),
                    tree,
                    killed: killed.clone(),
                },
            );
            id
        };
        let done = Arc::new(Mutex::new(false));
        let started = Instant::now();
        let last_output = Arc::new(AtomicU64::new(0));
        let stalled = Arc::new(OnceLock::new());
        if stop.is_some() || self.stall.is_some() {
            let (table, done, stall) = (self.table.clone(), done.clone(), self.stall.clone());
            let (last_output, stalled) = (last_output.clone(), stalled.clone());
            let key = key.map(str::to_string);
            std::thread::spawn(move || {
                let mut warned = false;
                loop {
                    // Held to the end of this pass: the run's drop waits
                    // for a warning being written, so none follows it.
                    let done = done.lock().unwrap_or_else(|p| p.into_inner());
                    if *done {
                        return;
                    }
                    if stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)) {
                        // Only while the pid is still in the table, so
                        // never after `reap` took it out.
                        let mut live = lock(&table);
                        let run = live.runs.remove(&id);
                        kill(run);
                        return;
                    }
                    if let Some(stall) = &stall {
                        // A bridge park is a wait on the user: each pass
                        // counts as a line, so silence starts at its end.
                        if let (Some(key), Some(paused)) = (&key, &stall.paused)
                            && paused(key)
                        {
                            let ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            last_output.store(ms, Ordering::Relaxed);
                        }
                        let last = Duration::from_millis(last_output.load(Ordering::Relaxed));
                        let silent = started.elapsed().saturating_sub(last);
                        if silent < stall.warn {
                            warned = false;
                        } else if !warned {
                            warned = true;
                            (stall.on_stall)(key.as_deref(), silent.as_secs());
                        }
                        if stall.kill.is_some_and(|kill_at| silent >= kill_at) {
                            let mut live = lock(&table);
                            if let Some(run) = live.runs.remove(&id) {
                                let _ = stalled.set(silent.as_secs());
                                kill(Some(run));
                            }
                            return;
                        }
                    }
                    drop(done);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
        Ok(Run {
            id,
            key: key.map(str::to_string),
            done,
            killed,
            started,
            last_output,
            stalled,
        })
    }

    /// Waits for the CLI to exit, once its stdout closed. The pid leaves the
    /// table under the lock in the same step that reaps it, polling with
    /// `try_wait` so a `forget` or `kill_all` still reaches a CLI that
    /// closed its stdout and lingers. A run a kill already took out was
    /// signalled under the lock before it left, so a blocking wait is safe.
    pub fn reap(&self, run: &Run, child: &mut Child) -> std::io::Result<ExitStatus> {
        loop {
            {
                let mut live = self.lock();
                if !live.runs.contains_key(&run.id) {
                    drop(live);
                    return child.wait();
                }
                if let Some(status) = child.try_wait()? {
                    live.runs.remove(&run.id);
                    return Ok(status);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Takes an exited CLI back. Unless its session was forgotten, runs
    /// `keep` (remembering the resume id) under the lock and returns true.
    pub fn finish(&self, run: Run, keep: impl FnOnce()) -> bool {
        let mut live = self.lock();
        live.runs.remove(&run.id);
        if run
            .key
            .as_deref()
            .is_some_and(|k| live.forgotten.contains(k))
        {
            return false;
        }
        keep();
        true
    }

    /// Forgets `key` for good and kills its running CLIs, if any.
    pub fn forget(&self, key: &str) {
        let mut live = self.lock();
        live.forgotten.insert(key.to_string());
        kill(take_runs(&mut live, |run| run.key.as_deref() == Some(key)));
    }

    /// Kills every CLI in flight, keyed or not, and refuses any later
    /// start: the process is shutting down (`omnix serve`'s, `omnix run`'s
    /// or `omnix bench`'s Ctrl+C).
    pub fn kill_all(&self) {
        let mut live = self.lock();
        live.closed = true;
        kill(take_runs(&mut live, |_| true));
    }
}

fn take_runs(live: &mut Live, pick: impl Fn(&Spawned) -> bool) -> Vec<Spawned> {
    let ids: Vec<u64> = live
        .runs
        .iter()
        .filter(|(_, run)| pick(run))
        .map(|(id, _)| *id)
        .collect();
    ids.into_iter()
        .filter_map(|id| live.runs.remove(&id))
        .collect()
}

/// Called under the lock: a kill sent after the lock dropped could land
/// once `reap` had taken the pid out and reaped it.
fn kill(doomed: impl IntoIterator<Item = Spawned>) {
    for run in doomed {
        run.killed.store(true, Ordering::SeqCst);
        run.tree.kill();
    }
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether an environment variable is a secret no child of Omnix inherits
/// (`docs/omnix.md` 4.5): any `*_API_KEY` (the
/// providers' `OMNIX_*_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
/// `OPENROUTER_API_KEY` among them), `*_TOKEN`, `*_SECRET`, `*_PASSWORD`,
/// `*_PASSWD`, `*_PRIVATE_KEY` or `AWS_SECRET_ACCESS_KEY`, in any letter
/// case since a name may be written either way.
pub fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n == "AWS_SECRET_ACCESS_KEY"
        || [
            "_API_KEY",
            "_TOKEN",
            "_SECRET",
            "_PASSWORD",
            "_PASSWD",
            "_PRIVATE_KEY",
        ]
        .iter()
        .any(|end| n.ends_with(end))
}

/// `[tools] env_allow`, set once at boot (`omnix serve`, `omnix run`) so a
/// command and a hook child read the same list without either caller
/// threading the config through.
static ENV_ALLOW: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

pub fn set_env_allow(names: Vec<String>) {
    *ENV_ALLOW.write().unwrap_or_else(|p| p.into_inner()) = names;
}

pub fn env_allow() -> Vec<String> {
    ENV_ALLOW.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Takes every secret ([`is_secret_name`]) out of the environment `cmd`
/// inherits, except a name [`env_allow`] lists, and returns the names
/// removed, sorted: the one place a `run_command` child and a hook child
/// get their environment from.
pub fn scrub_env(cmd: &mut Command) -> Vec<String> {
    let allow = env_allow();
    let mut removed: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| is_secret_name(name) && !allow.iter().any(|a| same_name(a, name)))
        .collect();
    removed.sort();
    removed.dedup();
    for name in &removed {
        cmd.env_remove(name);
    }
    removed
}

/// What replaces a secret value in command output.
pub const MASK: &str = "[masked]";

/// The shortest secret value masked; a shorter one is left as printed,
/// since it would match ordinary words and blank out real output.
pub const MASK_MIN: usize = 8;

/// `text` with every occurrence of every secret in `secrets` replaced by
/// [`MASK`]. Pure: overlapping and nested occurrences merge into one mask
/// (so no tail of a longer secret survives a shorter one's match), and a
/// secret under [`MASK_MIN`] bytes (bytes, not characters: four accented
/// letters are eight) is ignored.
pub fn mask_secrets(text: &[u8], secrets: &[String]) -> Vec<u8> {
    let mut masker = Masker::new(secrets);
    let mut out = masker.feed(text);
    out.extend(masker.finish());
    out
}

/// Every string value inside `value` masked as [`mask_secrets`] does; an
/// object's keys and the numbers are left as they are.
pub fn mask_json(value: &mut serde_json::Value, secrets: &[String]) {
    use serde_json::Value;
    match value {
        Value::String(text) => {
            *text = String::from_utf8_lossy(&mask_secrets(text.as_bytes(), secrets)).into_owned();
        }
        Value::Array(items) => items.iter_mut().for_each(|v| mask_json(v, secrets)),
        Value::Object(map) => map.values_mut().for_each(|v| mask_json(v, secrets)),
        _ => {}
    }
}

/// [`mask_secrets`] over a stream that arrives in pieces: a secret split
/// across two reads is still found, because [`Masker::feed`] holds back the
/// tail of a piece while that tail could still begin a secret, and with it
/// any hit at or after the earliest such start. However the stream is cut
/// into reads, the text out is what [`mask_secrets`] gives the whole.
pub struct Masker {
    secrets: Vec<Vec<u8>>,
    longest: usize,
    carry: Vec<u8>,
    /// How many leading bytes of `carry` are already out, as text or as
    /// part of a mask a later overlapping hit extends.
    open: usize,
}

impl Masker {
    pub fn new(secrets: &[String]) -> Masker {
        let mut secrets: Vec<Vec<u8>> = secrets
            .iter()
            .filter(|s| s.len() >= MASK_MIN)
            .map(|s| s.as_bytes().to_vec())
            .collect();
        secrets.sort();
        secrets.dedup();
        Masker {
            longest: secrets.iter().map(Vec::len).max().unwrap_or(0),
            secrets,
            carry: Vec::new(),
            open: 0,
        }
    }

    /// The masked text of `bytes` so far. A complete secret is masked at
    /// once, however long the run of hits that overlap it grows; only the
    /// tail that could still begin a secret waits for the next piece or
    /// [`Masker::finish`], so at most `longest secret - 1` bytes are carried.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return bytes.to_vec();
        }
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(bytes);
        let hold_from = buf.len() - self.held(&buf);
        // A hit that starts at or after the earliest incomplete match is
        // not sent, nor is anything before it from that start on: the
        // longer secret may yet swallow it, head and all.
        let hits: Vec<(usize, usize)> = self
            .hits(&buf)
            .into_iter()
            .filter(|&(start, _)| start < hold_from)
            .collect();
        let (mut out, mut pos) = Self::walk(&buf, &hits, self.open);
        if hold_from > pos {
            out.extend_from_slice(&buf[pos..hold_from]);
            pos = hold_from;
        }
        // What a later hit could still overlap: the last `longest - 1`
        // bytes, of which the first `pos - start` are already out.
        let start = buf.len().saturating_sub(self.longest - 1).min(pos);
        self.open = pos - start;
        self.carry = buf[start..].to_vec();
        out
    }

    /// What [`Masker::feed`] was still holding, masked.
    pub fn finish(&mut self) -> Vec<u8> {
        let buf = std::mem::take(&mut self.carry);
        let hits = self.hits(&buf);
        let (mut out, pos) = Self::walk(&buf, &hits, self.open);
        out.extend_from_slice(&buf[pos..]);
        self.open = 0;
        out
    }

    /// The output for `buf` up to the end of its last hit, and that end.
    /// The first `open` bytes are already out.
    fn walk(buf: &[u8], hits: &[(usize, usize)], open: usize) -> (Vec<u8>, usize) {
        let mut out = Vec::with_capacity(buf.len());
        let mut pos = open;
        for &(s, e) in hits {
            if e <= pos {
                continue;
            }
            if s >= pos {
                out.extend_from_slice(&buf[pos..s]);
                out.extend_from_slice(MASK.as_bytes());
            }
            pos = e;
        }
        (out, pos)
    }

    /// The merged `[start, end)` spans of every secret occurrence in `buf`.
    fn hits(&self, buf: &[u8]) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        for secret in &self.secrets {
            let (first, n) = (secret[0], secret.len());
            let mut at = 0;
            while at + n <= buf.len() {
                let Some(i) = buf[at..=buf.len() - n].iter().position(|&b| b == first) else {
                    break;
                };
                if buf[at + i..at + i + n] == secret[..] {
                    spans.push((at + i, at + i + n));
                }
                at += i + 1;
            }
        }
        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in spans {
            match merged.last_mut() {
                Some(last) if s < last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        merged
    }

    /// The longest suffix of `buf` that is a proper prefix of a secret.
    fn held(&self, buf: &[u8]) -> usize {
        self.secrets
            .iter()
            .filter_map(|s| (1..s.len()).rev().find(|&k| buf.ends_with(&s[..k])))
            .max()
            .unwrap_or(0)
    }
}

/// Where the app's secret values come from, asked on every command so a
/// key stored or a token pasted while the server runs is masked at once.
pub type SecretSource = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

static SECRET_SOURCE: std::sync::RwLock<Option<SecretSource>> = std::sync::RwLock::new(None);

/// Provider keys from the secret store and `[providers.*.env]` values live
/// in the app, which hands them over through `source`; they never leave
/// this process.
pub fn set_secret_source(source: SecretSource) {
    *SECRET_SOURCE.write().unwrap_or_else(|p| p.into_inner()) = Some(source);
}

/// Held by a test that sets a secret source or a secret-named variable the
/// masking of another test's command would otherwise see.
#[cfg(test)]
pub(crate) static TEST_SECRETS: Mutex<()> = Mutex::new(());

/// Every value a command's output must not carry: [`set_secret_source`]'s
/// list and the value of each environment variable [`is_secret_name`]
/// names, whether [`scrub_env`] removed it or `env_allow` let it through
/// (allowing a child to read a secret is not allowing the model to).
pub fn secret_values() -> Vec<String> {
    let source = SECRET_SOURCE
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut values = source.map(|f| f()).unwrap_or_default();
    values.extend(
        std::env::vars()
            .filter(|(name, _)| is_secret_name(name))
            .map(|(_, value)| value),
    );
    values
}

/// Whether two environment names are one: in any letter case on Windows,
/// which reads them that way, exactly elsewhere.
fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The sessions already told which secrets their children lose, so the
/// notice is logged once per session, commands and hooks together, for
/// the life of the process.
static NOTICED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// The `error {message, notice: true}` data telling `session` which names
/// [`scrub_env`] removed, or `None` when nothing was removed or the
/// session was already told.
pub fn scrub_notice(session: Option<&str>, removed: &[String]) -> Option<serde_json::Value> {
    if removed.is_empty() || !hold(&NOTICED).insert(session.unwrap_or_default().to_string()) {
        return None;
    }
    Some(serde_json::json!({
        "message": format!(
            "Commands and hooks run without these secrets from the environment: {}. List a name under [tools] env_allow to pass it through.",
            removed.join(", ")
        ),
        "notice": true,
    }))
}

/// Where a notice goes when its caller holds no sink of its own (a hook
/// child): `(session id, data)`, logged as an `error` item. `omnix serve`
/// sets it at boot.
pub type NoticeSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

static NOTICE_SINK: std::sync::RwLock<Option<NoticeSink>> = std::sync::RwLock::new(None);

pub fn set_notice_sink(sink: NoticeSink) {
    *NOTICE_SINK.write().unwrap_or_else(|p| p.into_inner()) = Some(sink);
}

/// Hands `data` to the sink [`set_notice_sink`] set, if any.
pub fn send_notice(session: &str, data: serde_json::Value) {
    let sink = NOTICE_SINK
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(sink) = sink {
        sink(session, data);
    }
}

/// `[tools] job_timeout_secs`: how long a background job may run, 1800 s
/// (Claude Code's background shell) unless boot set another.
static JOB_TIMEOUT_SECS: AtomicU64 = AtomicU64::new(1800);

pub fn set_job_timeout(secs: u64) {
    JOB_TIMEOUT_SECS.store(secs, Ordering::Relaxed);
}

pub fn job_timeout() -> Duration {
    Duration::from_secs(JOB_TIMEOUT_SECS.load(Ordering::Relaxed))
}

/// A spawned process and everything it starts, killed as one: a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
/// on Windows, so a grandchild whose parent already exited dies too, and
/// the job's last handle closing (this process exiting, crash included)
/// kills whatever is left; a process group and `killpg` on Unix. A process
/// that moved itself out (`setsid`, a job breakaway) is out of reach. On
/// Windows the child starts suspended and runs only once it is in the job,
/// so it cannot start a grandchild outside it.
pub struct Tree {
    pid: u32,
    #[cfg(windows)]
    job: Option<Arc<job::Job>>,
    /// A background job's [`Guard`] (Unix, [`Tree::spawn_job`]).
    #[cfg(unix)]
    guard: Mutex<Option<Guard>>,
}

/// What kills a background job's process group when this process dies
/// without ending the job (a crash, a SIGKILL), on every Unix: a `sh` in a group of its own, reading a pipe whose write end
/// only this process holds (`std` opens it close on exec, so no child
/// inherits it). A clean end ([`Guard::release`]) writes it a line and it
/// exits killing nothing; the pipe closing with no line, which is this
/// process gone however it ended, makes it SIGKILL the job's group, every
/// descendant that stayed in it included. Linux also arms
/// `PR_SET_PDEATHSIG` on the job's leader.
#[cfg(unix)]
struct Guard {
    stdin: std::process::ChildStdin,
    child: Child,
}

#[cfg(unix)]
impl Guard {
    /// A guard for the group `pgid` leads; `None` when `sh` would not
    /// start, and the job then runs with no guard.
    fn start(pgid: u32) -> Option<Guard> {
        let pgid = i32::try_from(pgid).ok().filter(|p| *p > 0)?;
        let mut cmd = command("sh");
        // Dash's `kill` builtin takes `-9` before a negative pid, not `--`
        // or `-s KILL` (`kill_tree`).
        cmd.args(["-c", &format!("read -r line || kill -9 -{pgid}")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        own_group(&mut cmd);
        let mut child = cmd.spawn().ok()?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        Some(Guard { stdin, child })
    }

    /// Ends the guard without its kill: the job ended, or was killed, here.
    fn release(mut self) {
        use std::io::Write;
        let _ = self.stdin.write_all(b"\n");
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

impl Tree {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<(Child, Tree)> {
        Tree::spawn_in(cmd, true)
    }

    /// [`Tree::spawn`] for a vendor CLI run ([`LiveRuns`]): a kill still
    /// ends the whole tree at once, but on Windows dropping the tree kills
    /// nothing, so a process the CLI left running when it exited on its
    /// own is left alone, as on Unix.
    pub fn spawn_cli(cmd: &mut Command) -> std::io::Result<(Child, Tree)> {
        Tree::spawn_in(cmd, false)
    }

    fn spawn_in(cmd: &mut Command, kill_on_close: bool) -> std::io::Result<(Child, Tree)> {
        own_group(cmd);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Replaces `command`'s flags, so its own is kept here.
            cmd.creation_flags(job::CREATE_SUSPENDED | window_flags());
        }
        #[cfg(not(windows))]
        let _ = kill_on_close;
        let mut child = cmd.spawn()?;
        let tree = Tree {
            pid: child.id(),
            #[cfg(windows)]
            job: job::Job::new(kill_on_close)
                .filter(|job| job.assign(&child))
                .map(Arc::new),
            #[cfg(unix)]
            guard: Mutex::new(None),
        };
        #[cfg(windows)]
        if let Err(e) = job::resume(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        #[cfg(not(windows))]
        let _ = &mut child;
        Ok((child, tree))
    }

    /// [`Tree::spawn`] for a background job, which must die with this
    /// process however it ends, everything it started included. Windows:
    /// the Job Object already kills it when the last handle closes. Every
    /// Unix: the job leads its own process group and a [`Guard`] kills that
    /// group once this process is gone (proven on Linux by
    /// `a_crashed_parent_leaves_no_job_descendant`, the same `sh` and
    /// `kill` on macOS and the BSDs unrun here). Linux: the leader also
    /// gets `PR_SET_PDEATHSIG` `SIGKILL`, and is spawned from one thread
    /// that lives as long as the process, since the signal follows the
    /// death of the spawning thread, not of the process, and a tool call's
    /// thread ends as the call returns. A process that moved itself out of
    /// the group (`setsid`) is out of reach.
    pub fn spawn_job(cmd: &mut Command) -> std::io::Result<(Child, Tree)> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            own_group(cmd);
            let parent = std::process::id();
            // SAFETY: only async signal safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // The parent died before the signal was armed.
                    if u32::try_from(libc::getppid()).ok() != Some(parent) {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
            let child = spawn_on_keeper(std::mem::replace(cmd, command("")))?;
            let tree = Tree {
                pid: child.id(),
                guard: Mutex::new(Guard::start(child.id())),
            };
            Ok((child, tree))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (child, tree) = Tree::spawn(cmd)?;
            #[cfg(unix)]
            {
                *hold(&tree.guard) = Guard::start(child.id());
            }
            Ok((child, tree))
        }
    }

    /// A command under a restricted token (`tools::sandbox::windows`):
    /// started suspended, put in a fresh Job Object, which a confined
    /// command must have (no job, no run), recorded as a confined job
    /// ([`in_confined_job`]), then resumed.
    #[cfg(windows)]
    pub fn spawn_restricted(
        cmd: &Command,
        spawn: &crate::tools::sandbox::windows::Spawn,
    ) -> std::io::Result<(Proc, Tree, [std::fs::File; 2])> {
        let mut started = crate::tools::sandbox::windows::start(cmd, spawn)?;
        let job = job::Job::new(true)
            .filter(|job| job.assign_handle(started.child.handle()))
            .map(Arc::new);
        let Some(job) = job else {
            let _ = started.child.kill();
            return Err(std::io::Error::other(
                "the confined command could not be put in a Job Object",
            ));
        };
        {
            let mut jobs = hold(&CONFINED_JOBS);
            jobs.retain(|j| j.strong_count() > 0);
            jobs.push(Arc::downgrade(&job));
        }
        if let Err(e) = job::resume_thread(&started.thread) {
            let _ = started.child.kill();
            return Err(e);
        }
        let tree = Tree {
            pid: started.child.id(),
            job: Some(job),
        };
        Ok((
            Proc::Raw(started.child),
            tree,
            [started.stdout, started.stderr],
        ))
    }

    /// A tree for `pid`, a process something else started (a pseudo
    /// terminal's child, which `portable_pty` spawns itself): put in a fresh
    /// Job Object on Windows, from now on, so anything it started before
    /// this call stays outside; on Unix the process must lead its own group
    /// (`portable_pty` starts it under `setsid`). Without a job (Windows
    /// refused one) [`Tree::kill`] falls back to [`kill_tree`].
    pub fn adopt(pid: u32) -> Tree {
        Tree {
            pid,
            #[cfg(windows)]
            job: job::adopt(pid).map(Arc::new),
            #[cfg(unix)]
            guard: Mutex::new(None),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Kills every process left in the tree. Best effort: one already gone
    /// is fine. Without a job (Windows refused one) it falls back to
    /// [`kill_tree`].
    pub fn kill(&self) {
        #[cfg(windows)]
        match &self.job {
            Some(job) => job.terminate(),
            None => kill_tree(self.pid),
        }
        #[cfg(unix)]
        if let Ok(pgid) = i32::try_from(self.pid)
            && pgid > 0
        {
            // SAFETY: a plain syscall on an integer; a group already gone
            // returns ESRCH, ignored.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        // The group is killed here, so its guard has nothing left to do.
        #[cfg(unix)]
        if let Some(guard) = hold(&self.guard).take() {
            guard.release();
        }
        #[cfg(not(any(windows, unix)))]
        kill_tree(self.pid);
    }
}

/// A tree dropped while its job may still run (Unix) lets its guard go
/// without the kill: only this process ending kills the group.
#[cfg(unix)]
impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(guard) = hold(&self.guard).take() {
            guard.release();
        }
    }
}

/// The Job Objects of every confined command still running (Windows), so
/// the server can tell a connection from inside one ([`in_confined_job`]).
#[cfg(windows)]
static CONFINED_JOBS: Mutex<Vec<std::sync::Weak<job::Job>>> = Mutex::new(Vec::new());

/// Whether `pid` runs in the Job Object of a confined command: the command
/// itself or anything it started. Always false off Windows.
pub fn in_confined_job(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let jobs: Vec<Arc<job::Job>> = hold(&CONFINED_JOBS)
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        jobs.iter().any(|j| j.pids().contains(&pid))
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

/// A started process: a `std` child, or on Windows one started under a
/// restricted token, which `std` cannot start.
pub enum Proc {
    Std(Child),
    #[cfg(windows)]
    Raw(crate::tools::sandbox::windows::RawChild),
}

impl Proc {
    pub fn id(&self) -> u32 {
        match self {
            Proc::Std(c) => c.id(),
            #[cfg(windows)]
            Proc::Raw(c) => c.id(),
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            Proc::Std(c) => c.try_wait(),
            #[cfg(windows)]
            Proc::Raw(c) => c.try_wait(),
        }
    }

    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            Proc::Std(c) => c.wait(),
            #[cfg(windows)]
            Proc::Raw(c) => c.wait(),
        }
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Proc::Std(c) => c.kill(),
            #[cfg(windows)]
            Proc::Raw(c) => c.kill(),
        }
    }
}

/// Spawns `cmd` on one thread that never ends ([`Tree::spawn_job`]).
#[cfg(target_os = "linux")]
fn spawn_on_keeper(cmd: Command) -> std::io::Result<Child> {
    type Reply = std::sync::mpsc::Sender<std::io::Result<Child>>;
    static KEEPER: std::sync::LazyLock<Mutex<std::sync::mpsc::Sender<(Command, Reply)>>> =
        std::sync::LazyLock::new(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(Command, Reply)>();
            std::thread::spawn(move || {
                for (mut cmd, reply) in rx {
                    let _ = reply.send(cmd.spawn());
                }
            });
            Mutex::new(tx)
        });
    let (tx, rx) = std::sync::mpsc::channel();
    let gone = || std::io::Error::other("the job spawner thread is gone");
    hold(&KEEPER).send((cmd, tx)).map_err(|_| gone())?;
    rx.recv().map_err(|_| gone())?
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    pub use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

    /// Resumes every thread of the suspended process `pid` (one, its
    /// primary thread, since it has run nothing yet): `std::process::Child`
    /// keeps no thread handle, so the thread is found by a snapshot.
    pub fn resume(pid: u32) -> std::io::Result<()> {
        // SAFETY: every handle is checked and closed; the entry's size is
        // set before the first call, as the API asks.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let mut entry = THREADENTRY32 {
                dwSize: u32::try_from(size_of::<THREADENTRY32>()).unwrap_or(0),
                ..Default::default()
            };
            let mut resumed = 0;
            let mut more = Thread32First(snap, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        if ResumeThread(thread) != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snap, &mut entry) != 0;
            }
            CloseHandle(snap);
            if resumed == 0 {
                return Err(std::io::Error::other("could not resume the new process"));
            }
            Ok(())
        }
    }

    /// Resumes a suspended process's primary thread from its own handle.
    pub fn resume_thread(thread: &std::os::windows::io::OwnedHandle) -> std::io::Result<()> {
        // SAFETY: a live thread handle.
        if unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) } == u32::MAX {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub struct Job(HANDLE);

    /// A fresh job holding the running process `pid` ([`super::Tree::adopt`]).
    pub fn adopt(pid: u32) -> Option<Job> {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        let job = Job::new(true)?;
        // SAFETY: the handle is checked before use and closed after.
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return None;
            }
            let assigned = job.assign_handle(process);
            CloseHandle(process);
            assigned.then_some(job)
        }
    }

    // SAFETY: a job handle is a kernel object handle, usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A fresh job; with `kill_on_close`, its processes die when its
        /// last handle closes.
        pub fn new(kill_on_close: bool) -> Option<Job> {
            // SAFETY: null attributes and name are allowed; the handle is
            // checked before use and closed by `Drop`.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let job = Job(handle);
                if !kill_on_close {
                    return Some(job);
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?,
                );
                (ok != 0).then_some(job)
            }
        }

        pub fn assign(&self, child: &Child) -> bool {
            self.assign_handle(child.as_raw_handle() as HANDLE)
        }

        pub fn assign_handle(&self, process: HANDLE) -> bool {
            // SAFETY: both handles are live for the call.
            unsafe { AssignProcessToJobObject(self.0, process) != 0 }
        }

        /// The ids of every process in the job now.
        pub fn pids(&self) -> Vec<u32> {
            use windows_sys::Win32::System::JobObjects::{
                JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicProcessIdList,
                QueryInformationJobObject,
            };
            const ROOM: usize = 1024;
            let mut buf = vec![0usize; ROOM + 2];
            let size = u32::try_from(buf.len() * size_of::<usize>()).unwrap_or(0);
            // SAFETY: the buffer holds the list header and `ROOM` ids, its
            // size passed; ids are read within the count the call states.
            unsafe {
                if QueryInformationJobObject(
                    self.0,
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    size,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Vec::new();
                }
                let list = buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
                let count = ((*list).NumberOfProcessIdsInList as usize).min(ROOM);
                let ids = (&raw const (*list).ProcessIdList).cast::<usize>();
                (0..count)
                    .map(|i| u32::try_from(*ids.add(i)).unwrap_or(0))
                    .collect()
            }
        }

        #[cfg(test)]
        pub fn contains(&self, child: &Child) -> bool {
            let mut inside = 0;
            // SAFETY: both handles are live for the call.
            let ok = unsafe {
                windows_sys::Win32::System::JobObjects::IsProcessInJob(
                    child.as_raw_handle() as HANDLE,
                    self.0,
                    &mut inside,
                )
            };
            ok != 0 && inside != 0
        }

        pub fn terminate(&self) {
            // SAFETY: a live job handle.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once; the job's processes die with its last
            // handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// The most one `tool.delta` carries per stream, and the most a stream
/// buffers between two of them (`docs/omnix.md` 4.10's `tool.delta`).
pub const DELTA_BYTES: usize = 4096;

/// How long a finish waits for a stream's reader once the tree is killed.
/// A process that left the tree (`setsid`) can hold a pipe open for as long
/// as it lives; past this the reader is left to end with it.
const READER_GRACE: Duration = Duration::from_secs(2);

struct Stream {
    kept: crate::truncate::HeadTail,
    pending: Vec<u8>,
    /// Bytes a full `pending` left out since the last
    /// [`Output::take_dropped`].
    dropped: usize,
}

/// How many bytes at the end of `bytes` begin a UTF-8 character the next
/// read completes: held back, so a character split across two windows is
/// never read as two replacement characters.
fn incomplete_tail(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => bytes.len() - e.valid_up_to(),
        _ => 0,
    }
}

/// A command's two streams as their readers fill them: shared, so a job's
/// output can be read without holding the job table.
#[derive(Clone)]
pub struct Output([Arc<Mutex<Stream>>; 2]);

impl Output {
    /// What each stream printed since the last call, `[stdout, stderr]`,
    /// at most [`DELTA_BYTES`] each; what passed that in one window is in
    /// the kept head and tail only.
    /// A character the window cut in two waits for its last bytes.
    pub fn take_pending(&self) -> [String; 2] {
        self.0.each_ref().map(|s| {
            let mut s = hold(s);
            let mut bytes = std::mem::take(&mut s.pending);
            let tail = incomplete_tail(&bytes);
            s.pending = bytes.split_off(bytes.len() - tail);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    }

    /// [`Output::take_pending`] for the last window, once the streams have
    /// ended: a character held back that never got its last bytes is read
    /// as it stands, a U+FFFD, never kept.
    pub fn take_rest(&self) -> [String; 2] {
        self.0.each_ref().map(|s| {
            let bytes = std::mem::take(&mut hold(s).pending);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    }

    /// The bytes each stream printed that no window held since the last
    /// call, `[stdout, stderr]`: past [`DELTA_BYTES`] in one window.
    pub fn take_dropped(&self) -> [usize; 2] {
        self.0
            .each_ref()
            .map(|s| std::mem::take(&mut hold(s).dropped))
    }

    /// Both streams as text in `budget` bytes together, split as
    /// `truncate`'s fair shares split an object's strings: a short stream
    /// stays whole and a long one keeps its head and tail. `budget` must not
    /// pass the `keep` given to [`Captured::spawn`].
    pub fn render(&self, budget: usize) -> [String; 2] {
        let [out, err] = self.0.each_ref().map(|s| hold(s));
        let shares = crate::truncate::fair_shares(&[out.kept.total(), err.kept.total()], budget);
        [out.kept.render(shares[0]), err.kept.render(shares[1])]
    }

    /// Every byte each stream printed, kept or not.
    pub fn totals(&self) -> [usize; 2] {
        self.0.each_ref().map(|s| hold(s).kept.total())
    }
}

/// A command's stream readers, each signalling as it ends.
pub struct Readers {
    left: usize,
    done: std::sync::mpsc::Receiver<()>,
    /// Set once the wait is over, so a job's watcher flushes its last
    /// delta only after the readers took in the last bytes.
    drained: Arc<AtomicBool>,
}

impl Readers {
    /// Waits for every reader, at most [`READER_GRACE`] in all, then leaves
    /// the rest running: a reader still blocked holds only its pipe and a
    /// thread, never the caller.
    pub fn wait(self) {
        let deadline = Instant::now() + READER_GRACE;
        for _ in 0..self.left {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.done.recv_timeout(left).is_err() {
                break;
            }
        }
        self.drained.store(true, Ordering::SeqCst);
    }
}

/// A command run as a [`Tree`] with its stdout and stderr read in pieces
/// on two threads: each keeps a bounded head and tail
/// ([`crate::truncate::HeadTail`]) and up to [`DELTA_BYTES`] not yet
/// streamed, so memory stays flat whatever the command prints.
pub struct Captured {
    pub child: Proc,
    pub tree: Tree,
    pub output: Output,
    readers: Option<Readers>,
    drained: Arc<AtomicBool>,
}

impl Captured {
    /// Spawns `cmd` with both outputs piped; `keep` bytes of head and of
    /// tail per stream.
    pub fn spawn(cmd: &mut Command, keep: usize) -> std::io::Result<Captured> {
        Captured::spawn_as(cmd, keep, false, [None, None])
    }

    /// [`Captured::spawn`] for a background job ([`Tree::spawn_job`]).
    pub fn spawn_job(cmd: &mut Command, keep: usize) -> std::io::Result<Captured> {
        Captured::spawn_as(cmd, keep, true, [None, None])
    }

    /// [`Captured::spawn`] (or [`Captured::spawn_job`] when `background`)
    /// for a command `tools::sandbox::command` built, with what its spawn
    /// needs: Landlock's ruleset held until the child has applied it, or
    /// on Windows the restricted token it starts under.
    pub fn spawn_confined(
        cmd: &mut Command,
        keep: usize,
        background: bool,
        confined: crate::tools::sandbox::Confined,
    ) -> std::io::Result<Captured> {
        Captured::spawn_spilling(cmd, keep, background, confined, [None, None])
    }

    /// [`Captured::spawn_confined`] that also writes every byte of stdout
    /// and stderr, up to [`crate::spill::FILE_CAP`] each, to the two
    /// `spill` files while the command runs
    /// (`spill::parts`), so an output the head and tail cut is still whole
    /// on disk.
    pub fn spawn_spilling(
        cmd: &mut Command,
        keep: usize,
        background: bool,
        confined: crate::tools::sandbox::Confined,
        spill: [Option<std::fs::File>; 2],
    ) -> std::io::Result<Captured> {
        #[cfg(windows)]
        if let Some(spawn) = &confined.token {
            let (child, tree, [out, err]) = Tree::spawn_restricted(cmd, spawn)?;
            return Ok(Captured::read(
                child,
                tree,
                [Some(Box::new(out)), Some(Box::new(err))],
                keep,
                spill,
            ));
        }
        let captured = Captured::spawn_as(cmd, keep, background, spill);
        drop(confined);
        captured
    }

    fn spawn_as(
        cmd: &mut Command,
        keep: usize,
        job: bool,
        spill: [Option<std::fs::File>; 2],
    ) -> std::io::Result<Captured> {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let (mut child, tree) = if job {
            Tree::spawn_job(cmd)?
        } else {
            Tree::spawn(cmd)?
        };
        let pipes: [Option<Box<dyn std::io::Read + Send>>; 2] = [
            child.stdout.take().map(|p| Box::new(p) as _),
            child.stderr.take().map(|p| Box::new(p) as _),
        ];
        Ok(Captured::read(Proc::Std(child), tree, pipes, keep, spill))
    }

    /// Starts the two readers on `pipes`, each writing what it reads to its
    /// `spill` file too, up to [`crate::spill::FILE_CAP`] bytes; a write
    /// that fails stops that file, never the reader.
    fn read(
        child: Proc,
        tree: Tree,
        pipes: [Option<Box<dyn std::io::Read + Send>>; 2],
        keep: usize,
        spill: [Option<std::fs::File>; 2],
    ) -> Captured {
        use std::io::{Read, Write};
        let secrets = secret_values();
        let output = Output([(), ()].map(|_| {
            Arc::new(Mutex::new(Stream {
                kept: crate::truncate::HeadTail::new(keep),
                pending: Vec::new(),
                dropped: 0,
            }))
        }));
        let (tx, done) = std::sync::mpsc::channel();
        let mut left = 0;
        for ((pipe, stream), mut spill) in pipes.into_iter().zip(output.0.iter()).zip(spill) {
            let (Some(mut pipe), stream, tx) = (pipe, stream.clone(), tx.clone()) else {
                continue;
            };
            left += 1;
            let mut masker = Masker::new(&secrets);
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut spilled: u64 = 0;
                // Everything below sees the masked text only: the spill
                // file, the kept head and tail, the streamed deltas.
                let mut take_in = |bytes: &[u8]| {
                    if let Some(file) = &mut spill {
                        let room = crate::spill::FILE_CAP.saturating_sub(spilled);
                        let take = bytes.len().min(usize::try_from(room).unwrap_or(usize::MAX));
                        if file.write_all(&bytes[..take]).is_err() {
                            spill = None;
                        }
                        spilled += take as u64;
                    }
                    let mut s = hold(&stream);
                    s.kept.push(bytes);
                    let room = DELTA_BYTES.saturating_sub(s.pending.len()).min(bytes.len());
                    s.pending.extend_from_slice(&bytes[..room]);
                    s.dropped += bytes.len() - room;
                };
                while let Ok(n @ 1..) = pipe.read(&mut buf) {
                    take_in(&masker.feed(&buf[..n]));
                }
                take_in(&masker.finish());
                let _ = tx.send(());
            });
        }
        let drained = Arc::new(AtomicBool::new(false));
        Captured {
            child,
            tree,
            output,
            readers: Some(Readers {
                left,
                done,
                drained: drained.clone(),
            }),
            drained,
        }
    }

    pub fn take_pending(&self) -> [String; 2] {
        self.output.take_pending()
    }

    pub fn render(&self, budget: usize) -> [String; 2] {
        self.output.render(budget)
    }

    /// Kills what is left of the tree, so a grandchild holding a pipe open
    /// cannot keep a reader waiting, and hands back the readers to wait on
    /// ([`Readers::wait`]), once: a caller holding a lock waits after it.
    pub fn end(&mut self) -> Option<Readers> {
        self.tree.kill();
        self.readers.take()
    }

    /// [`Captured::end`], then the bounded wait on its readers.
    pub fn finish(&mut self) {
        if let Some(readers) = self.end() {
            readers.wait();
        }
    }
}

/// A background job's state as `run_command {job_id}` reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct JobView {
    /// `running`, `exited`, `stopped` or `timed_out`.
    pub state: &'static str,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// What a job's watcher hands each pass's new output to, `[stdout,
/// stderr]` (the caller logs it as `tool.delta`).
pub type OnOutput = Box<dyn Fn([String; 2], [usize; 2]) + Send>;

struct Job {
    session: Option<String>,
    cap: Captured,
    deadline: Instant,
    /// The exit code and the end's state, once it ended.
    ended: Option<(Option<i32>, &'static str)>,
}

impl Job {
    /// Notes an exit the job made on its own, or with `end_as` ends a
    /// running job as that state: either way its tree is killed and the
    /// readers to wait on are handed back, for after the table's lock.
    fn settle(&mut self, end_as: Option<&'static str>) -> Option<Readers> {
        if self.ended.is_some() {
            return None;
        }
        if let Ok(Some(status)) = self.cap.child.try_wait() {
            self.ended = Some((status.code(), "exited"));
        } else {
            let state = end_as?;
            self.cap.tree.kill();
            let _ = self.cap.child.wait();
            self.ended = Some((None, state));
        }
        self.cap.end()
    }

    fn state(&self) -> (Option<i32>, &'static str) {
        self.ended.unwrap_or((None, "running"))
    }
}

#[derive(Default)]
struct JobTable {
    next: u64,
    jobs: HashMap<String, Job>,
}

/// Every background job of this process (`run_command {background: true}`),
/// keyed by its id and owned by the session that
/// started it: [`stop_session_jobs`] ends a deleted session's, and
/// [`stop_all_jobs`] every one on the way out. No reader is ever waited on
/// under its lock.
static JOBS: std::sync::LazyLock<Mutex<JobTable>> = std::sync::LazyLock::new(Default::default);

/// How often a job's watcher streams its output and checks its deadline.
const JOB_WATCH: Duration = Duration::from_millis(100);

/// Registers a started job under `session` and returns its id. A watcher
/// thread hands its new output to `on_output` every 100 ms and kills it
/// once `timeout` has passed (`[tools] job_timeout_secs`), until it ends.
pub fn start_job(
    session: Option<&str>,
    cap: Captured,
    timeout: Duration,
    on_output: Option<OnOutput>,
) -> String {
    let (output, drained) = (cap.output.clone(), cap.drained.clone());
    let id = {
        let mut table = hold(&JOBS);
        table.next += 1;
        let id = format!("job-{}", table.next);
        table.jobs.insert(
            id.clone(),
            Job {
                session: session.map(str::to_string),
                cap,
                deadline: Instant::now() + timeout,
                ended: None,
            },
        );
        id
    };
    let watched = id.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(JOB_WATCH);
            let (readers, done) = {
                let mut table = hold(&JOBS);
                match table.jobs.get_mut(&watched) {
                    Some(job) => {
                        let expired = Instant::now() >= job.deadline;
                        let readers = job.settle(expired.then_some("timed_out"));
                        (readers, job.ended.is_some())
                    }
                    // Stopped: whoever removed it ended it.
                    None => (None, true),
                }
            };
            if let Some(readers) = readers {
                readers.wait();
            }
            // A stop or a session's end waits on the readers elsewhere:
            // the last bytes reach the delta only once that wait is over.
            if done {
                let start = Instant::now();
                while !drained.load(Ordering::SeqCst) && start.elapsed() < 2 * READER_GRACE {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let pending = if done {
                output.take_rest()
            } else {
                output.take_pending()
            };
            let dropped = output.take_dropped();
            if let Some(on_output) = &on_output
                && (pending.iter().any(|t| !t.is_empty()) || dropped.iter().any(|n| *n > 0))
            {
                on_output(pending, dropped);
            }
            if done {
                return;
            }
        }
    });
    id
}

/// The job `id` as `session` sees it, `None` when there is no such job or
/// another session owns it. With `stop`, a running job's tree is killed
/// and the job leaves the table after this last read.
pub fn job(session: Option<&str>, id: &str, stop: bool, budget: usize) -> Option<JobView> {
    let (readers, output, (exit_code, state)) = {
        let mut table = hold(&JOBS);
        let job = table.jobs.get_mut(id)?;
        if job.session.as_deref() != session {
            return None;
        }
        let readers = job.settle(stop.then_some("stopped"));
        let seen = (readers, job.cap.output.clone(), job.state());
        if stop {
            table.jobs.remove(id);
        }
        seen
    };
    if let Some(readers) = readers {
        readers.wait();
    }
    let [stdout, stderr] = output.render(budget);
    Some(JobView {
        state,
        exit_code,
        stdout,
        stderr,
    })
}

fn stop_jobs(doomed: impl Fn(&Job) -> bool) {
    let mut gone: Vec<Job> = {
        let mut table = hold(&JOBS);
        let ids: Vec<String> = table
            .jobs
            .iter()
            .filter(|(_, job)| doomed(job))
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| table.jobs.remove(id)).collect()
    };
    for job in &mut gone {
        if let Some(readers) = job.settle(Some("stopped")) {
            readers.wait();
        }
    }
}

/// Ends every background job `session` started (its deletion).
pub fn stop_session_jobs(session: &str) {
    stop_jobs(|job| job.session.as_deref() == Some(session));
}

/// Ends every background job (the server's shutdown).
pub fn stop_all_jobs() {
    stop_jobs(|_| true);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spawn in the library goes through `command`, so none shows a
    /// console window on Windows: the only raw constructor left is
    /// `command`'s own, in this file.
    #[test]
    fn every_spawn_goes_through_the_no_window_constructor() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let found = raw_commands(&src);
        assert!(
            found.len() == 1 && found[0].starts_with("process.rs:"),
            "{found:?}"
        );
    }

    /// An adopted process (started elsewhere, in its own
    /// group on Unix) dies with its tree's kill.
    #[test]
    fn an_adopted_process_dies_with_its_trees_kill() {
        let mut cmd = if cfg!(windows) {
            let mut c = command("ping");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        } else {
            let mut c = command("sleep");
            c.arg("60");
            c
        };
        cmd.stdout(std::process::Stdio::null());
        own_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let tree = Tree::adopt(child.id());
        tree.kill();
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Plants `body` as `sub/a.rs` in a fresh folder and scans it.
    fn scan_planted(body: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.rs"), body).unwrap();
        raw_commands(dir.path())
    }

    #[test]
    fn a_planted_raw_command_is_caught() {
        let planted = concat!(
            "fn f() {\n    tokio::process::Command::",
            "new(\"git\");\n}\n"
        );
        assert_eq!(scan_planted(planted), vec!["sub/a.rs:2"]);
    }

    #[test]
    fn a_planted_call_with_spaces_or_split_over_lines_is_caught() {
        let planted = concat!(
            "fn f() {\n    Command :",
            ": new (\"git\");\n    std::process::Command",
            "\n        ::new(\"sh\");\n}\n"
        );
        assert_eq!(scan_planted(planted), vec!["sub/a.rs:2", "sub/a.rs:3"]);
    }

    #[test]
    fn a_planted_alias_is_caught() {
        let planted = concat!(
            "use std::process::Command",
            " as C;\nfn f() {\n    let _ = C::new(\"git\");\n    let _ = ABC::new();\n}\n"
        );
        assert_eq!(scan_planted(planted), vec!["sub/a.rs:3"]);
    }

    /// A process with a console window spawns with no flag, so its child
    /// shares that console (Ctrl+C, closing the window); one without gets
    /// `CREATE_NO_WINDOW`.
    #[cfg(windows)]
    #[test]
    fn the_window_flag_is_set_only_without_a_console_window() {
        assert_eq!(window_flags_with(|| true), 0);
        assert_eq!(
            window_flags_with(|| false),
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
        );
    }

    /// The child starts suspended and is in its job before it runs a single
    /// instruction, so nothing it starts can be outside the job. Only the
    /// membership is observable from here: the race the suspension closes
    /// (a grandchild started before the assignment) is too narrow to
    /// provoke on demand, so that half is reasoned, not measured.
    #[cfg(windows)]
    #[test]
    fn a_windows_tree_is_in_its_job_before_it_runs() {
        let mut cmd = command("cmd");
        cmd.args(["/C", "exit 0"]);
        let (mut child, tree) = Tree::spawn(&mut cmd).unwrap();
        let job = tree.job.as_ref().expect("a job");
        assert!(job.contains(&child));
        assert!(child.wait().unwrap().success(), "resumed and ran");
    }

    #[test]
    fn secret_names_cover_keys_passwords_and_private_keys() {
        for name in [
            "OMNIX_OPENAI_API_KEY",
            "STRIPE_API_KEY",
            "github_token",
            "DB_PASSWORD",
            "FTP_PASSWD",
            "SSH_PRIVATE_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "APP_SECRET",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["PATH", "HOME", "TOKENIZERS_PARALLELISM", "KEYBOARD"] {
            assert!(!is_secret_name(name), "{name}");
        }
        assert!(same_name("GH_TOKEN", "GH_TOKEN"));
        assert_eq!(same_name("gh_token", "GH_TOKEN"), cfg!(windows));
    }

    #[test]
    fn a_forgotten_key_keeps_nothing_at_finish() {
        let runs = LiveRuns::default();
        let run = runs.start(Some("a"), Tree::adopt(u32::MAX), None).unwrap();
        runs.finish(run, || {});
        runs.forget("a");
        assert!(runs.is_forgotten("a"));
        assert_eq!(
            runs.start(Some("a"), Tree::adopt(u32::MAX), None).err(),
            Some(Refused::Forgotten)
        );
        let mut kept = false;
        let run = runs.start(Some("b"), Tree::adopt(u32::MAX), None).unwrap();
        assert!(runs.finish(run, || kept = true));
        assert!(kept);
    }

    /// A run forgotten while in flight is killed, its `Run` says so, and
    /// its finish keeps nothing; a keyless run beside it is untouched.
    #[test]
    fn a_forget_kills_only_the_runs_under_that_key() {
        let runs = LiveRuns::default();
        let keyed = runs.start(Some("a"), Tree::adopt(u32::MAX), None).unwrap();
        let keyless = runs.start(None, Tree::adopt(u32::MAX), None).unwrap();
        runs.forget("a");
        assert!(keyed.killed());
        assert!(!keyless.killed());
        let mut kept = false;
        assert!(!runs.finish(keyed, || kept = true));
        assert!(!kept);
        assert!(runs.finish(keyless, || kept = true));
        assert!(kept);
    }

    /// A character a window cut in two
    /// waits for its last byte instead of reading as two U+FFFD, and the
    /// bytes a full window left out are counted.
    #[test]
    fn a_split_character_waits_for_its_last_byte_and_drops_are_counted() {
        let stream = || {
            Arc::new(Mutex::new(Stream {
                kept: crate::truncate::HeadTail::new(64),
                pending: Vec::new(),
                dropped: 0,
            }))
        };
        let output = Output([stream(), stream()]);
        hold(&output.0[0]).pending.extend_from_slice(&[b'a', 0xC3]);
        assert_eq!(output.take_pending()[0], "a");
        hold(&output.0[0]).pending.push(0xA9);
        assert_eq!(output.take_pending()[0], "\u{e9}");
        hold(&output.0[0]).dropped = 7;
        assert_eq!(output.take_dropped(), [7, 0]);
        assert_eq!(output.take_dropped(), [0, 0]);
    }

    /// A stream that ends mid character
    /// still hands that byte on at the last flush, as a U+FFFD.
    #[cfg(unix)]
    #[test]
    fn a_stream_ending_on_a_split_character_flushes_it_as_a_replacement() {
        let mut cmd = command("sh");
        cmd.args(["-c", "printf 'a\\303'"]);
        let cap = Captured::spawn_job(&mut cmd, 1024).unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = seen.clone();
        let id = start_job(
            Some("split-flush"),
            cap,
            Duration::from_secs(10),
            Some(Box::new(move |p: [String; 2], _: [usize; 2]| {
                hold(&sink).push_str(&p[0]);
            })),
        );
        let deadline = Instant::now() + Duration::from_secs(120);
        while !hold(&seen).ends_with('\u{FFFD}') && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*hold(&seen), "a\u{FFFD}");
        job(Some("split-flush"), &id, true, 0);
    }

    /// Unix `kill -9 -0` is this process's own group, so a pid of 0, which
    /// a `Child` never has but a stale record could, kills nothing.
    #[test]
    fn kill_tree_of_pid_zero_kills_nothing() {
        kill_tree(0);
        kill_tree(u32::MAX);
        // Reaching this line is the assertion: the test binary's own group
        // was not signalled.
    }

    /// A parent that dies without ending its background job
    /// (a crashed server) leaves no descendant of it behind. This test runs
    /// itself again as the stand-in server, whose job's shell starts a
    /// grandchild and waits; the server is SIGKILLed, and the grandchild,
    /// which `PR_SET_PDEATHSIG` on the leader never reached, is gone within
    /// 2 s.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_parent_leaves_no_job_descendant() {
        const SERVER: &str = "OMNIX_JOB_CRASH_PIDFILE";
        if let Ok(pidfile) = std::env::var(SERVER) {
            let mut cmd = command("sh");
            cmd.arg("-c").arg(format!(
                "sleep 300 & echo $! > '{pidfile}.tmp' && mv '{pidfile}.tmp' '{pidfile}'; wait"
            ));
            let _job = Tree::spawn_job(&mut cmd).unwrap();
            std::thread::sleep(Duration::from_secs(300));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let mut server = command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::tests::a_crashed_parent_leaves_no_job_descendant",
            ])
            .env(SERVER, &pidfile)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let grandchild = loop {
            if let Some(pid) = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the job never started its grandchild"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(alive(grandchild), "the grandchild never ran");
        server.kill().unwrap();
        server.wait().unwrap();
        let killed = Instant::now();
        while alive(grandchild) {
            assert!(
                killed.elapsed() < Duration::from_secs(2),
                "the job's grandchild {grandchild} outlived its crashed server by 2 s"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether `pid` runs: listed in `/proc` and not a zombie.
    #[cfg(target_os = "linux")]
    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().next())
                    .map(|state| state != "Z")
            })
            .unwrap_or(false)
    }

    /// `kill_all` ends a keyless run too, and
    /// nothing starts after it, keyed or not.
    #[test]
    fn kill_all_ends_keyless_runs_and_nothing_starts_after_it() {
        let runs = LiveRuns::default();
        let keyless = runs.start(None, Tree::adopt(u32::MAX), None).unwrap();
        runs.kill_all();
        assert!(keyless.killed());
        assert!(runs.start(Some("a"), Tree::adopt(u32::MAX), None).is_err());
        assert!(runs.start(None, Tree::adopt(u32::MAX), None).is_err());
    }

    /// A start refused by a shutdown says so, never that the session was
    /// deleted, keyed or not; a forgotten key still reads as a deletion
    /// before the shutdown.
    #[test]
    fn a_start_after_kill_all_reports_the_shutdown_not_a_deletion() {
        let runs = LiveRuns::default();
        runs.forget("gone");
        assert_eq!(
            runs.start(Some("gone"), Tree::adopt(u32::MAX), None).err(),
            Some(Refused::Forgotten)
        );
        runs.kill_all();
        let refused = runs.start(None, Tree::adopt(u32::MAX), None).err();
        assert_eq!(refused, Some(Refused::ShuttingDown));
        assert_eq!(refused.unwrap().to_string(), "omnix is shutting down");
        assert_eq!(
            runs.start(Some("live"), Tree::adopt(u32::MAX), None).err(),
            Some(Refused::ShuttingDown)
        );
    }

    /// A child that lists this binary's tests and exits at once.
    fn quick_child() -> Child {
        command(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// `reap` takes the pid out of the table in the step that reaps it, so
    /// a later `kill_all` has nothing left to signal.
    #[test]
    fn reap_takes_the_pid_out_of_the_table_as_it_reaps() {
        let runs = LiveRuns::default();
        let mut child = quick_child();
        let run = runs.start(None, Tree::adopt(child.id()), None).unwrap();
        assert!(runs.reap(&run, &mut child).unwrap().success());
        assert!(runs.lock().runs.is_empty());
        runs.kill_all();
        assert!(!run.killed());
        assert!(runs.finish(run, || {}));
    }

    /// A child that would run for a minute unless killed.
    fn slow_child() -> Child {
        let mut cmd = if cfg!(windows) {
            let mut cmd = command("ping");
            cmd.args(["-n", "60", "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = command("sleep");
            cmd.arg("60");
            cmd
        };
        own_group(&mut cmd);
        cmd.stdout(std::process::Stdio::null()).spawn().unwrap()
    }

    /// A CLI's tree dropped kills nothing: a process the CLI leaves running
    /// when it exits on its own is left alone.
    #[test]
    fn a_dropped_cli_tree_kills_nothing() {
        let mut cmd = if cfg!(windows) {
            let mut cmd = command("ping");
            cmd.args(["-n", "60", "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = command("sleep");
            cmd.arg("60");
            cmd
        };
        cmd.stdout(std::process::Stdio::null());
        let (mut child, tree) = Tree::spawn_cli(&mut cmd).unwrap();
        drop(tree);
        std::thread::sleep(Duration::from_millis(300));
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(alive, "the drop killed it");
    }

    /// One `kill_all` with several runs in flight ends every one of them.
    #[test]
    fn kill_all_ends_every_live_run() {
        let runs = LiveRuns::default();
        let mut children = [slow_child(), slow_child()];
        let started: Vec<Run> = children
            .iter()
            .map(|c| runs.start(None, Tree::adopt(c.id()), None).unwrap())
            .collect();
        let begun = std::time::Instant::now();
        runs.kill_all();
        for (run, child) in started.iter().zip(children.iter_mut()) {
            assert!(run.killed());
            runs.reap(run, child).unwrap();
        }
        assert!(
            begun.elapsed() < Duration::from_secs(30),
            "a child outlived kill_all"
        );
    }

    /// A run a kill already took out of the table is still reaped.
    #[test]
    fn reap_after_a_kill_still_waits_on_the_child() {
        let runs = LiveRuns::default();
        let mut child = quick_child();
        let run = runs.start(None, Tree::adopt(child.id()), None).unwrap();
        runs.kill_all();
        assert!(run.killed());
        runs.reap(&run, &mut child).unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }

    /// A table watching for `warn` seconds of silence, `kill` set or not,
    /// and the `(key, silent seconds)` of every `on_stall` call it makes.
    type Calls = Arc<Mutex<Vec<(Option<String>, u64)>>>;

    fn watched(warn: u64, kill: Option<u64>) -> (LiveRuns, Calls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let runs = LiveRuns::with_stall(Stall {
            warn: Duration::from_secs(warn),
            kill: kill.map(Duration::from_secs),
            on_stall: Arc::new(move |key, secs| {
                seen.lock().unwrap().push((key.map(str::to_string), secs));
            }),
            paused: None,
        });
        (runs, calls)
    }

    /// Waits up to `secs` for `done`.
    fn within(secs: u64, done: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while !done() {
            if start.elapsed() > Duration::from_secs(secs) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn a_silent_run_is_flagged_once() {
        let (runs, calls) = watched(1, None);
        let run = runs.start(Some("s1"), Tree::adopt(u32::MAX), None).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls, [(Some("s1".to_string()), 1)]);
        assert!(!run.killed() && run.stalled().is_none());
        runs.finish(run, || {});
    }

    #[test]
    fn output_rearms_the_warning() {
        let (runs, calls) = watched(1, None);
        let run = runs.start(None, Tree::adopt(u32::MAX), None).unwrap();
        assert!(within(3, || calls.lock().unwrap().len() == 1));
        run.touch();
        assert!(within(3, || calls.lock().unwrap().len() == 2));
        assert_eq!(calls.lock().unwrap()[1], (None, 1));
        runs.finish(run, || {});
    }

    #[test]
    fn kill_is_off_by_default() {
        let (runs, calls) = watched(1, None);
        let mut child = slow_child();
        let run = runs.start(None, Tree::adopt(child.id()), None).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        assert!(child.try_wait().unwrap().is_none(), "the child was killed");
        assert!(!run.killed() && run.stalled().is_none());
        assert_eq!(calls.lock().unwrap().len(), 1);
        runs.kill_all();
        runs.reap(&run, &mut child).unwrap();
    }

    #[test]
    fn stall_kill_ends_the_tree() {
        let (runs, calls) = watched(1, Some(2));
        let mut child = slow_child();
        let run = runs.start(None, Tree::adopt(child.id()), None).unwrap();
        assert!(within(10, || run.killed()), "the watchdog never killed");
        assert_eq!(run.stalled(), Some(2));
        assert_eq!(calls.lock().unwrap().len(), 1, "warned before the kill");
        let begun = std::time::Instant::now();
        runs.reap(&run, &mut child).unwrap();
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "the child lived on"
        );
        runs.finish(run, || {});
    }

    /// A run's end waits out a warning being written, so a warning never
    /// lands after the run that it names has ended.
    #[test]
    fn a_runs_end_waits_for_a_warning_in_progress() {
        let (began, ended) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (b, e) = (began.clone(), ended.clone());
        let runs = LiveRuns::with_stall(Stall {
            warn: Duration::from_secs(1),
            kill: None,
            on_stall: Arc::new(move |_, _| {
                b.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(500));
                e.store(true, Ordering::SeqCst);
            }),
            paused: None,
        });
        let run = runs.start(None, Tree::adopt(u32::MAX), None).unwrap();
        assert!(within(3, || began.load(Ordering::SeqCst)));
        runs.finish(run, || {});
        assert!(ended.load(Ordering::SeqCst), "the run ended mid warning");
    }

    /// A run waiting on a bridge decision is never flagged nor killed,
    /// however long the wait, and its silence counts from the park's end.
    #[test]
    fn a_paused_run_is_neither_flagged_nor_killed() {
        let parked = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(Mutex::new(0));
        let (p, c) = (parked.clone(), calls.clone());
        let runs = LiveRuns::with_stall(Stall {
            warn: Duration::from_secs(1),
            kill: Some(Duration::from_secs(2)),
            on_stall: Arc::new(move |_, _| *c.lock().unwrap() += 1),
            paused: Some(Arc::new(move |key| key == "s1" && p.load(Ordering::SeqCst))),
        });
        let mut child = slow_child();
        let run = runs
            .start(Some("s1"), Tree::adopt(child.id()), None)
            .unwrap();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(*calls.lock().unwrap(), 0);
        assert!(!run.killed() && child.try_wait().unwrap().is_none());
        parked.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            *calls.lock().unwrap(),
            0,
            "the clock restarted at the unpark"
        );
        assert!(
            within(10, || run.killed()),
            "silence after the park still kills"
        );
        assert_eq!(*calls.lock().unwrap(), 1);
        runs.reap(&run, &mut child).unwrap();
        runs.finish(run, || {});
    }

    #[test]
    fn default_liveruns_has_no_stall_watch() {
        let runs = LiveRuns::default();
        assert!(runs.stall.is_none());
        let run = runs.start(None, Tree::adopt(u32::MAX), None).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!run.killed() && run.stalled().is_none());
        runs.finish(run, || {});
    }

    /// The stop watcher marks the run killed once the flag is set, and
    /// stops polling once the `Run` is dropped.
    #[test]
    fn a_set_stop_flag_marks_the_run_killed() {
        let runs = LiveRuns::default();
        let stop = Arc::new(AtomicBool::new(false));
        let run = runs
            .start(None, Tree::adopt(u32::MAX), Some(stop.clone()))
            .unwrap();
        assert!(!run.killed());
        stop.store(true, Ordering::SeqCst);
        let start = std::time::Instant::now();
        while !run.killed() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "watcher never fired"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        runs.finish(run, || {});
    }

    fn secrets(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn masked(text: &str, list: &[&str]) -> String {
        String::from_utf8(mask_secrets(text.as_bytes(), &secrets(list))).unwrap()
    }

    /// Every occurrence of a secret becomes `[masked]`.
    #[test]
    fn every_occurrence_of_a_secret_is_masked() {
        assert_eq!(
            masked(
                "a sk-test-0123456789 b sk-test-0123456789",
                &["sk-test-0123456789"]
            ),
            "a [masked] b [masked]"
        );
        assert_eq!(
            masked("nothing here", &["sk-test-0123456789"]),
            "nothing here"
        );
        assert_eq!(masked("", &["sk-test-0123456789"]), "");
    }

    /// A value under [`MASK_MIN`] is left alone (it would match ordinary
    /// words); exactly [`MASK_MIN`] is masked.
    #[test]
    fn a_secret_shorter_than_eight_bytes_is_left_alone() {
        assert_eq!(masked("pass123 is short", &["pass123"]), "pass123 is short");
        assert_eq!(masked("pass1234 is not", &["pass1234"]), "[masked] is not");
        assert_eq!(masked("anything", &[""]), "anything");
    }

    /// Two secrets that overlap, or one inside another, leave one mask and
    /// no fragment of either.
    #[test]
    fn overlapping_and_nested_secrets_merge_into_one_mask() {
        assert_eq!(
            masked("x abcdefgh12ijkl y", &["abcdefgh12", "efgh12ijkl"]),
            "x [masked] y"
        );
        assert_eq!(
            masked("x abcdefghij y", &["abcdefghij", "cdefghij"]),
            "x [masked] y"
        );
        assert_eq!(
            masked("abcdefghabcdefgh", &["abcdefgh", "abcdefgh"]),
            "[masked][masked]"
        );
    }

    /// A stream cut in two reads anywhere, or fed a byte at a time, masks
    /// exactly what the whole text does.
    #[test]
    fn a_secret_split_across_reads_is_still_masked() {
        every_cut(
            &["sk-test-0123456789", "0123456789-more"],
            "head sk-test-0123456789-more tail sk-test-0123456789
",
            "head [masked] tail [masked]
",
        );
        // A secret that contains another: the shorter one's hit must not
        // send the longer one's head ahead of it.
        every_cut(
            &["sk-test-0123456789", "Bearer:sk-test-0123456789"],
            "<Bearer:sk-test-0123456789>",
            "<[masked]>",
        );
        every_cut(
            &["sk-test-0123456789", "https://user:sk-test-0123456789@h"],
            "https://user:sk-test-0123456789@h/x",
            "[masked]/x",
        );
        every_cut(
            &["sk-test-0123456789", "Bearer:sk-test-0123456789!tail"],
            "a Bearer:sk-test-0123456789!tail b Bearer:sk-test-0123456789! c",
            "a [masked] b Bearer:[masked]! c",
        );
    }

    /// `text` masked whole is `expected`, and so is it fed in two reads cut
    /// anywhere and fed a byte at a time.
    fn every_cut(list: &[&str], text: &str, expected: &str) {
        let list = secrets(list);
        let text = text.as_bytes();
        let whole = mask_secrets(text, &list);
        assert_eq!(String::from_utf8_lossy(&whole), expected);
        for cut in 0..=text.len() {
            let mut m = Masker::new(&list);
            let mut got = m.feed(&text[..cut]);
            got.extend(m.feed(&text[cut..]));
            got.extend(m.finish());
            assert_eq!(
                String::from_utf8_lossy(&got),
                expected,
                "cut at {cut} of {}",
                text.len()
            );
        }
        let mut m = Masker::new(&list);
        let mut got: Vec<u8> = text.iter().flat_map(|b| m.feed(&[*b])).collect();
        got.extend(m.finish());
        assert_eq!(String::from_utf8_lossy(&got), expected, "byte by byte");
    }

    /// The length floor counts bytes, not characters: four accented letters
    /// are eight bytes and are masked; three are six and are not.
    #[test]
    fn the_length_floor_counts_bytes() {
        assert_eq!(masked("x éééé y", &["éééé"]), "x [masked] y");
        assert_eq!(masked("x ééé y", &["ééé"]), "x ééé y");
    }

    /// A JSON value is masked string by string, keys and numbers alone.
    #[test]
    fn a_json_value_is_masked_in_every_string() {
        let list = secrets(&["sk-test-0123456789"]);
        let mut v = serde_json::json!({
            "content": [{"type": "text", "text": "key sk-test-0123456789"}, "sk-test-0123456789"],
            "n": 3,
        });
        mask_json(&mut v, &list);
        assert_eq!(
            v,
            serde_json::json!({
                "content": [{"type": "text", "text": "key [masked]"}, "[masked]"],
                "n": 3,
            })
        );
    }

    /// Output that cannot start a secret is not held back, and a prefix
    /// that never completes comes out unchanged at the end.
    #[test]
    fn only_a_possible_secret_start_is_held_back() {
        let mut m = Masker::new(&secrets(&["sk-test-0123456789"]));
        assert_eq!(m.feed(b"line one\n"), b"line one\n");
        assert_eq!(m.feed(b"then sk-te"), b"then ");
        assert_eq!(m.feed(b"xx"), b"sk-texx");
        assert_eq!(m.feed(b"sk-t"), b"");
        assert_eq!(m.finish(), b"sk-t");
    }

    /// The cut a capture makes (a head and a tail of the output)
    /// never lands inside a secret, because masking runs before it keeps a
    /// byte.
    #[cfg(unix)]
    #[test]
    fn a_secret_at_the_truncation_boundary_is_masked_before_the_cut() {
        let _one = hold(&TEST_SECRETS);
        // SAFETY: a name no other test reads.
        unsafe { std::env::set_var("OMNIX_O5CUT_API_KEY", "sk-test-0123456789") };
        let script = "printf '%s' \"$(printf 'a%.0s' $(seq 1 60))sk-test-0123456789$(printf 'b%.0s' $(seq 1 60))\"";
        for keep in [30usize, 60, 64, 66, 70, 100] {
            let mut cmd = command("sh");
            cmd.args(["-c", script]);
            let mut cap = Captured::spawn(&mut cmd, keep).unwrap();
            let _ = cap.child.wait();
            cap.finish();
            for budget in 1..=keep * 2 {
                let [out, _] = cap.render(budget.min(keep * 2));
                assert!(!out.contains("sk-"), "keep {keep} budget {budget}: {out}");
                assert!(!out.contains("0123"), "keep {keep} budget {budget}: {out}");
            }
        }
    }

    /// The secret-named environment variables and the app's source both feed
    /// [`secret_values`], and the source is asked again on every call.
    #[test]
    fn secret_values_hold_the_source_and_the_secret_named_environment() {
        let _one = hold(&TEST_SECRETS);
        // SAFETY: a name no other test reads.
        unsafe { std::env::set_var("OMNIX_O5LIST_TOKEN", "tok-o5-list-value") };
        let live = Arc::new(Mutex::new(vec!["from-the-source".to_string()]));
        let read = live.clone();
        set_secret_source(Arc::new(move || hold(&read).clone()));
        let values = secret_values();
        assert!(values.contains(&"from-the-source".to_string()));
        assert!(values.contains(&"tok-o5-list-value".to_string()));
        hold(&live).push("added-while-running".into());
        assert!(secret_values().contains(&"added-while-running".to_string()));
        set_secret_source(Arc::new(Vec::new));
    }

    /// A self overlapping secret against periodic output (the worst case
    /// for a merged span that always straddles the cut) is masked at once
    /// and carries at most `longest - 1` bytes, in time linear in the
    /// stream.
    #[test]
    fn a_periodic_stream_against_a_self_overlapping_secret_is_masked_at_once() {
        let mut m = Masker::new(&secrets(&["aaaaaaaa"]));
        let chunk = vec![b'a'; 8192];
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        let mut fed = 0;
        while fed < 4_000_000 {
            let got = m.feed(&chunk);
            if fed == 0 {
                assert_eq!(got, MASK.as_bytes(), "the mask comes with the first read");
            }
            out.extend(got);
            assert!(m.carry.len() < 8, "carried {}", m.carry.len());
            fed += chunk.len();
        }
        out.extend(m.feed(b"b tail"));
        out.extend(m.finish());
        assert_eq!(out, b"[masked]b tail");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    /// A mask already out is extended, never repeated, by a later hit that
    /// overlaps it, and a hit that only touches it starts a mask of its own.
    #[test]
    fn a_later_overlapping_hit_extends_the_mask_already_out() {
        let list = secrets(&["abcdefgh12", "efgh12ijkl", "AAAAAAAA", "BBBBBBBB"]);
        let mut m = Masker::new(&list);
        assert_eq!(m.feed(b"x abcdefgh12"), b"x [masked]");
        assert_eq!(m.feed(b"ijkl y"), b" y");
        assert_eq!(m.finish(), b"");
        let mut m = Masker::new(&list);
        let mut out = m.feed(b"AAAAAAAA");
        out.extend(m.feed(b"BBBBBBBB!"));
        out.extend(m.finish());
        assert_eq!(out, b"[masked][masked]!");
    }

    /// The masking cost line: `cargo test -p omnix --lib
    /// --release -- --ignored --nocapture masking_cost`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn masking_cost_on_one_megabyte() {
        let list = secrets(&[
            "sk-test-0123456789",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "OMNIX-bearer-token-value",
            "another-provider-key-1",
            "tok-o5-list-value",
        ]);
        let line = "2026-10-29 12:00:00 INFO request id=4711 path=/v1/items status=200\n";
        let plain: String = line.repeat(1_000_000 / line.len() + 1);
        let hot = format!("{line}key=sk-test-0123456789 {line}").repeat(8_000);
        for (name, text) in [("no secret in 1 MB", &plain), ("a key per 140 bytes", &hot)] {
            let bytes = &text.as_bytes()[..1_000_000.min(text.len())];
            let best = (0..5)
                .map(|_| {
                    let start = std::time::Instant::now();
                    let mut m = Masker::new(&list);
                    let mut n = 0;
                    for chunk in bytes.chunks(8192) {
                        n += m.feed(chunk).len();
                    }
                    n += m.finish().len();
                    std::hint::black_box(n);
                    start.elapsed()
                })
                .min()
                .unwrap();
            println!(
                "masking {name}: {best:?} over {} bytes, 8 KiB reads",
                bytes.len()
            );
        }
    }
}

//! The app's life across launches, quits and crashes
//! (`docs/omnix-desktop.md`, "App lifecycle").
//!
//! One instance per home: `<home>/desktop.lock` is held under an exclusive
//! OS file lock (`File::try_lock`, `LockFileEx` or `flock`) for the app's
//! whole life, the same rule `omnix serve` keeps with `serve.lock`. The OS
//! lets go when the process dies, however it dies, so no lock is ever
//! stale. The first instance also listens on a loopback port and writes it,
//! with a per run token, to `<home>/desktop.handoff.json`; a second launch
//! finds the lock held, sends its argv and folder argument there and exits,
//! and the first shows and focuses its window and hands an `omnix://` link
//! or the folder to `deeplink.rs`, whose card asks before anything opens.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::AppState;

const LOCK: &str = "desktop.lock";
const HANDOFF: &str = omnix::tools::sandbox::DESKTOP_HANDOFF_FILE;
/// The longest handoff line read: a token and one path.
const HANDOFF_MAX: u64 = 64 * 1024;

/// What one launch asks of the app: its whole argv, read lossily (an
/// `omnix://` link is in it), and a plain folder argument made absolute
/// against the launch's own directory (`omnix-desktop C:\work\repo`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub argv: Vec<String>,
    /// Arguments refused as a folder, each with why, for the log; never
    /// sent.
    #[serde(skip)]
    pub refused: Vec<String>,
}

/// This process's argv as text, a part that is not Unicode kept lossily.
pub fn args_lossy() -> Vec<String> {
    std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// `args` kept whole, and the first argument after the program that names
/// an existing folder, made absolute against `cwd` (the second launch's
/// own, which the first instance does not share); flags are skipped.
/// Before anything touches the disk an argument is refused (and named in
/// `refused`) when it starts with `omnix:` (a link is `deeplink.rs`'s, and
/// one without `//` must never resolve as a path) or has the shape of a
/// network or device path, so a UNC name is never probed over the network;
/// the resolved path must then pass `deeplink::check_folder`.
pub fn launch_from_args(args: impl IntoIterator<Item = String>, cwd: &Path) -> Launch {
    let argv: Vec<String> = args.into_iter().collect();
    let mut refused = Vec::new();
    let mut folder = None;
    for arg in argv.iter().skip(1).filter(|a| !a.starts_with('-')) {
        if arg
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("omnix:"))
        {
            if !arg.contains("://") {
                refused.push(format!(
                    "{arg}: an omnix: argument is a link, never a folder"
                ));
            }
            continue;
        }
        let sep = |c: char| c == '/' || c == '\\';
        let mut chars = arg.chars();
        if chars.next().is_some_and(sep) && chars.next().is_some_and(sep) {
            refused.push(format!("{arg}: a network or device path is not opened"));
            continue;
        }
        let path = std::path::absolute(cwd.join(arg)).unwrap_or_else(|_| cwd.join(arg));
        if let Err(why) = crate::deeplink::check_folder(&path.to_string_lossy(), cfg!(windows)) {
            refused.push(format!("{arg}: {why}"));
            continue;
        }
        if path.is_dir() {
            folder = Some(path);
            break;
        }
    }
    Launch {
        folder,
        argv,
        refused,
    }
}

/// Appends one stamped line to `<home>/logs/desktop.log` straight from
/// this process, for what happens before (or without) the log redirect: a
/// second launch's own refusals and a handoff that failed.
pub fn log_line(home: &Path, text: &str) {
    let line = format!("{} {text}\n", now_stamp());
    if let Ok(mut log) = LogFile::open(logs_dir(home).join("desktop.log"), LOG_MAX) {
        let _ = log.write(line.as_bytes());
    }
}

/// The handoff file: where the first instance listens and the token a
/// second must present.
#[derive(Serialize, Deserialize)]
struct Handoff {
    port: u16,
    token: String,
    pid: u32,
}

/// The line a second launch sends.
#[derive(Serialize, Deserialize)]
struct Wire {
    token: String,
    #[serde(flatten)]
    launch: Launch,
}

pub enum Claim {
    /// This process holds the home: it runs the app.
    Primary(Primary),
    /// Another app holds it: hand off and exit.
    Secondary,
}

pub struct Primary {
    lock: File,
    listener: TcpListener,
    token: String,
}

/// Takes the home's instance lock, or reports that another app holds it.
pub fn claim(home: &Path) -> std::io::Result<Claim> {
    std::fs::create_dir_all(home)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(LOCK))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(Claim::Secondary),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    // Past the lock, a failure lets go of it before it is reported, so the
    // caller exits with the home free rather than running unlocked.
    let listen = || -> std::io::Result<(TcpListener, String)> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let token = crate::desk::secret();
        let body = Handoff {
            port: listener.local_addr()?.port(),
            token: token.clone(),
            pid: std::process::id(),
        };
        write_private(&home.join(HANDOFF), &serde_json::to_vec(&body)?)?;
        Ok((listener, token))
    };
    match listen() {
        Ok((listener, token)) => Ok(Claim::Primary(Primary {
            lock,
            listener,
            token,
        })),
        Err(e) => {
            let _ = lock.unlock();
            Err(e)
        }
    }
}

/// Writes `bytes` to `path` atomically, through a temporary file beside it
/// that only the user may read on Unix (0o600, as `serve.json` is), then a
/// rename over the old file.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Whether the caller on `stream` is a confined command (or cannot be
/// identified), which the listener refuses as `omnix serve` does. Per
/// platform: on Windows the restricted token confines writes only
/// (`windows.rs`), so a confined command can read the handoff file's token
/// and this refusal is the only fence; on Linux and macOS the file is
/// hidden from the command (bwrap or Landlock, Seatbelt; it is in the
/// server's hidden list as `omnix::tools::sandbox::DESKTOP_HANDOFF_FILE`)
/// and nothing is refused here.
fn confined(stream: &TcpStream) -> bool {
    #[cfg(windows)]
    {
        let (Ok(server), Ok(client)) = (stream.local_addr(), stream.peer_addr()) else {
            return true;
        };
        !matches!(
            omnix::tools::sandbox::windows::confined_peer(server, client),
            Ok(false)
        )
    }
    #[cfg(not(windows))]
    {
        let _ = stream;
        false
    }
}

impl Primary {
    /// Answers second launches on its own thread for the app's life, the
    /// lock held by that thread; `on_launch` runs for each one whose token
    /// matched, and its answer goes back: `ok`, or `refused: <why>`, which
    /// the second launch logs.
    pub fn serve(self, on_launch: impl Fn(Launch) -> Result<(), String> + Send + 'static) {
        std::thread::spawn(move || {
            let _held = self.lock;
            for stream in self.listener.incoming() {
                let Ok(stream) = stream else { continue };
                if confined(&stream) {
                    eprintln!("a handoff from a confined or unknown caller was refused");
                    continue;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let Some(launch) = read_handoff(BufReader::new(&stream), &self.token) else {
                    continue;
                };
                let reply = match on_launch(launch) {
                    Ok(()) => "ok\n".to_string(),
                    Err(why) => format!("refused: {}\n", why.replace('\n', " ")),
                };
                let _ = (&stream).write_all(reply.as_bytes());
            }
        });
    }
}

/// One handoff line from `reader`: the launch when the token is this run's,
/// compared in constant time, else nothing.
pub fn read_handoff(reader: impl BufRead, token: &str) -> Option<Launch> {
    let mut line = String::new();
    reader.take(HANDOFF_MAX).read_line(&mut line).ok()?;
    let wire: Wire = serde_json::from_str(line.trim()).ok()?;
    let (a, b) = (wire.token.as_bytes(), token.as_bytes());
    let same = a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0;
    same.then_some(wire.launch)
}

/// Sends `launch` over `stream` and waits for the first instance's `ok`.
pub fn send_handoff(
    mut stream: impl Read + Write,
    token: &str,
    launch: &Launch,
) -> std::io::Result<()> {
    let wire = Wire {
        token: token.to_string(),
        launch: launch.clone(),
    };
    let mut line = serde_json::to_vec(&wire)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream).take(1024).read_line(&mut reply)?;
    match reply.trim() {
        "ok" => Ok(()),
        // An answer, not a failure to reach the app: never retried.
        refused if refused.starts_with("refused: ") => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("the running app {refused}"),
        )),
        _ => Err(std::io::Error::other(
            "the running app did not take the launch",
        )),
    }
}

/// A second launch: hands `launch` to the app holding `home`, retrying for
/// up to `within` (a first instance still starting has the lock before its
/// handoff file). On Windows the running app is first allowed to take the
/// foreground, which only the process the user just launched may grant.
pub fn hand_off(home: &Path, launch: &Launch, within: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + within;
    loop {
        let tried = (|| {
            let text = std::fs::read_to_string(home.join(HANDOFF))?;
            let handoff: Handoff = serde_json::from_str(&text)?;
            allow_foreground(handoff.pid);
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], handoff.port));
            let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            send_handoff(stream, &handoff.token, launch)
        })();
        match tried {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(e),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(windows)]
fn allow_foreground(pid: u32) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(pid: u32) -> i32;
    }
    // SAFETY: takes a plain pid and reads no memory of ours.
    unsafe {
        AllowSetForegroundWindow(pid);
    }
}

#[cfg(not(windows))]
fn allow_foreground(_pid: u32) {}

/// Shows, restores and focuses the main window.
pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// A second launch reaching this app: the window comes forward, an
/// `omnix://` link goes to `deeplink::dispatch`, and a plain folder goes
/// through `deeplink::check_folder` to the same confirm card
/// (`ui/js/links.js`), so nothing opens before the person reads the full
/// path and says Open. The first launch's own argv is the page's to take
/// (`deeplink::deep_link_take`).
///
/// When the argv holds both an `omnix://` link and a folder, the link wins
/// and the folder is ignored. A launch that arrives while the app quits
/// is refused: the second launch gets `refused: is quitting` and logs it.
pub fn on_launch(app: &AppHandle, launch: Launch) -> Result<(), String> {
    eprintln!(
        "a launch came in, argv {:?}, folder {:?}",
        launch.argv, launch.folder
    );
    if app.state::<AppState>().quitting.load(Ordering::SeqCst) {
        eprintln!("the app is quitting; the launch is refused");
        return Err("is quitting; start Omnix again once it has closed".into());
    }
    show_main(app);
    if crate::deeplink::from_argv(launch.argv.clone()).is_some() {
        crate::deeplink::dispatch(app, launch.argv);
    } else if let Some(folder) = launch.folder {
        let payload = crate::deeplink::folder_payload(&folder.to_string_lossy());
        deliver(app, payload);
    }
    Ok(())
}

/// Hands the page one link payload (`omnix://deep-link`), or keeps it until
/// the page has booted and asked `deep_link_take`, so a launch that lands
/// before the page's listener exists, or before its first session list, is
/// not lost or answered "No session".
///
/// Every send happens under the queue's lock, so payloads reach the page
/// in the order they came, a flush of kept ones included. That is safe only
/// while an emit does not block: Tauri's `emit_to` runs the webview's
/// `eval_script`, which returns at once with its `tracing` feature off (as
/// here); with it on, eval waits on the main thread, and a send under this
/// lock from the main thread could deadlock.
pub fn deliver(app: &AppHandle, payload: serde_json::Value) {
    let state = app.state::<AppState>();
    let mut links = state.links.lock().unwrap();
    match links.offer(payload) {
        Offer::Now(payload) => {
            let _ = app.emit_to("main", "omnix://deep-link", payload);
        }
        Offer::Kept => {}
        Offer::Dropped => {
            eprintln!("a launch's link was dropped: {LINKS_KEPT} are already waiting for the page")
        }
    }
}

/// The page has booted (`deep_link_take`): every payload kept meanwhile is
/// sent, in order, and later ones go straight out. Sent under the lock, as
/// [`deliver`] says, safe while `eval_script` does not block (`tracing`
/// off).
pub fn page_ready(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut links = state.links.lock().unwrap();
    for payload in links.open() {
        let _ = app.emit_to("main", "omnix://deep-link", payload);
    }
}

/// The page started loading (a reload): it has no listener until it boots
/// and asks `deep_link_take` again, so links are kept meanwhile.
pub fn page_loading(app: &AppHandle) {
    app.state::<AppState>().links.lock().unwrap().close();
}

/// How many links wait for the page at most; a newer one past that is
/// dropped, and the log says so.
pub const LINKS_KEPT: usize = 32;

/// What [`LinkQueue::offer`] did with a payload.
#[derive(Debug, PartialEq)]
pub enum Offer {
    Now(serde_json::Value),
    Kept,
    Dropped,
}

/// The links a launch delivered, held until the page has booted.
#[derive(Default)]
pub struct LinkQueue {
    open: bool,
    kept: Vec<serde_json::Value>,
}

impl LinkQueue {
    /// Send now while the page listens, else keep it (up to
    /// [`LINKS_KEPT`]), else drop it.
    pub fn offer(&mut self, payload: serde_json::Value) -> Offer {
        if self.open {
            Offer::Now(payload)
        } else if self.kept.len() < LINKS_KEPT {
            self.kept.push(payload);
            Offer::Kept
        } else {
            Offer::Dropped
        }
    }

    /// The page is up: from now on payloads go straight out, and the ones
    /// kept until now are handed back, oldest first, once.
    pub fn open(&mut self) -> Vec<serde_json::Value> {
        self.open = true;
        std::mem::take(&mut self.kept)
    }

    /// The page went away (a reload): keep payloads again until it is up.
    pub fn close(&mut self) {
        self.open = false;
    }
}

/// How long a quit waits for the server it asked to stop.
pub const STOP_BUDGET: Duration = Duration::from_secs(10);

/// Asks a server to stop, then polls `exited` until it has or `budget`
/// runs out; true when it left on its own, false when the caller must kill
/// it (the ask failed, or the server outlived the budget).
pub fn stop_gracefully(
    ask: impl FnOnce() -> bool,
    mut exited: impl FnMut() -> bool,
    budget: Duration,
) -> bool {
    if !ask() {
        return false;
    }
    let deadline = Instant::now() + budget;
    loop {
        if exited() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The quit path for the server this app spawned (never one it found
/// running): `POST /shutdown` to the server `serve.json` names when its
/// pid is the child's, so SessionEnd hooks, the row save and the provider
/// shutdown run, and a kill after [`STOP_BUDGET`] when it is still there.
pub fn stop_server(home: &Path, spawned: &mut Option<crate::client::Spawned>) {
    let Some(mut child) = spawned.take() else {
        return;
    };
    let pid = child.id();
    let ask = || {
        crate::client::read_serve_info(home)
            .ok()
            .flatten()
            .filter(|info| info.pid == pid)
            .and_then(|info| crate::client::Client::new(&info).ok())
            .is_some_and(|client| client.shutdown().is_ok())
    };
    let left = stop_gracefully(ask, || child.exited().is_some(), STOP_BUDGET);
    if !left {
        eprintln!("omnix serve (pid {pid}) did not stop when asked; killing it");
    }
    crate::client::shutdown_spawned_server(home, &mut Some(child));
}

/// What the window says once the supervisor stops restarting.
pub const GAVE_UP: &str = "the server stopped four times in a minute, see the log";

/// How long the restarts the budget counts stay counted.
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// The supervisor's crash budget: three restarts in a minute, after
/// 1, 2 and 4 seconds, then none until a minute has passed since the first.
#[derive(Default)]
pub struct Restarts {
    recent: std::collections::VecDeque<Instant>,
}

impl Restarts {
    /// The wait before the next restart, or `None` when the budget is spent.
    pub fn next(&mut self, now: Instant) -> Option<Duration> {
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= RESTART_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= 3 {
            return None;
        }
        let wait = Duration::from_secs(1 << self.recent.len());
        self.recent.push_back(now);
        Some(wait)
    }
}

/// A server found or started: the connected client takes its address (so
/// every clone already handed out follows it) and a child it spawned is
/// the one quit stops and the supervisor watches, but only while it is the
/// server `serve.json` names: a child whose pid is not that one is killed
/// and never kept, so quit and the supervisor never act on the wrong one.
pub fn adopt(
    state: &AppState,
    connected: crate::client::Client,
    mut child: Option<crate::client::Spawned>,
) {
    if let Some(mut stray) = child.take_if(|c| {
        crate::client::read_serve_info(&state.home)
            .ok()
            .flatten()
            .is_none_or(|info| info.pid != c.id())
    }) {
        eprintln!(
            "omnix serve pid {} is not the server serve.json names; stopped",
            stray.id()
        );
        stray.kill();
    }
    {
        let mut slot = state.client.lock().unwrap();
        match slot.as_ref() {
            Some(client) => client.repoint(&connected),
            None => *slot = Some(connected),
        }
    }
    *state.server_error.lock().unwrap() = None;
    if let Some(child) = child {
        *state.spawned_server.lock().unwrap() = Some(child);
    }
}

/// Watches the server this app spawned for the app's life: an exit the
/// app did not ask for (no quit under way) is restarted after the
/// [`Restarts`] wait; past the budget the window gets [`GAVE_UP`] through
/// `omnix://server` and the sidebar's server banner, whose Retry starts it
/// again (`retry_server`), and that new child is watched in turn.
pub fn supervise(app: AppHandle) {
    std::thread::spawn(move || {
        let mut restarts = Restarts::default();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let state = app.state::<AppState>();
            if state.quitting.load(Ordering::SeqCst) {
                return;
            }
            let exited = {
                let mut slot = state.spawned_server.lock().unwrap();
                let status = slot.as_mut().and_then(crate::client::Spawned::exited);
                // Its tree too: a crash leaves the server's children, and
                // the kill closes the job on Windows and signals the
                // group on Unix.
                if status.is_some()
                    && let Some(mut crashed) = slot.take()
                {
                    crashed.kill();
                }
                status
            };
            let Some(status) = exited else { continue };
            eprintln!("omnix serve exited on its own ({status})");
            loop {
                let Some(wait) = restarts.next(Instant::now()) else {
                    eprintln!("omnix serve is not restarted again: {GAVE_UP}");
                    *state.server_error.lock().unwrap() = Some(GAVE_UP.to_string());
                    let _ = app.emit_to("main", "omnix://server", json!({"error": GAVE_UP}));
                    break;
                };
                std::thread::sleep(wait);
                if state.quitting.load(Ordering::SeqCst) {
                    return;
                }
                match crate::client::ensure_server(&state.home) {
                    Ok((_, connected, child)) => {
                        adopt(&state, connected, child);
                        state.account.lock().unwrap().clear();
                        eprintln!("omnix serve restarted");
                        let _ = app.emit_to("main", "omnix://server", json!({"error": null}));
                        break;
                    }
                    Err(err) => eprintln!("omnix serve did not restart: {err:#}"),
                }
            }
        }
    });
}

/// A log file past this size is rotated before the next write.
pub const LOG_MAX: u64 = 5 * 1024 * 1024;

/// `<home>/logs`, where `desktop.log`, `serve.log` and the launched
/// servers' logs live.
pub fn logs_dir(home: &Path) -> PathBuf {
    home.join("logs")
}

/// An append only log that rotates at `max` bytes and keeps two old
/// generations: `name.log` moves to `name.log.1`, which moves to
/// `name.log.2`, and the oldest is dropped.
pub struct LogFile {
    path: PathBuf,
    max: u64,
    file: File,
    len: u64,
}

impl LogFile {
    pub fn open(path: PathBuf, max: u64) -> std::io::Result<LogFile> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        Ok(LogFile {
            path,
            max,
            file,
            len,
        })
    }

    /// Appends `bytes`, rotating first when they would carry a non empty
    /// file past the cap.
    pub fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.len > 0 && self.len + bytes.len() as u64 > self.max {
            self.rotate()?;
        }
        self.file.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        let older = |n: u32| PathBuf::from(format!("{}.{n}", self.path.display()));
        let _ = std::fs::remove_file(older(2));
        let _ = std::fs::rename(older(1), older(2));
        std::fs::rename(&self.path, older(1))?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = 0;
        Ok(())
    }
}

/// UTC `YYYY-MM-DDTHH:MM:SSZ` for a log line, from the Unix clock.
pub fn timestamp(unix: u64) -> String {
    let (days, secs) = ((unix / 86_400) as i64, unix % 86_400);
    // Howard Hinnant's days to civil date.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn now_stamp() -> String {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    timestamp(unix)
}

/// Copies `reader` into `log` line by line, each stamped with the time,
/// on its own thread until the reader ends.
pub fn pipe_to_log(
    reader: impl Read + Send + 'static,
    log: std::sync::Arc<std::sync::Mutex<LogFile>>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line);
                    let entry = format!("{} {}\n", now_stamp(), text.trim_end());
                    let _ = log.lock().unwrap().write(entry.as_bytes());
                }
            }
        }
    });
}

/// `<home>/logs/serve.log`, shared by every server this app spawns.
pub fn serve_log(home: &Path) -> std::io::Result<std::sync::Arc<std::sync::Mutex<LogFile>>> {
    static LOG: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<LogFile>>> =
        std::sync::OnceLock::new();
    if let Some(log) = LOG.get() {
        return Ok(log.clone());
    }
    let log = std::sync::Arc::new(std::sync::Mutex::new(LogFile::open(
        logs_dir(home).join("serve.log"),
        LOG_MAX,
    )?));
    Ok(LOG.get_or_init(|| log).clone())
}

/// A release build has no console (`windows_subsystem = "windows"`), so
/// its stdout and stderr, every `eprintln!` in the app included, go into a
/// pipe this process reads into `<home>/logs/desktop.log`.
pub fn log_to_file(home: &Path) -> std::io::Result<()> {
    let log = LogFile::open(logs_dir(home).join("desktop.log"), LOG_MAX)?;
    let (reader, writer) = std::io::pipe()?;
    redirect_std(writer)?;
    pipe_to_log(reader, std::sync::Arc::new(std::sync::Mutex::new(log)));
    Ok(())
}

#[cfg(windows)]
fn redirect_std(writer: std::io::PipeWriter) -> std::io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    // The handle is never closed: it is the process's stdout and stderr
    // from here on, which std looks up on every write.
    let handle = writer.into_raw_handle();
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: a valid pipe handle this process owns for its life.
        if unsafe { SetStdHandle(which, handle) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn redirect_std(writer: std::io::PipeWriter) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn dup2(old: i32, new: i32) -> i32;
    }
    for fd in [1, 2] {
        // SAFETY: duplicates a descriptor this process owns onto 1 and 2.
        if unsafe { dup2(writer.as_raw_fd(), fd) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The text a panic leaves in the log: when, where, why, and the stack.
pub fn panic_report(info: &str, backtrace: &str) -> String {
    format!(
        "{} omnix-desktop panicked: {info}\nbacktrace:\n{backtrace}\n",
        now_stamp()
    )
}

/// Writes every panic, with a backtrace, straight to `log` (not through
/// the pipe, whose reader may never run again once the process unwinds).
pub fn install_panic_hook(log: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let report = panic_report(
            &info.to_string(),
            &std::backtrace::Backtrace::force_capture().to_string(),
        );
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log) {
            let _ = file.write_all(report.as_bytes());
        }
        if cfg!(debug_assertions) {
            eprint!("{report}");
        }
    }));
}

/// Help > Open logs folder: the folder in the OS's file manager.
#[tauri::command]
pub async fn open_logs(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let dir = logs_dir(&state.home);
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let opener = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        // The opener hands the folder to the OS and exits on its own
        // (Explorer with status 1 even on success), so its status is not
        // read; the wait reaps it.
        let mut child = omnix::process::command(opener)
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("open {}: {e}", dir.display()))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The per user Run key Windows reads at sign in.
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// `reg.exe`'s arguments that add the app (quoted, its path may hold
/// spaces) to the Run key as `Omnix`, or delete that value.
pub fn run_key_args(enable: bool, exe: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec![
        if enable { "add" } else { "delete" }.into(),
        RUN_KEY.into(),
        "/v".into(),
        "Omnix".into(),
    ];
    if enable {
        args.extend(["/t".into(), "REG_SZ".into(), "/d".into()]);
        args.push(format!("\"{}\"", exe.display()));
    }
    args.push("/f".into());
    args
}

/// Whether `reg query`'s listing of the Run key holds the `Omnix` value:
/// a line whose first word is `Omnix`, whatever the system's language.
fn run_key_lists_omnix(listing: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().next() == Some("Omnix"))
}

/// Start at login: the Run key on Windows, through `reg.exe` so no
/// registry crate is needed. macOS and Linux are not built (a launch agent
/// plist and an XDG autostart file), and say so.
fn set_start_at_login(enable: bool) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("Start at login is built for Windows only so far.".into());
    }
    let reg = |args: Vec<String>| {
        omnix::process::command("reg")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("reg: {e}"))
    };
    // A value that is not there is already what turning it off asks; a
    // delete of one that is there must succeed or say why. The Run key is
    // listed whole, so only a listing without the value counts as off: a
    // query that fails is an error, never "already off".
    if !enable {
        let out = reg(["query", RUN_KEY].map(String::from).into())?;
        if !out.status.success() {
            return Err(format!(
                "the Run key could not be read: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        if !run_key_lists_omnix(&String::from_utf8_lossy(&out.stdout)) {
            return Ok(());
        }
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let out = reg(run_key_args(enable, &exe))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "the Run key was not {}: {}",
            if enable { "written" } else { "removed" },
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Settings > General's two switches, each optional; start at login is
/// written to the OS first, so a refusal leaves the file as it was.
#[tauri::command]
pub async fn set_app_life(
    state: tauri::State<'_, AppState>,
    app_key: String,
    close_to_tray: Option<bool>,
    start_at_login: Option<bool>,
) -> Result<crate::desk::DesktopSettings, String> {
    state.gate.check(&app_key)?;
    let _turn = state.settings_turn.lock().await;
    let mut next = state.desktop.lock().unwrap().clone();
    if let Some(on) = start_at_login {
        tokio::task::spawn_blocking(move || set_start_at_login(on))
            .await
            .map_err(|e| e.to_string())??;
        next.start_at_login = on;
    }
    if let Some(on) = close_to_tray {
        next.close_to_tray = on;
    }
    let (home, saved) = (state.home.clone(), next.clone());
    tokio::task::spawn_blocking(move || saved.save(&home))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not write {}: {e}", crate::desk::FILE))?;
    *state.desktop.lock().unwrap() = next.clone();
    Ok(next)
}

/// The main window's place in physical pixels: its outer position, its
/// inner size, and whether it was maximised (then the place is the one it
/// restores to).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

/// A connected monitor's rectangle, physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// How much of the window's top edge must lie on a screen to count as on
/// it: enough to grab and drag.
const GRAB: i32 = 48;

/// Where a saved window opens: where it was when its top edge still lies on
/// a connected screen (shrunk to fit that screen), else centred on the
/// primary screen (a monitor unplugged since, a resolution lowered).
pub fn place(saved: WindowState, screens: &[Screen], primary: Option<Screen>) -> WindowState {
    let right = |x: i32, w: u32| x.saturating_add(w as i32);
    let holds = |s: &Screen| {
        let overlap = right(saved.x, saved.width).min(right(s.x, s.width)) - saved.x.max(s.x);
        overlap >= GRAB && saved.y >= s.y && saved.y <= right(s.y, s.height) - GRAB
    };
    let fit = |s: &Screen| (saved.width.min(s.width), saved.height.min(s.height));
    if let Some(s) = screens.iter().find(|s| holds(s)) {
        let (width, height) = fit(s);
        return WindowState {
            width,
            height,
            ..saved
        };
    }
    let Some(s) = primary.or_else(|| screens.first().copied()) else {
        return saved;
    };
    let (width, height) = fit(&s);
    WindowState {
        x: s.x + ((s.width - width) / 2) as i32,
        y: s.y + ((s.height - height) / 2) as i32,
        width,
        height,
        maximized: saved.maximized,
    }
}

/// What a move or resize leaves to save: nothing while minimised (Windows
/// parks the window off screen), the last normal place flagged maximised
/// while maximised, else where the window is now.
pub fn observe(
    last: Option<WindowState>,
    (x, y): (i32, i32),
    (width, height): (u32, u32),
    maximized: bool,
    minimized: bool,
) -> Option<WindowState> {
    if minimized {
        return None;
    }
    let now = WindowState {
        x,
        y,
        width,
        height,
        maximized,
    };
    if maximized {
        return Some(last.map_or(now, |l| WindowState {
            maximized: true,
            ..l
        }));
    }
    Some(now)
}

/// Hands `sink` the newest value once `rx` has been quiet for `quiet`, and
/// the last one when the sender goes, until it does.
pub fn debounce<T>(rx: std::sync::mpsc::Receiver<T>, quiet: Duration, mut sink: impl FnMut(T)) {
    use std::sync::mpsc::RecvTimeoutError;
    while let Ok(mut value) = rx.recv() {
        loop {
            match rx.recv_timeout(quiet) {
                Ok(next) => value = next,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return sink(value),
            }
        }
        sink(value);
    }
}

/// How long the window must rest before its place is written.
const WINDOW_QUIET: Duration = Duration::from_millis(500);

/// Puts the main window where `desktop.json` last saw it, then saves every
/// move, resize and maximise, 500 ms after the last, under the settings
/// turn so a Settings save never writes back an older place.
pub fn keep_window_place(app: &AppHandle, window: &tauri::WebviewWindow) {
    let state = app.state::<AppState>();
    let saved = state.desktop.lock().unwrap().window;
    if let Some(saved) = saved {
        let screen = |m: &tauri::Monitor| Screen {
            x: m.position().x,
            y: m.position().y,
            width: m.size().width,
            height: m.size().height,
        };
        let screens: Vec<Screen> = window
            .available_monitors()
            .unwrap_or_default()
            .iter()
            .map(screen)
            .collect();
        let primary = window.primary_monitor().ok().flatten().map(|m| screen(&m));
        let at = place(saved, &screens, primary);
        // Position first, then size: moved onto a monitor of another scale,
        // a size set first would be rescaled by the move.
        let _ = window.set_position(tauri::PhysicalPosition::new(at.x, at.y));
        let _ = window.set_size(tauri::PhysicalSize::new(at.width, at.height));
        if at.maximized {
            let _ = window.maximize();
        }
    }
    // The window starts hidden (`tauri.conf.json`), so it is never seen at
    // the default place before it moves.
    let _ = window.show();
    let (tx, rx) = std::sync::mpsc::channel();
    let saver = app.clone();
    let thread = std::thread::spawn(move || {
        debounce(rx, WINDOW_QUIET, |place: WindowState| {
            let state = saver.state::<AppState>();
            let _turn = state.settings_turn.blocking_lock();
            let settings = {
                let mut desktop = state.desktop.lock().unwrap();
                desktop.window = Some(place);
                desktop.clone()
            };
            if let Err(e) = settings.save(&state.home) {
                eprintln!("the window's place was not saved: {e}");
            }
        })
    });
    *state.window_saver.lock().unwrap() = Some((tx, thread));
    let last = std::sync::Mutex::new(saved);
    let watched = window.clone();
    let app = app.clone();
    window.on_window_event(move |event| {
        if !matches!(
            event,
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_)
        ) {
            return;
        }
        let (Ok(pos), Ok(size)) = (watched.outer_position(), watched.inner_size()) else {
            return;
        };
        let mut last = last.lock().unwrap();
        let next = observe(
            *last,
            (pos.x, pos.y),
            (size.width, size.height),
            watched.is_maximized().unwrap_or(false),
            watched.is_minimized().unwrap_or(false),
        );
        if let Some(next) = next
            && Some(next) != *last
        {
            *last = Some(next);
            if let Some((tx, _)) = app
                .state::<AppState>()
                .window_saver
                .lock()
                .unwrap()
                .as_ref()
            {
                let _ = tx.send(next);
            }
        }
    });
}

/// On quit: the place still waiting out its 500 ms is written now, and the
/// saver has finished before the app exits.
pub fn flush_window_place(state: &AppState) {
    let saver = state.window_saver.lock().unwrap().take();
    if let Some((tx, thread)) = saver {
        drop(tx);
        let _ = thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Screen = Screen {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    const LEFT: Screen = Screen {
        x: -1280,
        y: 0,
        width: 1280,
        height: 1024,
    };

    fn at(x: i32, y: i32, width: u32, height: u32) -> WindowState {
        WindowState {
            x,
            y,
            width,
            height,
            maximized: false,
        }
    }

    #[test]
    fn close_to_tray_and_start_at_login_are_off_until_set() {
        let home = tempfile::tempdir().unwrap();
        let fresh = crate::desk::DesktopSettings::load(home.path());
        assert!(!fresh.close_to_tray && !fresh.start_at_login);
        std::fs::write(
            home.path().join(crate::desk::FILE),
            r#"{"close_to_tray": true}"#,
        )
        .unwrap();
        let set = crate::desk::DesktopSettings::load(home.path());
        assert!(set.close_to_tray && !set.start_at_login);
    }

    /// A link a second launch delivers before the page has
    /// booted is kept, in order, and sent once the page asks
    /// `deep_link_take`; after that each goes straight out.
    #[test]
    fn links_before_the_page_boots_are_kept_and_sent_once_it_does() {
        let mut queue = LinkQueue::default();
        assert_eq!(queue.offer(json!({"n": 1})), Offer::Kept);
        assert_eq!(queue.offer(json!({"n": 2})), Offer::Kept);
        assert_eq!(queue.open(), vec![json!({"n": 1}), json!({"n": 2})]);
        assert_eq!(queue.open(), Vec::<serde_json::Value>::new(), "once");
        assert_eq!(queue.offer(json!({"n": 3})), Offer::Now(json!({"n": 3})));
    }

    /// A reload closes the queue until the page boots
    /// again, and at most [`LINKS_KEPT`] wait, a newer one dropped.
    #[test]
    fn a_reload_keeps_links_again_and_the_queue_is_capped() {
        let mut queue = LinkQueue::default();
        queue.open();
        queue.close();
        assert_eq!(queue.offer(json!({"n": 0})), Offer::Kept, "no listener");
        for n in 1..LINKS_KEPT {
            assert_eq!(queue.offer(json!({ "n": n })), Offer::Kept);
        }
        assert_eq!(queue.offer(json!({"n": "late"})), Offer::Dropped);
        let kept = queue.open();
        assert_eq!(kept.len(), LINKS_KEPT);
        assert_eq!(kept[0], json!({"n": 0}), "oldest first, newest dropped");
    }

    /// An app that refuses a launch (it is quitting) says
    /// so, and the second launch gets the reason as an error at once.
    #[test]
    fn a_refused_launch_is_an_error_the_second_launch_logs() {
        let home = tempfile::tempdir().unwrap();
        let Claim::Primary(first) = claim(home.path()).unwrap() else {
            panic!("the first claim holds the home");
        };
        first.serve(|_| Err("is quitting".into()));
        let start = Instant::now();
        let err = hand_off(home.path(), &Launch::default(), Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("refused: is quitting"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "never retried");
    }

    #[test]
    fn only_a_listing_with_the_omnix_value_counts_as_on() {
        let on = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    Other    REG_SZ    x\r\n    Omnix    REG_SZ    \"C:\\a.exe\"\r\n";
        assert!(run_key_lists_omnix(on));
        let off = "\r\nHKEY_CURRENT_USER\\...\\Run\r\n    OmnixOld    REG_SZ    x\r\n";
        assert!(!run_key_lists_omnix(off));
        assert!(!run_key_lists_omnix(""));
    }

    /// An `omnix:` argument without `//` is refused as a
    /// folder (it would resolve lexically into a real one), as is a network
    /// path, before anything touches the disk; both are named for the log.
    #[test]
    fn an_omnix_or_network_argument_is_never_a_folder() {
        let cwd = tempfile::tempdir().unwrap();
        for arg in [
            "omnix:/../../../Users/Public",
            "OMNIX:..",
            r"\\server\share",
            "//server/share",
        ] {
            let launch = launch_from_args(["omnix-desktop", arg].map(String::from), cwd.path());
            assert_eq!(launch.folder, None, "{arg}");
            assert_eq!(launch.refused.len(), 1, "{arg}");
            assert!(launch.refused[0].starts_with(arg), "{arg}");
        }
        let link = launch_from_args(
            ["omnix-desktop", "omnix://session/s1"].map(String::from),
            cwd.path(),
        );
        assert!(link.refused.is_empty(), "a real link is deeplink's");
    }

    #[test]
    fn a_line_logged_before_the_redirect_lands_in_desktop_log() {
        let home = tempfile::tempdir().unwrap();
        log_line(home.path(), "the running Omnix did not take this launch");
        let text = std::fs::read_to_string(home.path().join("logs/desktop.log")).unwrap();
        assert!(
            text.ends_with("Z the running Omnix did not take this launch\n"),
            "{text}"
        );
    }

    #[test]
    fn the_run_key_names_the_app_quoted_and_a_removal_names_only_the_value() {
        let exe = Path::new(r"C:\Program Files\Omnix\omnix-desktop.exe");
        assert_eq!(
            run_key_args(true, exe),
            [
                "add",
                RUN_KEY,
                "/v",
                "Omnix",
                "/t",
                "REG_SZ",
                "/d",
                r#""C:\Program Files\Omnix\omnix-desktop.exe""#,
                "/f"
            ]
        );
        assert_eq!(
            run_key_args(false, exe),
            ["delete", RUN_KEY, "/v", "Omnix", "/f"]
        );
    }

    #[test]
    fn a_window_on_a_connected_screen_opens_where_it_was() {
        let saved = at(-1000, 100, 900, 700);
        assert_eq!(place(saved, &[PRIMARY, LEFT], Some(PRIMARY)), saved);
        let too_big = at(10, 10, 2500, 1400);
        assert_eq!(
            place(too_big, &[PRIMARY], Some(PRIMARY)),
            at(10, 10, 1920, 1080),
            "shrunk to its screen"
        );
    }

    #[test]
    fn a_window_off_every_screen_opens_centred_on_the_primary() {
        let unplugged = WindowState {
            maximized: true,
            ..at(-1000, 100, 900, 700)
        };
        let placed = place(unplugged, &[PRIMARY], Some(PRIMARY));
        assert_eq!(
            placed,
            WindowState {
                maximized: true,
                ..at(510, 190, 900, 700)
            }
        );
        // A sliver showing, or the title bar above the screen's top, is off.
        assert_eq!(
            place(at(1900, 100, 900, 700), &[PRIMARY], Some(PRIMARY)).x,
            510
        );
        assert_eq!(
            place(at(100, -50, 900, 700), &[PRIMARY], Some(PRIMARY)).x,
            510
        );
        assert_eq!(
            place(at(100, 1060, 900, 700), &[PRIMARY], Some(PRIMARY)).x,
            510
        );
        // No primary reported: the first screen.
        assert_eq!(
            place(at(5000, 5000, 900, 700), &[LEFT], None).x,
            -1280 + 190
        );
    }

    #[test]
    fn maximised_keeps_the_normal_place_and_minimised_saves_nothing() {
        let normal = at(100, 100, 900, 700);
        assert_eq!(
            observe(None, (100, 100), (900, 700), false, false),
            Some(normal)
        );
        assert_eq!(
            observe(Some(normal), (-8, -8), (1920, 1040), true, false),
            Some(WindowState {
                maximized: true,
                ..normal
            })
        );
        assert_eq!(
            observe(Some(normal), (-32000, -32000), (160, 28), false, true),
            None
        );
    }

    #[test]
    fn a_burst_of_moves_is_saved_once_after_it_rests() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (saved_tx, saved_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            debounce(rx, Duration::from_millis(100), |v| {
                saved_tx.send(v).unwrap()
            })
        });
        for v in 0..5 {
            tx.send(v).unwrap();
        }
        assert_eq!(saved_rx.recv_timeout(Duration::from_secs(2)), Ok(4));
        assert!(
            saved_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "once"
        );
        tx.send(9).unwrap();
        drop(tx);
        assert_eq!(saved_rx.recv_timeout(Duration::from_secs(2)), Ok(9));
    }

    #[test]
    fn a_log_rotates_at_its_cap_and_keeps_two_old_generations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("desktop.log");
        let mut log = LogFile::open(path.clone(), 10).unwrap();
        for chunk in ["aaaaaa\n", "bbbbbb\n", "cccccc\n", "dddddd\n"] {
            log.write(chunk.as_bytes()).unwrap();
        }
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(&path), "dddddd\n");
        assert_eq!(read(&dir.path().join("logs/desktop.log.1")), "cccccc\n");
        assert_eq!(read(&dir.path().join("logs/desktop.log.2")), "bbbbbb\n");
        assert!(!dir.path().join("logs/desktop.log.3").exists());
        drop(log);
        let mut reopened = LogFile::open(path.clone(), 10).unwrap();
        reopened.write(b"e\n").unwrap();
        assert_eq!(read(&path), "dddddd\ne\n", "a reopen appends");
    }

    #[test]
    fn a_pipe_lands_in_the_log_line_by_line_with_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve.log");
        let log = std::sync::Arc::new(std::sync::Mutex::new(
            LogFile::open(path.clone(), LOG_MAX).unwrap(),
        ));
        let (reader, mut writer) = std::io::pipe().unwrap();
        pipe_to_log(reader, log);
        writer
            .write_all(b"omnix serve listening\nsecond\n")
            .unwrap();
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(5);
        let text = loop {
            let text = std::fs::read_to_string(&path).unwrap();
            if text.lines().count() == 2 || Instant::now() > deadline {
                break text;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].ends_with("Z omnix serve listening"), "{text}");
        assert!(lines[1].ends_with("Z second"), "{text}");
    }

    #[test]
    fn a_timestamp_is_utc_iso() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(1_790_985_600 + 3_723), "2026-10-03T01:02:03Z");
        assert_eq!(timestamp(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn a_panic_is_written_to_the_log_with_a_backtrace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("desktop.log");
        let previous = std::panic::take_hook();
        install_panic_hook(path.clone());
        let _ = std::thread::spawn(|| panic!("the planted panic")).join();
        std::panic::set_hook(previous);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("omnix-desktop panicked"), "{text}");
        assert!(text.contains("the planted panic"), "{text}");
        assert!(text.contains("backtrace:\n"), "{text}");
    }

    #[test]
    fn restarts_wait_one_two_four_seconds_then_stop_for_the_minute() {
        let mut restarts = Restarts::default();
        let t0 = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(restarts.next(t0), Some(s(1)));
        assert_eq!(restarts.next(t0 + s(2)), Some(s(2)));
        assert_eq!(restarts.next(t0 + s(5)), Some(s(4)));
        assert_eq!(
            restarts.next(t0 + s(10)),
            None,
            "the fourth stop in a minute"
        );
        assert!(
            GAVE_UP.contains("four times"),
            "the banner counts the stops it saw"
        );
        assert_eq!(restarts.next(t0 + s(59)), None);
        assert_eq!(
            restarts.next(t0 + s(60)),
            Some(s(4)),
            "the first restart has aged out, two are still counted"
        );
        assert_eq!(restarts.next(t0 + s(200)), Some(s(1)), "all aged out");
    }

    /// A child is kept only while serve.json names its pid.
    #[test]
    fn a_child_that_is_not_the_named_server_is_stopped_never_kept() {
        let home = tempfile::tempdir().unwrap();
        let state = AppState::new(home.path().to_path_buf());
        let spawn = crate::client::tests::spawn_long_lived_child;
        let client = || {
            crate::client::Client::new(&crate::client::ServeInfo {
                port: 1,
                token: "t".into(),
                pid: 1,
            })
            .unwrap()
        };
        let write = |pid: u32| {
            std::fs::write(
                home.path().join("serve.json"),
                format!(r#"{{"port": 1, "token": "t", "pid": {pid}}}"#),
            )
            .unwrap()
        };
        let stray = spawn();
        write(stray.id() + 1);
        adopt(&state, client(), Some(stray));
        assert!(state.spawned_server.lock().unwrap().is_none());

        let ours = spawn();
        write(ours.id());
        adopt(&state, client(), Some(ours));
        let mut kept = state.spawned_server.lock().unwrap().take().unwrap();
        assert!(kept.exited().is_none(), "still running");
        kept.kill();
    }

    #[test]
    fn adopting_a_restarted_server_repoints_the_client_already_held() {
        let state = AppState::new(std::env::temp_dir());
        let info = |port| crate::client::ServeInfo {
            port,
            token: "t".into(),
            pid: 1,
        };
        let first = crate::client::Client::new(&info(1)).unwrap();
        adopt(&state, first.clone(), None);
        *state.server_error.lock().unwrap() = Some(GAVE_UP.into());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let body = r#"{"version":"restarted"}"#;
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        adopt(
            &state,
            crate::client::Client::new(&info(port)).unwrap(),
            None,
        );
        assert_eq!(first.health_full().unwrap()["version"], "restarted");
        assert!(state.server_error.lock().unwrap().is_none());
    }

    #[test]
    fn no_lifecycle_command_blocks_the_main_thread() {
        assert_eq!(
            crate::commands::sync_commands_that_block(include_str!("lifecycle.rs")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_server_that_leaves_when_asked_is_never_killed() {
        let mut polls = 0;
        let left = stop_gracefully(
            || true,
            || {
                polls += 1;
                polls == 3
            },
            Duration::from_secs(3),
        );
        assert!(left);
        assert_eq!(polls, 3);
    }

    #[test]
    fn a_server_that_stays_past_the_budget_or_refuses_the_ask_is_killed() {
        let start = Instant::now();
        assert!(!stop_gracefully(
            || true,
            || false,
            Duration::from_millis(200)
        ));
        assert!(start.elapsed() >= Duration::from_millis(200));
        let mut polled = false;
        assert!(!stop_gracefully(
            || false,
            || {
                polled = true;
                true
            },
            Duration::from_secs(3)
        ));
        assert!(!polled, "a refused ask kills at once");
    }

    #[test]
    fn a_launch_names_the_first_existing_folder_made_absolute() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join("repo")).unwrap();
        let args = ["omnix-desktop", "--flag", "missing", "repo", "other"].map(String::from);
        let launch = launch_from_args(args, cwd.path());
        assert_eq!(launch.folder, Some(cwd.path().join("repo")));
        let none = launch_from_args(["omnix-desktop".to_string()], cwd.path());
        assert_eq!(none.folder, None);
        let dotted = launch_from_args(
            ["omnix-desktop", "repo/../repo"].map(String::from),
            cwd.path(),
        );
        assert!(dotted.folder.is_some(), "a launch's own path is resolved");
    }

    /// A fake transport: what was written, and a canned reply to read.
    struct Fake {
        reply: std::io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }
    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reply.read(buf)
        }
    }
    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.sent.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    /// A plain folder from a launch goes
    /// through `deeplink::check_folder`, so a network path in any mix of
    /// separators, a `..` segment, a relative path or a missing folder is
    /// refused, and only a full local existing folder reaches the card.
    #[test]
    fn only_a_full_local_existing_folder_is_offered() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let text = repo.display().to_string();
        assert_eq!(
            crate::deeplink::folder_payload(&text),
            json!({"kind": "open", "folder": text, "source": "launch"})
        );
        let refused = |p: &str| crate::deeplink::folder_payload(p)["kind"] == "refused";
        for unc in [
            r"\\server\share",
            "//server/share",
            r"\/server\share",
            r"/\server/share",
            r"\\?\C:\Windows",
            r"\\.\pipe\x",
        ] {
            assert!(refused(unc), "{unc}");
        }
        assert!(refused("repo"), "relative");
        let up = format!("{text}{}..{}repo", std::path::MAIN_SEPARATOR, '/');
        assert!(refused(&up), "{up}");
        assert!(refused(&dir.path().join("missing").display().to_string()));
    }

    /// The handoff carries the launch's argv whole, so an `omnix://` link
    /// reaches the first app as it was typed.
    #[test]
    fn a_launch_keeps_its_argv_beside_the_folder() {
        let cwd = tempfile::tempdir().unwrap();
        let args = ["omnix-desktop", "omnix://session/abc"].map(String::from);
        let launch = launch_from_args(args.clone(), cwd.path());
        assert_eq!(launch.folder, None);
        assert_eq!(launch.argv, args);
        let mut fake = Fake {
            reply: std::io::Cursor::new(b"ok\n".to_vec()),
            sent: Vec::new(),
        };
        send_handoff(&mut fake, "t", &launch).unwrap();
        assert_eq!(read_handoff(fake.sent.as_slice(), "t"), Some(launch));
    }

    /// The handoff file is written whole through a rename,
    /// owner only on Unix, with no temporary left behind.
    #[test]
    fn the_handoff_file_is_written_atomically_and_private() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(HANDOFF);
        write_private(&path, b"{\"a\":1}").unwrap();
        write_private(&path, b"{\"b\":2}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"b\":2}");
        let names: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [HANDOFF]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_handoff_carries_the_folder_and_only_the_right_token_is_taken() {
        let launch = Launch {
            folder: Some(PathBuf::from("/work/repo")),
            ..Launch::default()
        };
        let mut fake = Fake {
            reply: std::io::Cursor::new(b"ok\n".to_vec()),
            sent: Vec::new(),
        };
        send_handoff(&mut fake, "t0k", &launch).unwrap();
        assert_eq!(
            read_handoff(fake.sent.as_slice(), "t0k"),
            Some(launch.clone())
        );
        assert_eq!(read_handoff(fake.sent.as_slice(), "t0K"), None);
        assert_eq!(read_handoff(&b"not json\n"[..], "t0k"), None);

        let mut refused = Fake {
            reply: std::io::Cursor::new(Vec::new()),
            sent: Vec::new(),
        };
        assert!(send_handoff(&mut refused, "t0k", &launch).is_err());
    }

    #[test]
    fn a_second_claim_on_the_same_home_hands_its_folder_to_the_first() {
        let home = tempfile::tempdir().unwrap();
        let Claim::Primary(first) = claim(home.path()).unwrap() else {
            panic!("the first claim holds the home");
        };
        assert!(matches!(claim(home.path()).unwrap(), Claim::Secondary));
        let (tx, rx) = std::sync::mpsc::channel();
        first.serve(move |launch| {
            let _ = tx.send(launch);
            Ok(())
        });
        let launch = Launch {
            folder: Some(home.path().to_path_buf()),
            ..Launch::default()
        };
        hand_off(home.path(), &launch, Duration::from_secs(5)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), launch);
        assert!(
            matches!(claim(home.path()).unwrap(), Claim::Secondary),
            "the lock stays held while the first serves"
        );
    }
}

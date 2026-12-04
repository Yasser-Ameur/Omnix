//! The terminal client (`docs/omnix.md` 4.11): `omnix` with no arguments
//! opens this over the server it starts if none is running. Inline
//! viewport, keyboard only, readable at 80 by 24, Windows Terminal first.

pub mod agents;
mod app;
mod approval;
pub(crate) mod client;
pub mod dictation;
mod files;
pub mod goals;
mod history;
mod input;
mod keys;
mod links;
mod markdown;
pub(crate) mod mods;
mod notify;
mod overlays;
#[cfg(test)]
mod parity_tests;
mod resume_warning;
mod rewind;
mod search;
mod sessions;
mod shell;
mod slash;
mod status;
mod transcript;
mod ultrathink;
mod welcome;
mod wording;
mod working;

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{self, Event};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::Viewport;
use ratatui::backend::CrosstermBackend;
use serde_json::Value;

use app::{App, Command, RewindPicker};
use client::{Client, Gone, Sent, SseEvent};
use dictation::DictationController;
use transcript::ServerEvent;

/// Opens the terminal client against `home`'s server, spawning
/// `omnix serve` first if `~/.omnix/serve.json` is missing or unhealthy,
/// then opens a fresh `chat` capability session in the client's own
/// working directory (the welcome box, `@` files,
/// `!` lines and the model's tools all read the same folder).
pub fn run(home: &Path) -> Result<()> {
    let (_info, http_client) = client::ensure_server(home)?;
    let cwd = std::env::current_dir().ok();
    let session_id = http_client
        .create_session("chat", cwd.as_deref().and_then(Path::to_str))
        .context("open a session with `omnix serve`")?;
    let mut app = App::new(session_id.clone(), detect_utf8(), dictation_key(home));
    if let Some(cwd) = cwd {
        app.set_cwd(cwd);
    }
    let feed = follow(http_client.clone(), session_id.clone(), 0);
    open(home, http_client, app, session_id, feed)
}

/// `omnix resume <id>` (`docs/omnix.md` 4.11): opens the terminal already
/// attached to an existing session instead of creating a fresh one, through
/// the same `resume` an in-session `/resume <id>` uses. Fails loudly, before
/// raw mode or the terminal are ever touched, when `id` names no session, so
/// an unknown id is a plain error line on stderr here rather than the
/// one-line status error `/resume` shows mid-session (there is no status
/// line yet to show it on).
pub fn run_resume(home: &Path, id: &str) -> Result<()> {
    let (_info, http_client) = client::ensure_server(home)?;
    let mut app = App::new(id.to_string(), detect_utf8(), dictation_key(home));
    let feed = resume(&mut app, &http_client, id).with_context(|| format!("resume `{id}`"))?;
    open(home, http_client, app, id.to_string(), feed)
}

/// `[dictation] key` (4.13), read once from `home`'s config so both entry
/// points build their `App` with it; kept out of `open` so `open` never
/// touches the config file `/resume` mid-session has no reason to reread.
fn dictation_key(home: &Path) -> crossterm::event::KeyCode {
    let cfg = crate::config::Config::load(home).unwrap_or_default();
    dictation::parse_dictation_key(&cfg.dictation.key)
}

/// The process environment, for the terminal capability checks.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The shared tail of `run` and `run_resume`: starts the terminal and runs
/// the event loop over an already built, already attached `app`.
fn open(
    home: &Path,
    http_client: Client,
    mut app: App,
    session_id: String,
    feed: Feed,
) -> Result<()> {
    let cfg = crate::config::Config::load(home).unwrap_or_default();
    let mut dictation_controller = DictationController::from_config(&cfg);
    app.history = history::History::load(home);
    app.notify_on = notify::enabled(home);
    app.osc8 = links::takes_osc8(&env_var);

    enable_raw_mode()?;
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: Viewport::Inline(12),
        },
    )?;

    refresh_routes(&mut app, &http_client, &session_id);
    let fire = firehose(http_client.clone());
    let mut ctx = Loop {
        home: home.to_path_buf(),
        client: http_client,
        session_id,
        feed,
        fire,
        children: HashMap::new(),
        shells: HashMap::new(),
        shell_cancel: None,
        shell_done: mpsc::channel(),
        sent: mpsc::channel(),
        lines: mpsc::channel(),
        osc777: notify::takes_osc777(&env_var),
    };
    let result = event_loop(&mut app, &mut terminal, &mut ctx, &mut dictation_controller);
    ctx.close_shells();

    disable_raw_mode()?;
    result
}

/// Applies the paged log's items to `app` through the same `(event,
/// data)` shape the live stream uses (`client::log_item_to_event`), so the
/// transcript and status line show a resumed session's history, its model
/// and cost so far included, the moment it attaches (`docs/omnix.md`
/// 4.11). A replay is not live: its approvals notify no one and its turn
/// ends send no queue. Returns the last `seq` applied, where the stream
/// picks up.
fn prime_from_items(app: &mut App, items: &[serde_json::Value]) -> u64 {
    let mut last = 0;
    app.live = false;
    for item in items {
        let event = client::log_item_to_event(item);
        last = event.id.unwrap_or(last);
        if let Some(parsed) = ServerEvent::parse(&event.event, &event.data) {
            app.on_server_event(&parsed);
        }
        if let Some(side) = sessions::Side::parse(&event.event, &event.data) {
            app.on_side(&side);
        }
    }
    app.live = true;
    last
}

/// A session's events on a channel the render loop drains every frame,
/// fed by a thread that follows the stream; dropping it (a `/resume` or a
/// fork replacing it) stops the thread at its next reconnect.
struct Feed {
    rx: mpsc::Receiver<ServerEvent>,
    /// What the stream carries beside the transcript.
    side: mpsc::Receiver<sessions::Side>,
    alive: Arc<AtomicBool>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

/// How long the follower waits before reconnecting a dropped stream, the
/// desktop's backoff: 1 s doubling to 30 s, back to 1 s once a frame comes.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Hands on one frame off the stream, keeping `last` the
/// newest `seq` drawn: an item at or below it is one already drawn (a
/// reconnect's overlap) and is dropped; a `stream.lagged {from, to}` is
/// replaced by the gap read from the paged log (`read_gap(from, to)`), so
/// nothing the slow reader missed is lost. A failed gap read is tried again
/// after `pause(backoff)` (1 s doubling to 30 s), and `last` never moves
/// past the gap meanwhile; `pause` returning false (the
/// feed was dropped) gives up with `None`. Everything else (the header, a
/// keep-alive) passes as it came.
fn deliver(
    last: &mut u64,
    event: SseEvent,
    read_gap: &mut dyn FnMut(u64, u64) -> Result<Vec<serde_json::Value>>,
    pause: &mut dyn FnMut(Duration) -> bool,
) -> Option<Vec<SseEvent>> {
    if event.event == "stream.lagged" {
        let gap: serde_json::Value = serde_json::from_str(&event.data).unwrap_or_default();
        let from = gap["from"].as_u64().unwrap_or(*last);
        let to = gap["to"].as_u64().unwrap_or(from);
        let mut backoff = RECONNECT_MIN;
        let items = loop {
            match read_gap(from.min(*last), to) {
                Ok(items) => break items,
                Err(_) if pause(backoff) => backoff = (backoff * 2).min(RECONNECT_MAX),
                Err(_) => return None,
            }
        };
        return Some(
            items
                .iter()
                .map(client::log_item_to_event)
                .filter(|e| match e.id {
                    Some(seq) if seq > *last => {
                        *last = seq;
                        true
                    }
                    _ => false,
                })
                .collect(),
        );
    }
    Some(match event.id {
        Some(seq) if seq <= *last => Vec::new(),
        Some(seq) => {
            *last = seq;
            vec![event]
        }
        None => vec![event],
    })
}

/// Follows `session_id`'s stream from after `after` on its own thread:
/// the stream is opened with `Last-Event-ID` set to the last `seq` drawn,
/// on the first connection and on every reconnect after a drop, so a
/// network hiccup neither loses nor repeats an item. Stops when the feed is
/// dropped or the session is gone (404).
fn follow(client: Client, session_id: String, after: u64) -> Feed {
    let (tx, rx) = mpsc::channel::<ServerEvent>();
    let (side_tx, side) = mpsc::channel::<sessions::Side>();
    let alive = Arc::new(AtomicBool::new(true));
    let running = alive.clone();
    std::thread::spawn(move || {
        let mut last = after;
        let mut backoff = RECONNECT_MIN;
        while running.load(Ordering::Relaxed) {
            match client.open_events(&session_id, last) {
                Ok(mut reader) => {
                    while let Ok(Some(event)) = reader.next_event() {
                        // A dropped feed's thread ends at the next frame,
                        // the server's 15 s keep-alive at the latest.
                        if !running.load(Ordering::Relaxed) {
                            return;
                        }
                        backoff = RECONNECT_MIN;
                        let mut read_gap =
                            |from: u64, to: u64| client.read_log(&session_id, from, Some(to));
                        let mut pause = |wait: Duration| {
                            std::thread::sleep(wait);
                            running.load(Ordering::Relaxed)
                        };
                        let Some(events) = deliver(&mut last, event, &mut read_gap, &mut pause)
                        else {
                            return;
                        };
                        for event in events {
                            // A turn's end or an ask this
                            // client drew is read, for every client.
                            if let Some(seq) = event.id
                                && matches!(event.event.as_str(), "turn.done" | "approval.needed")
                            {
                                mark_read(&client, &session_id, seq);
                            }
                            if let Some(side) = sessions::Side::parse(&event.event, &event.data) {
                                let _ = side_tx.send(side);
                            }
                            if let Some(parsed) = ServerEvent::parse(&event.event, &event.data)
                                && tx.send(parsed).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
                Err(e) if e.is::<Gone>() => return,
                Err(_) => {}
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    });
    Feed { rx, side, alive }
}

/// `POST /sessions/{id}/read`: the session read up to
/// `seq`; a failure leaves it unread, never stops the client.
fn mark_read(client: &Client, id: &str, seq: u64) {
    let _ = client.call(
        "POST",
        &format!("/sessions/{id}/read"),
        Some(&serde_json::json!({"seq": seq})),
    );
}

/// A flag route's or the wait's answer as the line it reads.
/// `/compact idle [on|off]`: the switch's state, or the
/// new one written through `POST /settings/compact`.
/// `/status`'s line: the session's row as `app::status_text` reads it, then
/// the doctor's last run folder sweep.
fn status_answer(client: &Client, session_id: &str, route: Option<&str>) -> String {
    let row = client
        .list_sessions()
        .map(|rows| rows.into_iter().find(|r| r["id"] == session_id));
    let sweep = match client.call("GET", "/doctor", None) {
        Ok((200, body)) => format!("\n{}", sessions::retention_line(&body["retention"])),
        _ => String::new(),
    };
    match row {
        Ok(Some(row)) => app::status_text(&row, route) + &sweep,
        Ok(None) => format!("status: no session {session_id}"),
        Err(e) => format!("status: {e:#}"),
    }
}

/// Runs `answer` on a thread of its own and sends its line to the loop's
/// `lines` channel (`/status`, `/compact idle`), which `take_lines` puts
/// on the status line.
fn on_a_thread(done: mpsc::Sender<String>, answer: impl FnOnce() -> String + Send + 'static) {
    std::thread::spawn(move || {
        let _ = done.send(answer());
    });
}

/// Puts each line a thread sent (`on_a_thread`) on the status line, the
/// last one winning.
fn take_lines(app: &mut App, lines: &mpsc::Receiver<String>) {
    while let Ok(line) = lines.try_recv() {
        app.last_message = Some(line);
    }
}

fn compact_idle(client: &Client, want: Option<bool>) -> String {
    let state = |on: bool| if on { "on" } else { "off" };
    match want {
        None => match client.call("GET", "/doctor", None) {
            Ok((200, body)) => match body["compact"]["idle"].as_bool() {
                Some(on) => format!(
                    "Idle compaction {}; /compact idle on or /compact idle off",
                    state(on)
                ),
                None => "compact: the server does not report the idle switch".to_string(),
            },
            other => said("compact", other),
        },
        Some(on) => {
            match client.call(
                "POST",
                "/settings/compact",
                Some(&serde_json::json!({"idle": on})),
            ) {
                Ok((200, _)) => format!("Idle compaction {}", state(on)),
                other => said("compact", other),
            }
        }
    }
}

fn said(verb: &str, answer: Result<(u16, serde_json::Value)>) -> String {
    match answer {
        Ok((status, body)) if status < 300 => match verb {
            "archive" => "Archived this session; /sessions archived lists it".into(),
            "unarchive" => "Unarchived this session".into(),
            "pin" => "Pinned this session".into(),
            "unpin" => "Unpinned this session".into(),
            _ => format!(
                "Trying now instead of waiting until {}",
                body["until"].as_i64().unwrap_or(0)
            ),
        },
        Ok((status, body)) => format!(
            "{verb}: {}",
            body["error"]
                .as_str()
                .map_or_else(|| format!("the server answered {status}"), str::to_string)
        ),
        Err(e) => format!("{verb}: {e:#}"),
    }
}

/// One frame of the server's firehose (`GET /events`).
enum Fire {
    /// A `session.list`: every row, the baseline later changes compare to.
    List(Vec<Value>),
    Changed(Value),
    Deleted(String),
    /// A `mod.*` frame, never logged.
    Mod(String, Value),
}

/// The firehose's frames on a channel, read on its own thread that reconnects
/// with the same backoff as a session's stream (a child's approvals and a
/// finished turn elsewhere).
struct FireFeed {
    rx: mpsc::Receiver<Fire>,
    alive: Arc<AtomicBool>,
}

impl Drop for FireFeed {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

fn firehose(client: Client) -> FireFeed {
    let (tx, rx) = mpsc::channel::<Fire>();
    let alive = Arc::new(AtomicBool::new(true));
    let running = alive.clone();
    std::thread::spawn(move || {
        let mut backoff = RECONNECT_MIN;
        while running.load(Ordering::Relaxed) {
            if let Ok(mut reader) = client.open_firehose() {
                while let Ok(Some(frame)) = reader.next_event() {
                    backoff = RECONNECT_MIN;
                    let data: Value = serde_json::from_str(&frame.data).unwrap_or_default();
                    let fire = match frame.event.as_str() {
                        "session.list" => Fire::List(data.as_array().cloned().unwrap_or_default()),
                        "session.changed" => Fire::Changed(data),
                        "session.deleted" => match data["id"].as_str() {
                            Some(id) => Fire::Deleted(id.to_string()),
                            None => continue,
                        },
                        kind if kind.starts_with("mod.") => Fire::Mod(kind.to_string(), data),
                        _ => continue,
                    };
                    if tx.send(fire).is_err() {
                        return;
                    }
                }
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    });
    FireFeed { rx, alive }
}

/// Reads the session's capability and `GET /routes` into `app`, so an
/// `ultrathink` turn knows its candidate's efforts; a failed read leaves the
/// table as it was.
fn refresh_routes(app: &mut App, http_client: &Client, id: &str) {
    let capability = http_client
        .list_sessions()
        .ok()
        .and_then(|rows| rows.into_iter().find(|r| r["id"] == id))
        .and_then(|r| r["capability"].as_str().map(str::to_string))
        .unwrap_or_else(|| "default".to_string());
    if let Ok(table) = http_client.routes() {
        app.set_routes(table, &capability);
    }
}

/// Attaches `app` to `id`: the log is read through the paged log (pages of
/// `client::LOG_PAGE`, so a long log takes several reads and is never
/// replayed twice) before `app` is touched at all, so a failure here (an
/// unknown id, a server gone away) leaves whatever session `app` was
/// already showing exactly as it was; then the stream is followed from the
/// last `seq` read. `run_resume`'s startup attach, `/resume <id>` and a
/// fork (`docs/omnix.md` 4.11) all call this. The session's own folder
/// (its `session` item's `cwd`) becomes the client's, the client's working
/// directory when it names none.
fn resume(app: &mut App, http_client: &Client, id: &str) -> Result<Feed> {
    let items = http_client.read_log(id, 0, None)?;
    app.begin_resume(id.to_string());
    refresh_routes(app, http_client, id);
    let cwd = items
        .iter()
        .find(|i| i["item"] == "session")
        .and_then(|i| i["data"]["cwd"].as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    if let Some(cwd) = cwd {
        app.set_cwd(cwd);
    }
    let last = prime_from_items(app, &items);
    // What the replay drew is read.
    if last > 0 {
        mark_read(http_client, id, last);
    }
    Ok(follow(http_client.clone(), id.to_string(), last))
}

/// `/fork <n>`: the cut just before the `n`th most recent `user` item of
/// `items` (`GET /sessions/{id}/log` items: every row as written, no
/// header) and that message's text. `POST /sessions/{id}/fork` counts
/// `at_item` in `GET /sessions/{id}`'s array, the header first and each run
/// of deltas one item (`omnix::log::merged_ends`), so the item before the
/// message sits at the number of merged items ahead of it in `items`.
fn fork_cut(items: &[serde_json::Value], n: usize) -> Option<(u64, String)> {
    let at = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item["item"] == "user")
        .rev()
        .nth(n.checked_sub(1)?)?
        .0;
    let text = items[at]["data"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let before = omnix::log::merged_ends(&items[..at]).len();
    Some((before as u64, text))
}

/// A send as the key built it and its thread's answer.
type SendAnswer = (client::Outgoing, Result<Sent>);

/// What a `!` line's thread hands back once its card is logged.
struct ShellDone {
    /// The session the line ran in: a line still running across a
    /// `/resume` is dropped by the new one.
    session: String,
    error: Option<String>,
    /// The card as posted: what `!!` sends from then on, before the item
    /// comes back on the stream.
    card: Option<app::ShellCard>,
}

/// The event loop's state beside the app: the server, the open session's
/// stream, the firehose, each followed child's stream, and each session's
/// `!` terminal.
struct Loop {
    home: PathBuf,
    client: Client,
    session_id: String,
    feed: Feed,
    fire: FireFeed,
    children: HashMap<String, Feed>,
    shells: HashMap<String, Arc<Mutex<Option<shell::ShellTerminal>>>>,
    shell_cancel: Option<Arc<AtomicBool>>,
    shell_done: (mpsc::Sender<ShellDone>, mpsc::Receiver<ShellDone>),
    /// A send's answer, from the thread that read its files and posted it.
    sent: (mpsc::Sender<SendAnswer>, mpsc::Receiver<SendAnswer>),
    /// A message from a slow call made on a thread of its own (`/status`,
    /// `/compact idle`: `GET /doctor` can probe both CLIs for seconds).
    lines: (mpsc::Sender<String>, mpsc::Receiver<String>),
    osc777: bool,
}

impl Loop {
    /// Every `!` terminal this client opened, closed on the way out; one a
    /// line still holds is stopped instead, and its thread closes it.
    fn close_shells(&mut self) {
        if let Some(cancel) = &self.shell_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        for slot in self.shells.values() {
            if let Ok(mut guard) = slot.try_lock()
                && let Some(term) = guard.take()
            {
                term.close();
            }
        }
    }

    /// Bytes for the terminal itself (OSC 52, OSC 9 and 777, the bell),
    /// written between frames; none of them moves the cursor.
    fn write_raw(text: &str) {
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
}

/// A `Pty` over the server's terminal routes: input and close are POSTs,
/// output comes on the channel `open_shell`'s reader thread fills.
struct HttpPty {
    client: Client,
    terminal: String,
}

impl shell::Pty for HttpPty {
    fn write(&self, bytes: &[u8]) -> Result<()> {
        self.client.terminal_input(&self.terminal, bytes)
    }

    fn close(&self) {
        let _ = self.client.terminal_close(&self.terminal);
    }
}

/// Opens `session`'s terminal for `!` lines: `POST
/// /sessions/{id}/terminals`, a wide pty so a long line never wraps, and
/// its output stream subscribed before anything is written to it.
fn open_shell(client: &Client, session: &str) -> Result<shell::ShellTerminal> {
    let (terminal, name) = client.open_terminal(session)?;
    let _ = client.terminal_resize(&terminal, 400, 50);
    let mut events = client.terminal_events(&terminal)?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(Some(frame)) = events.next_event() {
            match frame.event.as_str() {
                "output" => {
                    let data: Value = serde_json::from_str(&frame.data).unwrap_or_default();
                    let bytes = data["data"]
                        .as_str()
                        .and_then(|b| crate::browser_sidecar::base64_decode(b).ok())
                        .unwrap_or_default();
                    if tx.send(Some(bytes)).is_err() {
                        return;
                    }
                }
                "closed" => break,
                _ => {}
            }
        }
        let _ = tx.send(None);
    });
    Ok(shell::ShellTerminal::new(
        Box::new(HttpPty {
            client: client.clone(),
            terminal,
        }),
        rx,
        shell::family_of(&name),
    ))
}

fn event_loop(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    ctx: &mut Loop,
    dictation_controller: &mut DictationController,
) -> Result<()> {
    // The width the server draws this terminal's mods at.
    let mut told: Option<(u64, u16)> = None;
    loop {
        terminal.draw(|frame| app.render(frame))?;
        if let (Some(id), Ok(size)) = (app.mods.client, terminal.size())
            && told.is_some_and(|(was, width)| was == id && width != size.width)
        {
            let (client, width) = (ctx.client.clone(), size.width);
            std::thread::spawn(move || {
                let _ = client.mod_columns(id, width);
            });
        }
        if let (Some(id), Ok(size)) = (app.mods.client, terminal.size()) {
            told = Some((id, size.width));
        }

        while let Ok(server_event) = ctx.feed.rx.try_recv() {
            app.on_server_event(&server_event);
        }
        while let Ok(fire) = ctx.fire.rx.try_recv() {
            match fire {
                Fire::List(rows) => app.on_rows(&rows, true),
                Fire::Changed(row) => app.on_rows(std::slice::from_ref(&row), false),
                Fire::Deleted(id) => {
                    app.on_row_deleted(&id);
                    ctx.children.remove(&id);
                }
                Fire::Mod(kind, data) => app.on_mod_frame(&kind, &data),
            }
        }
        for (child, feed) in &ctx.children {
            while let Ok(event) = feed.rx.try_recv() {
                app.on_child_event(child, &event, true);
            }
        }
        while let Ok((turn, answer)) = ctx.sent.1.try_recv() {
            match answer {
                Ok(Sent::Accepted) => {}
                Ok(Sent::Busy) => {
                    app.send_refused(&turn);
                    app.last_message = Some("A turn is running; the message is queued".to_string());
                }
                Err(e) => app.send_failed(&turn, &format!("{e:#}")),
            }
        }
        take_lines(app, &ctx.lines.1);
        while let Ok(done) = ctx.shell_done.1.try_recv() {
            ctx.shell_cancel = None;
            app.shell_ended(&done.session, done.card, done.error);
        }
        // The status line's goal and loops.
        app.track.tick(&ctx.client, &ctx.session_id);
        while let Ok(side) = ctx.feed.side.try_recv() {
            app.on_side(&side);
        }

        let mut commands: Vec<Command> = std::mem::take(&mut app.outbox);
        // An input's edit, once the typing stopped.
        if let Some(change) = app.mods.due_change() {
            commands.push(Command::ModEvent(change));
        }
        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
            && let Some(command) = app.on_key(key)
        {
            commands.push(command);
        }
        while !commands.is_empty() {
            for command in std::mem::take(&mut commands) {
                if command == Command::Quit {
                    return Ok(());
                }
                handle(app, ctx, dictation_controller, command);
            }
            commands = std::mem::take(&mut app.outbox);
        }
    }
}

/// Performs one command the app asked for.
fn handle(
    app: &mut App,
    ctx: &mut Loop,
    dictation_controller: &mut DictationController,
    command: Command,
) {
    let http_client = ctx.client.clone();
    let session_id = ctx.session_id.clone();
    match command {
        Command::StartDictation => dictation_controller.start(),
        Command::StopDictation => {
            // A failed capture or transcription prints one status
            // line and never panics (4.13); the input box is only
            // ever touched on success.
            match dictation_controller.stop_and_transcribe() {
                Ok(transcript) => {
                    let marked = dictation::mark(&transcript.text, app.utf8);
                    app.insert_dictated_text(&marked);
                    let _ = dictation::record_latency(&ctx.home, transcript.seconds);
                }
                Err(e) => app.dictation_failed(&e.to_string()),
            }
        }
        Command::Resume(id) => match resume(app, &http_client, &id) {
            Ok(resumed) => attach(ctx, id, resumed),
            // "an unknown id shows one status line error"
            // (`docs/omnix.md` 4.11); `resume` never touched `app`
            // before failing, so the current session's transcript
            // and connection are exactly as they were.
            Err(e) => app.last_message = Some(format!("resume {id}: {e:#}")),
        },
        Command::StartFresh { fresh, turn } => {
            let made = http_client
                .call("POST", "/sessions", Some(&fresh))
                .and_then(|(status, value)| {
                    anyhow::ensure!(status == 200, "the server answered {status}");
                    Ok(value["id"].as_str().context("no session id")?.to_string())
                })
                .and_then(|id| Ok((resume(app, &http_client, &id)?, id)));
            match made {
                Ok((feed, id)) => {
                    attach(ctx, id, feed);
                    app.outbox.push(Command::SendTurn(turn));
                }
                Err(e) => {
                    app.input.replace(&turn.text);
                    app.last_message = Some(format!("start fresh: {e:#}"));
                }
            }
        }
        Command::Fork | Command::ForkAt(_) | Command::ForkCut(_) => {
            let cut = match command {
                Command::ForkAt(n) => Some(Cut::Nth(n)),
                Command::ForkCut(cut) => Some(Cut::At(cut.at, cut.text)),
                _ => None,
            };
            match fork(app, &http_client, &session_id, cut) {
                Ok((id, resumed)) => attach(ctx, id, resumed),
                Err(e) => app.last_message = Some(format!("fork: {e:#}")),
            }
        }
        Command::OpenBacktrack => match http_client.read_log(&session_id, 0, None) {
            Ok(items) => {
                app.backtrack = rewind::backtrack_picker(&items);
                if app.backtrack.is_none() {
                    app.last_message = Some("No previous message to edit.".to_string());
                }
            }
            Err(e) => app.last_message = Some(format!("backtrack: {e:#}")),
        },
        Command::OpenRewind => match http_client.read_log(&session_id, 0, None) {
            Ok(items) => {
                app.rewind = rewind::rewind_picker(&items).map(RewindPicker::Turns);
                if app.rewind.is_none() {
                    app.last_message = Some("No turn to rewind to yet".to_string());
                }
            }
            Err(e) => app.last_message = Some(format!("rewind: {e:#}")),
        },
        Command::Rewind {
            cut,
            undo,
            conversation,
            code,
        } => {
            let what = rewind::label(&cut.text);
            let mut undone = (0, 0);
            if code {
                for turn in &undo {
                    match http_client.undo(&session_id, turn, false) {
                        Ok(files) => undone = (undone.0 + 1, undone.1 + files),
                        Err(e) => {
                            app.last_message = Some(format!(
                                "Rewind stopped: {e:#}; undid {} before it",
                                plural(undone.0, "turn")
                            ));
                            return;
                        }
                    }
                }
            }
            let code_words = match undone {
                (0, _) => "nothing to undo from that turn on".to_string(),
                (turns, files) => {
                    format!("undid {}, {}", plural(turns, "turn"), plural(files, "file"))
                }
            };
            if !conversation {
                app.last_message = Some(format!("Rewound the code: {code_words}"));
                return;
            }
            match fork(
                app,
                &http_client,
                &session_id,
                Some(Cut::At(cut.at, cut.text)),
            ) {
                Ok((id, resumed)) => {
                    attach(ctx, id, resumed);
                    app.last_message = Some(if code {
                        format!(
                            "Rewound the code ({code_words}) and the conversation to before \u{201c}{what}\u{201d}"
                        )
                    } else {
                        format!("Rewound the conversation to before \u{201c}{what}\u{201d}")
                    });
                }
                // The code may already be undone: say how much.
                Err(e) if code => {
                    app.last_message = Some(format!(
                        "Rewind: the code was rewound ({code_words}), then the fork failed: {e:#}"
                    ))
                }
                Err(e) => app.last_message = Some(format!("rewind: {e:#}")),
            }
        }
        Command::Compact => match http_client.compact(&session_id) {
            Ok(true) => {}
            Ok(false) => app.last_message = Some("Nothing to compact yet".to_string()),
            Err(e) => app.last_message = Some(format!("compact: {e:#}")),
        },
        Command::Undo { turn, redo } => {
            if let Err(e) = http_client.undo(&session_id, &turn, redo) {
                let verb = if redo { "redo" } else { "undo" };
                app.last_message = Some(format!("{verb}: {e:#}"));
            }
        }
        Command::SetSandbox(mode) => {
            app.last_message = Some(match http_client.set_sandbox(&session_id, &mode) {
                Ok(sandbox) => app::sandbox_line(&sandbox),
                Err(e) => format!("sandbox: {e:#}"),
            });
        }
        Command::Status => {
            // The doctor's last run folder sweep rides
            // on the status. `GET /doctor` can take seconds on a cold
            // cache, so the whole answer comes from a thread of its own.
            let (client, route) = (http_client.clone(), app.last_route_line.clone());
            on_a_thread(ctx.lines.0.clone(), move || {
                status_answer(&client, &session_id, route.as_deref())
            });
        }
        Command::ListModels | Command::PinModel(_) | Command::PinEffort(_) => {
            let capability = http_client
                .list_sessions()
                .ok()
                .and_then(|rows| rows.into_iter().find(|r| r["id"] == session_id.as_str()))
                .and_then(|r| r["capability"].as_str().map(str::to_string))
                .unwrap_or_else(|| "default".to_string());
            match http_client.routes() {
                Ok(table) => {
                    app.set_routes(table.clone(), &capability);
                    match command {
                        Command::PinModel(name) => app.pin_model_from(&table, &capability, &name),
                        Command::PinEffort(level) => {
                            app.pin_effort_from(&table, &capability, &level)
                        }
                        _ => {
                            app.last_message = Some(format_models(
                                &table,
                                &capability,
                                app.last_route_line.as_deref(),
                            ))
                        }
                    }
                }
                Err(e) => app.last_message = Some(format!("model: {e:#}")),
            }
        }
        // `/preset` lists `GET /presets` for the session's
        // capability, `/preset <name>` picks one.
        Command::ListPresets | Command::PickPreset(_) => {
            refresh_routes(app, &http_client, &session_id);
            match http_client.call("GET", "/presets", None) {
                Ok((200, body)) => {
                    let list = body["presets"].as_array().cloned().unwrap_or_default();
                    match command {
                        Command::PickPreset(name) => app.preset_from(&list, &name),
                        _ => app.open_presets(&list),
                    }
                }
                Ok((status, body)) => {
                    let why = body["error"].as_str().unwrap_or_default();
                    app.last_message = Some(format!("preset: {status} {why}"));
                }
                Err(e) => app.last_message = Some(format!("preset: {e:#}")),
            }
        }
        // One call to the slots routes, its answer
        // drawn by the app.
        Command::Slot(ask) => {
            let answer = match &ask {
                app::SlotAsk::List | app::SlotAsk::Get(_) => {
                    http_client.call("GET", "/slots", None)
                }
                app::SlotAsk::Set(n, text) => http_client.call(
                    "PUT",
                    &format!("/slots/{n}"),
                    Some(&serde_json::json!({ "text": text })),
                ),
                app::SlotAsk::Clear(n) => http_client.call("DELETE", &format!("/slots/{n}"), None),
            };
            app.slot_answer(&ask, answer.map_err(|e| format!("{e:#}")));
        }
        Command::ListMcp => {
            let cwd = http_client
                .list_sessions()
                .ok()
                .and_then(|rows| rows.into_iter().find(|r| r["id"] == session_id.as_str()))
                .and_then(|r| r["cwd"].as_str().map(str::to_string));
            app.last_message = Some(
                match http_client.mcp("GET", &crate::mcp_routes::path("", cwd.as_deref())) {
                    Ok((200, body)) => crate::mcp_routes::table(&body),
                    Ok((status, body)) => format!(
                        "mcp: {status} {}",
                        body["error"].as_str().unwrap_or_default()
                    ),
                    Err(e) => format!("mcp: {e:#}"),
                },
            );
        }
        // `/new`, `/apply`, `/goal`, `/loop`
        // and `/best-of`.
        Command::Track(ask) => {
            let watch = matches!(
                ask,
                goals::Ask::SetGoal(_) | goals::Ask::AddLoop { .. } | goals::Ask::ListLoops
            );
            match goals::run(&http_client, &session_id, ask) {
                Ok(goals::Done::Say(line)) => app.last_message = Some(line),
                Ok(goals::Done::Open(id)) => match resume(app, &http_client, &id) {
                    Ok(resumed) => {
                        attach(ctx, id, resumed);
                        app.track = Default::default();
                    }
                    Err(e) => app.last_message = Some(format!("new: {e:#}")),
                },
                Err(e) => app.last_message = Some(format!("{e:#}")),
            }
            if watch {
                app.track.watch();
            }
        }
        // `/mods` reads the list the frames keep; a mod's
        // command and a press, an input or a select go to the server.
        Command::ListMods => app.last_message = Some(app.mods.list_text()),
        Command::ModRun { name, args } => {
            app.last_message = Some(
                match ctx.client.mod_command(&ctx.session_id, &name, &args) {
                    Ok(text) if text.is_empty() => format!("/{name} ran"),
                    Ok(text) => text,
                    Err(e) => format!("/{name}: {e:#}"),
                },
            );
        }
        Command::ModEvent(event) => {
            if let Err(e) = ctx
                .client
                .mod_event(&event.mod_name, event.kind, &event.body)
            {
                app.last_message = Some(format!("{}: {e:#}", event.mod_name));
            }
        }
        Command::ListSessionsIn(repo) => {
            app.last_message = Some(match http_client.list_sessions() {
                Ok(rows) => sessions::format_sessions_in(&rows, &repo),
                Err(e) => format!("sessions: {e:#}"),
            });
        }
        Command::CompactIdle(want) => {
            // A read asks `GET /doctor`, which can take seconds: on a thread.
            let client = http_client.clone();
            on_a_thread(ctx.lines.0.clone(), move || compact_idle(&client, want));
        }
        Command::ListSessions => {
            app.last_message = Some(match http_client.list_sessions() {
                Ok(rows) => sessions::format_sessions(&rows),
                Err(e) => format!("sessions: {e:#}"),
            });
        }
        // Search, the archived rows, flags, usage and the
        // wait.
        Command::ListArchived => {
            app.last_message = Some(
                match http_client.call("GET", "/sessions?archived=true", None) {
                    Ok((200, rows)) => match rows.as_array() {
                        Some(rows) if rows.is_empty() => "no archived sessions".to_string(),
                        Some(rows) => sessions::format_sessions(rows),
                        None => "sessions: the answer was not a list".to_string(),
                    },
                    other => said("sessions", other),
                },
            );
        }
        Command::Search(query) => {
            let path = format!("/search?q={}", search::encode(&query));
            match http_client.call("GET", &path, None) {
                Ok((200, body)) => {
                    let hits = body["hits"].as_array().cloned().unwrap_or_default();
                    let older = body["oldest_indexed"].as_object().map_or(0, |o| o.len());
                    app.open_search(&query, hits, older);
                }
                other => app.last_message = Some(said("search", other)),
            }
        }
        Command::SetFlag(verb) => {
            let path = format!("/sessions/{session_id}/{verb}");
            let answer = http_client.call("POST", &path, Some(&serde_json::json!({})));
            app.last_message = Some(said(&verb, answer));
        }
        Command::Usage => {
            let path = format!("/sessions/{session_id}/usage");
            app.last_message = Some(match http_client.call("GET", &path, None) {
                Ok((200, body)) => sessions::usage_table(&body),
                other => said("usage", other),
            });
        }
        Command::Continue => {
            let path = format!("/sessions/{session_id}/continue");
            let answer = http_client.call("POST", &path, Some(&serde_json::json!({})));
            app.last_message = Some(said("continue", answer));
        }
        // Read the `@` files and post on a thread of its own: a 10 MB file
        // never stalls the screen. The answer comes back through `sent`.
        Command::SendTurn(mut turn) => {
            let done = ctx.sent.0.clone();
            std::thread::spawn(move || {
                let answer = files::read_all(&turn.files)
                    .map_err(|why| anyhow::anyhow!(why))
                    .and_then(|read| {
                        turn.attachments = read;
                        http_client.send_turn(&session_id, &turn)
                    });
                let _ = done.send((turn, answer));
            });
        }
        Command::Steer(text, effort) => {
            match http_client.steer(&session_id, &text, effort.as_deref()) {
                Ok(Sent::Accepted) => app.steer_accepted(effort.as_deref()),
                Ok(Sent::Busy) => app.steer_refused(&text),
                Err(e) => {
                    app.steer_refused(&text);
                    app.last_message = Some(format!("steer: {e:#}; queued instead"));
                }
            }
        }
        Command::Shell(command) => {
            let slot = ctx.shells.entry(session_id.clone()).or_default().clone();
            let cancel = Arc::new(AtomicBool::new(false));
            ctx.shell_cancel = Some(cancel.clone());
            let done = ctx.shell_done.0.clone();
            let watch = done.clone();
            let ran_in = session_id.clone();
            let watched_in = session_id.clone();
            let work = std::thread::spawn(move || {
                let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                let ran = (|| -> Result<app::ShellCard> {
                    if guard.is_none() {
                        *guard = Some(open_shell(&http_client, &session_id)?);
                    }
                    let term = guard.as_mut().context("no terminal")?;
                    let out = term.run(&command, &cancel)?;
                    if out.closed {
                        *guard = None;
                    }
                    // Cut so the card always fits the body cap: the command already ran.
                    let (shown, output) = crate::tui_routes::fit_card(&command, &out.output);
                    http_client.post_shell(
                        &session_id,
                        &shown,
                        &output,
                        out.exit_code,
                        out.interrupted,
                    )?;
                    Ok(app::ShellCard {
                        command: shown,
                        output,
                        exit_code: out.exit_code,
                    })
                })();
                if ran.is_err()
                    && let Some(term) = guard.take()
                {
                    term.close();
                }
                let (error, card) = match ran {
                    Ok(card) => (None, Some(card)),
                    Err(e) => (Some(format!("{e:#}")), None),
                };
                let _ = done.send(ShellDone {
                    session: ran_in,
                    error,
                    card,
                });
            });
            // A line whose thread panicked still ends, so
            // `shell_running` never stays set.
            std::thread::spawn(move || {
                if work.join().is_err() {
                    let _ = watch.send(ShellDone {
                        session: watched_in,
                        error: Some("the ! line's thread stopped unexpectedly".to_string()),
                        card: None,
                    });
                }
            });
        }
        Command::StopShell => {
            if let Some(cancel) = &ctx.shell_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        Command::LoadFiles => {
            let cwd = app
                .cwd
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default();
            app.files = Some(files::list(&cwd));
        }
        Command::Copy { text, label } => {
            let lines = text.lines().count().max(1);
            if let Some(osc) = links::osc52(&text) {
                Loop::write_raw(&osc);
            }
            app.last_message = Some(match links::system_copy(&text) {
                Ok(()) => format!("Copied {label} ({})", plural(lines, "line")),
                Err(e) if text.len() <= links::OSC52_MAX_BYTES => format!(
                    "Copied {label} ({}) through the terminal; the system clipboard said {e:#}",
                    plural(lines, "line")
                ),
                Err(e) => format!("copy: {e:#}"),
            });
        }
        Command::Notify(text) => Loop::write_raw(&notify::sequence(&text, ctx.osc777)),
        Command::SetNotify(on) => {
            if let Err(e) = notify::set_enabled(&ctx.home, on) {
                app.last_message = Some(format!("notify: {e:#}"));
            }
        }
        Command::UnfollowChild(child) => {
            ctx.children.remove(&child);
        }
        Command::FollowChild(child) => {
            // Its log first, read as a replay (an approval already settled
            // there never opens), then its stream from the last `seq`.
            if let Ok(items) = http_client.read_log(&child, 0, None) {
                let mut last = 0;
                for item in &items {
                    let event = client::log_item_to_event(item);
                    last = event.id.unwrap_or(last);
                    if let Some(parsed) = ServerEvent::parse(&event.event, &event.data) {
                        app.on_child_event(&child, &parsed, false);
                    }
                }
                let feed = follow(http_client.clone(), child.clone(), last);
                ctx.children.insert(child, feed);
            }
        }
        other => {
            // A network hiccup on a command must not crash the
            // client; the next redraw shows whatever the server
            // sends instead.
            let _ = app::apply_command(&http_client, &session_id, other);
        }
    }
}

/// `n` and its noun, plural past one.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// The open session is now `id`: its stream replaces the old one, and the
/// old session's children are no longer watched.
fn attach(ctx: &mut Loop, id: String, feed: Feed) {
    ctx.session_id = id;
    ctx.feed = feed;
    ctx.children.clear();
}

/// Where a fork cuts: before the `n`th most recent message (`/fork <n>`),
/// or at a chosen `at_item` with the message to put back (Esc Esc,
/// `/rewind`).
enum Cut {
    Nth(usize),
    At(u64, String),
}

/// `/fork` (the whole log), `/fork <n>`, Esc Esc's pick or `/rewind`'s
/// conversation: forks, then resumes the fork, the cut message's text back
/// in the fork's input.
fn fork(
    app: &mut App,
    http_client: &Client,
    session_id: &str,
    cut: Option<Cut>,
) -> Result<(String, Feed)> {
    let cut = match cut {
        Some(Cut::Nth(n)) => {
            let items = http_client.read_log(session_id, 0, None)?;
            Some(fork_cut(&items, n).with_context(|| format!("there is no message {n} back"))?)
        }
        Some(Cut::At(at, text)) => Some((at, text)),
        None => None,
    };
    let id = http_client.fork(session_id, cut.as_ref().map(|(at, _)| *at))?;
    let feed = resume(app, http_client, &id)?;
    if let Some((_, text)) = cut {
        app.input.replace(&text);
    }
    Ok((id, feed))
}

/// `/model`: the last route line, then the session route's
/// candidates, then every other model its providers offer grouped by
/// provider, the desktop picker's order, each with its window and, for a
/// priced model, its input and output dollars per million tokens.
fn format_models(
    table: &[serde_json::Value],
    capability: &str,
    last_route: Option<&str>,
) -> String {
    let route = table
        .iter()
        .find(|r| r["capability"] == capability)
        .or_else(|| table.iter().find(|r| r["capability"] == "default"));
    let mut lines = vec![last_route.unwrap_or(app::NO_ROUTE).to_string()];
    let Some(route) = route else {
        return lines.join("\n");
    };
    let line = |m: &serde_json::Value| {
        let mut out = format!("  {}", m["model"].as_str().unwrap_or("?"));
        if let Some(alias) = m["alias"].as_str() {
            out.push_str(&format!(" ({alias})"));
        }
        if let Some(w) = m["context_window"].as_u64() {
            out.push_str(&format!("  {}K", w / 1000));
        }
        if let (Some(i), Some(o)) = (m["price"]["input"].as_f64(), m["price"]["output"].as_f64()) {
            out.push_str(&format!("  ${i}/${o}"));
        }
        if let (Some(i), Some(o)) = (m["peak"]["input"].as_f64(), m["peak"]["output"].as_f64()) {
            out.push_str(&format!(" off-peak, ${i}/${o} peak"));
        }
        if m["credits"] == true {
            out.push_str("  may bill usage credits");
        }
        out
    };
    let empty = Vec::new();
    let models = route["models"].as_array().unwrap_or(&empty);
    let candidates = route["candidates"].as_array().unwrap_or(&empty);
    lines.push("route:".to_string());
    for c in candidates {
        let known = models
            .iter()
            .find(|m| m["provider"] == c["provider"] && m["model"] == c["model"]);
        lines.push(line(known.unwrap_or(c)));
    }
    let mut provider = "";
    for m in models {
        if candidates
            .iter()
            .any(|c| c["provider"] == m["provider"] && c["model"] == m["model"])
        {
            continue;
        }
        let p = m["provider"].as_str().unwrap_or("?");
        if p != provider {
            provider = p;
            lines.push(format!("{p}:"));
        }
        lines.push(line(m));
    }
    lines.join("\n")
}

fn detect_utf8() -> bool {
    if std::env::var("WT_SESSION").is_ok() {
        return true;
    }
    for var in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            return v.to_uppercase().contains("UTF-8") || v.to_uppercase().contains("UTF8");
        }
    }
    true
}

#[cfg(test)]
mod format_models_tests {
    use super::format_models;
    use serde_json::json;

    #[test]
    fn model_lists_the_route_candidates_first_then_the_other_catalog_models_by_provider() {
        let table = vec![json!({
            "capability": "default",
            "candidates": [{"provider": "claude_code", "model": "claude-sonnet-5-5"}],
            "models": [
                {"provider": "claude_code", "model": "claude-sonnet-5-5", "alias": "sonnet", "context_window": 1000000, "price": {"input": 2.0, "output": 10.0}},
                {"provider": "claude_code", "model": "claude-haiku-4-5", "alias": "haiku", "context_window": 200000, "price": {"input": 1.0, "output": 5.0}},
                {"provider": "claude_code", "model": "claude-fable-5-1", "alias": "fable", "context_window": 1000000, "price": {"input": 10.0, "output": 50.0}, "credits": true},
                {"provider": "deepseek", "model": "deepseek-v4-pro", "alias": null, "context_window": 1000000, "price": {"input": 0.66, "output": 1.98}, "peak": {"input": 1.32, "output": 3.96}},
                {"provider": "local", "model": "qwen3:8b", "alias": null, "context_window": null, "price": null},
            ],
        })];
        let text = format_models(&table, "chat", Some("claude_code claude-sonnet-5-5"));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "claude_code claude-sonnet-5-5",
                "route:",
                "  claude-sonnet-5-5 (sonnet)  1000K  $2/$10",
                "claude_code:",
                "  claude-haiku-4-5 (haiku)  200K  $1/$5",
                "  claude-fable-5-1 (fable)  1000K  $10/$50  may bill usage credits",
                "deepseek:",
                "  deepseek-v4-pro  1000K  $0.66/$1.98 off-peak, $1.32/$3.96 peak",
                "local:",
                "  qwen3:8b",
            ]
        );
    }
}

#[cfg(test)]
mod end_to_end_tests {
    use super::*;
    use crate::tui::client::{Outgoing, ServeInfo};
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// How long a wait on a turn, a child process or a server runs before the
    /// test fails as hung. Every wait returns as soon as its state shows, so
    /// the bound only guards a hang; a loaded machine stays well inside it.
    const HANG_GUARD: Duration = Duration::from_secs(120);

    /// Every stream a fake server was asked for: its path and the
    /// `Last-Event-ID` it carried.
    type Opens = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    /// A server standing in for `omnix serve` (`docs/omnix.md` 4.10): it answers
    /// the routes this client calls with canned bodies, including canned
    /// event streams whose frames carry `id: <seq>` and honour
    /// `Last-Event-ID`, so the model layer can be driven without a real
    /// `omnix serve` process.
    fn spawn_fake_server() -> u16 {
        spawn_recording_server().0
    }

    fn spawn_recording_server() -> (u16, Opens) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let opens = Opens::default();
        let seen = opens.clone();
        std::thread::spawn(move || {
            let mut lag_connections = 0;
            for stream in listener.incoming().flatten() {
                handle_connection(stream, &seen, &mut lag_connections);
            }
        });
        (port, opens)
    }

    /// `frames` as an event stream, each `(seq, event, data)`, dropping
    /// those at or below `after`.
    fn write_stream(stream: &mut TcpStream, frames: &[(u64, &str, &str)], after: u64) {
        let mut body = String::new();
        for (seq, event, data) in frames {
            if *seq == 0 {
                body.push_str(&format!("event: {event}\ndata: {data}\n\n"));
            } else if *seq > after {
                body.push_str(&format!("id: {seq}\nevent: {event}\ndata: {data}\n\n"));
            }
        }
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                )
                .as_bytes(),
            )
            .ok();
    }

    fn handle_connection(mut stream: TcpStream, opens: &Opens, lag_connections: &mut u32) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut content_length = 0usize;
        let mut last_event_id: Option<String> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap_or(0);
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
            if let Some(v) = lower.strip_prefix("last-event-id:") {
                last_event_id = Some(v.trim().to_string());
            }
        }
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).ok();
        }

        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let path = parts.next().unwrap_or_default();
        let after: u64 = last_event_id
            .as_deref()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if path.ends_with("/events") {
            opens
                .lock()
                .unwrap()
                .push((path.to_string(), last_event_id.clone()));
        }

        if path == "/health" {
            write_json(
                &mut stream,
                200,
                r#"{"version":"test","providers":[],"sessions":0}"#,
            );
        } else if method == "POST" && path == "/sessions" {
            write_json(&mut stream, 200, r#"{"id":"s1"}"#);
        } else if method == "POST" && path == "/sessions/s1/turns" {
            write_json(&mut stream, 202, r#"{"turn":"t1"}"#);
        } else if method == "POST"
            && (path == "/sessions/s1/decisions" || path == "/sessions/s1/abort")
        {
            write_status_only(&mut stream, 204);
        } else if method == "POST" && path == "/sessions/s1/compact" {
            write_json(&mut stream, 200, r#"{"compacted":false}"#);
        } else if method == "POST" && path == "/sessions/s1/turns/t9/undo" {
            write_json(
                &mut stream,
                409,
                r#"{"error":"src/a.rs changed since this turn"}"#,
            );
        } else if method == "POST" && path == "/sessions/s1/turns/t1/undo" {
            write_json(&mut stream, 200, r#"{"files":["a.rs","b.rs"]}"#);
        } else if method == "POST" && path == "/sessions/s1/steer" {
            write_json(&mut stream, 409, r#"{"error":"no turn is running"}"#);
        } else if method == "POST" && path == "/sessions/busy/turns" {
            write_json(&mut stream, 409, r#"{"error":"a turn is running"}"#);
        } else if method == "POST" && path == "/sessions/bad/turns" {
            write_json(
                &mut stream,
                400,
                r#"{"error":"a.exe: not an image or text"}"#,
            );
        } else if method == "POST" && path == "/sessions/s1/shell" {
            write_status_only(&mut stream, 204);
        } else if method == "GET" && path == "/sessions" {
            let body = r#"[{"id":"s1","capability":"chat","model":"claude-sonnet-5","cost_usd":0.0042,"started_at":"t1"}]"#;
            write_json(&mut stream, 200, body);
        } else if method == "GET" && path == "/sessions/s1/log?after=0&limit=500" {
            let body = r#"{"items":[{"item":"route","data":{"provider":"anthropic","model":"claude-sonnet-5"},"seq":1},{"item":"text.delta","data":{"text":"earlier line"},"seq":2}],"more":false}"#;
            write_json(&mut stream, 200, body);
        } else if method == "GET" && path == "/sessions/lag/log?after=1&limit=500" {
            let body = r#"{"items":[{"item":"text.delta","data":{"text":"b"},"seq":2},{"item":"text.delta","data":{"text":"c"},"seq":3},{"item":"text.delta","data":{"text":"d"},"seq":4}],"more":false}"#;
            write_json(&mut stream, 200, body);
        } else if method == "GET" && path.starts_with("/sessions/unknown/") {
            write_status_only(&mut stream, 404);
        } else if method == "GET" && path == "/sessions/s1/events" {
            write_stream(
                &mut stream,
                &[
                    (
                        1,
                        "route",
                        r#"{"provider":"anthropic","model":"claude-sonnet-5","skipped":[]}"#,
                    ),
                    (2, "text.delta", r#"{"text":"hello there"}"#),
                    (
                        3,
                        "usage",
                        r#"{"input":10,"output":5,"cache_read":0,"cache_write":0,"reasoning":0,"cost_usd":0.0042}"#,
                    ),
                    (4, "turn.done", r#"{"stop":"end_turn"}"#),
                ],
                after,
            );
        } else if method == "GET" && path == "/sessions/lag/events" {
            // The first connection lags past 2 and 3, then drops after 4;
            // the reconnect must ask for what follows 4.
            *lag_connections += 1;
            let frames: &[(u64, &str, &str)] = if *lag_connections == 1 {
                &[
                    (1, "text.delta", r#"{"text":"a"}"#),
                    (0, "stream.lagged", r#"{"from":1,"to":3}"#),
                    (4, "text.delta", r#"{"text":"d"}"#),
                ]
            } else {
                &[
                    (4, "text.delta", r#"{"text":"d"}"#),
                    (5, "turn.done", r#"{"stop":{"type":"end_turn"}}"#),
                ]
            };
            write_stream(&mut stream, frames, after);
        } else {
            write_status_only(&mut stream, 404);
        }
    }

    fn write_json(stream: &mut TcpStream, status: u16, body: &str) {
        let reason = match status {
            200 => "OK",
            409 => "Conflict",
            _ => "Accepted",
        };
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .ok();
    }

    fn write_status_only(stream: &mut TcpStream, status: u16) {
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status} No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .ok();
    }

    #[test]
    fn a_session_opened_against_the_fake_server_streams_into_the_transcript_and_status_line() {
        let port = spawn_fake_server();
        let info = ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        };
        let http_client = Client::new(&info);
        assert!(http_client.health().unwrap());

        let session_id = http_client.create_session("chat", None).unwrap();
        assert_eq!(session_id, "s1");

        let mut reader = http_client.open_events(&session_id, 0).unwrap();
        let mut app = App::new(session_id.clone(), true, KeyCode::F(5));
        while let Some(event) = reader.next_event().unwrap() {
            if let Some(parsed) = ServerEvent::parse(&event.event, &event.data) {
                app.on_server_event(&parsed);
            }
        }

        assert_eq!(
            app.transcript.visible_lines(true),
            vec!["hello there".to_string()]
        );
        assert_eq!(app.status.provider.as_deref(), Some("anthropic"));
        assert_eq!(app.status.cost_usd, Some(0.0042));

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(buffer_text.contains("hello there"));
        assert!(buffer_text.contains("anthropic/claude-sonnet-5"));

        // Submitting a turn and answering a decision both round trip through
        // the fake server with no error.
        let sent = app::apply_command(
            &http_client,
            &session_id,
            Command::SendTurn(Outgoing::plain("hi", Some("auto"))),
        );
        assert!(sent.unwrap());
        let decided = app::apply_command(
            &http_client,
            &session_id,
            Command::Decide {
                tool_call_id: "tc1".into(),
                allow: true,
                remember: false,
                session: None,
            },
        );
        assert!(decided.unwrap());
    }

    #[test]
    fn list_sessions_against_the_fake_server_parses_into_the_rows_sessions_formats() {
        let port = spawn_fake_server();
        let info = ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        };
        let http_client = Client::new(&info);
        let sessions = http_client.list_sessions().unwrap();
        assert_eq!(
            sessions::format_sessions(&sessions),
            "s1  chat  claude-sonnet-5  $0.0042  t1"
        );
    }

    #[test]
    fn resuming_a_known_session_primes_the_transcript_and_status_from_its_log() {
        let mut app = App::new("s0".into(), true, KeyCode::F(5));

        let (port, opens) = spawn_recording_server();
        let http_client = Client::new(&ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        });
        let feed = resume(&mut app, &http_client, "s1").unwrap();

        // Primed straight from the paged log, before the live stream has
        // sent anything.
        assert_eq!(app.status.session_id.as_deref(), Some("s1"));
        assert_eq!(app.status.provider.as_deref(), Some("anthropic"));
        assert_eq!(
            app.transcript.visible_lines(true),
            vec!["earlier line".to_string()]
        );

        // The stream opens after the last `seq` the log gave, so it sends
        // only what follows: the usage, then the turn's end.
        let first = feed.rx.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(first, ServerEvent::Usage { .. }), "{first:?}");
        let event = feed.rx.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(event, ServerEvent::TurnDone { .. }));
        assert_eq!(
            opens.lock().unwrap()[0],
            ("/sessions/s1/events".to_string(), Some("2".to_string()))
        );
    }

    #[test]
    fn a_lagged_stream_reads_its_gap_from_the_paged_log_and_a_reconnect_resumes_after_the_last_seq()
    {
        let (port, opens) = spawn_recording_server();
        let http_client = Client::new(&ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        });
        let feed = follow(http_client, "lag".to_string(), 0);
        let mut texts = Vec::new();
        loop {
            match feed.rx.recv_timeout(HANG_GUARD).unwrap() {
                ServerEvent::TextDelta { text } => texts.push(text),
                ServerEvent::TurnDone { .. } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        // Each item once, in order: 2 and 3 from the paged log, 4 from the
        // stream, never again from the reconnect's overlap.
        assert_eq!(texts, ["a", "b", "c", "d"]);
        let opens = opens.lock().unwrap();
        assert_eq!(opens[0], ("/sessions/lag/events".to_string(), None));
        assert_eq!(
            opens[1],
            ("/sessions/lag/events".to_string(), Some("4".to_string()))
        );
    }

    #[test]
    fn deliver_drops_an_item_already_drawn_and_passes_the_header() {
        let mut last = 3;
        let mut no_gap = |_: u64, _: u64| -> Result<Vec<serde_json::Value>> { Ok(Vec::new()) };
        let mut go_on = |_: Duration| true;
        let frame = |id: Option<u64>| SseEvent {
            event: "text.delta".into(),
            data: "{}".into(),
            id,
        };
        let mut one = |event| deliver(&mut last, event, &mut no_gap, &mut go_on).unwrap();
        assert!(one(frame(Some(3))).is_empty());
        assert_eq!(one(frame(Some(4))).len(), 1);
        assert_eq!(one(frame(None)).len(), 1);
        assert_eq!(last, 4);
    }

    /// A gap read that fails is tried again with a growing pause, and the
    /// last `seq` never moves past the gap until it is read.
    #[test]
    fn a_failed_gap_read_is_retried_and_never_skipped() {
        let mut last = 1;
        let mut tries = 0;
        let mut read_gap = |from: u64, to: u64| -> Result<Vec<serde_json::Value>> {
            tries += 1;
            if tries < 3 {
                anyhow::bail!("connection refused");
            }
            Ok((from + 1..=to)
                .map(|seq| serde_json::json!({"item": "text.delta", "data": {"text": "x"}, "seq": seq}))
                .collect())
        };
        let mut pauses = Vec::new();
        let mut pause = |wait: Duration| {
            pauses.push(wait);
            true
        };
        let lag = SseEvent {
            event: "stream.lagged".into(),
            data: r#"{"from":1,"to":3}"#.into(),
            id: None,
        };
        let events = deliver(&mut last, lag, &mut read_gap, &mut pause).unwrap();
        assert_eq!(
            events.iter().map(|e| e.id).collect::<Vec<_>>(),
            [Some(2), Some(3)]
        );
        assert_eq!(last, 3);
        assert_eq!(pauses, [Duration::from_secs(1), Duration::from_secs(2)]);

        // A dropped feed stops retrying and leaves `last` where it was.
        let mut last = 1;
        let mut failing = |_: u64, _: u64| -> Result<Vec<serde_json::Value>> {
            anyhow::bail!("connection refused")
        };
        let mut give_up = |_: Duration| false;
        let lag = SseEvent {
            event: "stream.lagged".into(),
            data: r#"{"from":1,"to":3}"#.into(),
            id: None,
        };
        assert!(deliver(&mut last, lag, &mut failing, &mut give_up).is_none());
        assert_eq!(last, 1);
    }

    #[test]
    fn fork_at_n_cuts_just_before_the_nth_last_message_and_keeps_its_text() {
        let items: Vec<serde_json::Value> = vec![
            serde_json::json!({"item": "session", "data": {}, "seq": 1}),
            serde_json::json!({"item": "user", "data": {"text": "first"}, "seq": 2}),
            serde_json::json!({"item": "turn.done", "data": {}, "seq": 3}),
            serde_json::json!({"item": "user", "data": {"text": "second"}, "seq": 4}),
        ];
        assert_eq!(fork_cut(&items, 1), Some((3, "second".to_string())));
        assert_eq!(fork_cut(&items, 2), Some((1, "first".to_string())));
        assert_eq!(fork_cut(&items, 3), None);
        assert_eq!(fork_cut(&items, 0), None);
    }

    /// A run of deltas ahead of the message is one item
    /// of the array the server counts `at_item` in.
    #[test]
    fn fork_at_n_counts_a_run_of_deltas_as_one_item() {
        let items: Vec<serde_json::Value> = vec![
            serde_json::json!({"item": "session", "data": {}, "seq": 1}),
            serde_json::json!({"item": "user", "data": {"text": "first"}, "seq": 2}),
            serde_json::json!({"item": "text.delta", "data": {"text": "a"}, "seq": 3}),
            serde_json::json!({"item": "text.delta", "data": {"text": "b"}, "seq": 4}),
            serde_json::json!({"item": "text.delta", "data": {"text": "c"}, "seq": 5}),
            serde_json::json!({"item": "turn.done", "data": {}, "seq": 6}),
            serde_json::json!({"item": "user", "data": {"text": "second"}, "seq": 7}),
        ];
        // The server's array: header, session, user, the merged run,
        // turn.done, user; the cut is turn.done, at 4.
        assert_eq!(fork_cut(&items, 1), Some((4, "second".to_string())));
        assert_eq!(fork_cut(&items, 2), Some((1, "first".to_string())));
    }

    #[test]
    fn compact_and_undo_read_the_servers_answer() {
        let port = spawn_fake_server();
        let http_client = Client::new(&ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        });
        assert!(!http_client.compact("s1").unwrap());
        let err = http_client.undo("s1", "t9", false).unwrap_err();
        assert_eq!(err.to_string(), "src/a.rs changed since this turn");
    }

    #[test]
    fn resuming_an_unknown_id_errors_and_leaves_the_current_session_untouched() {
        let port = spawn_fake_server();
        let info = ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        };
        let http_client = Client::new(&info);
        let mut app = App::new("s0".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::TextDelta {
            text: "still here".into(),
        });

        let Err(err) = resume(&mut app, &http_client, "unknown") else {
            panic!("an unknown id resumed");
        };
        assert!(err.to_string().contains("unknown"));
        assert_eq!(app.status.session_id.as_deref(), Some("s0"));
        assert_eq!(
            app.transcript.visible_lines(true),
            vec!["still here".to_string()]
        );
    }

    /// A steer's 409 and a turn's 409 read as busy
    /// (the message is queued), a refusal carries the server's reason, a
    /// `!` card posts, and an undo counts the files it wrote back.
    #[test]
    fn the_parity_routes_read_the_servers_answers() {
        let port = spawn_fake_server();
        let http_client = Client::new(&ServeInfo {
            port,
            token: "test-token".into(),
            pid: 0,
        });
        assert_eq!(
            http_client.steer("s1", "also docs", None).unwrap(),
            Sent::Busy
        );
        let turn = Outgoing::plain("go", None);
        assert_eq!(http_client.send_turn("s1", &turn).unwrap(), Sent::Accepted);
        assert_eq!(http_client.send_turn("busy", &turn).unwrap(), Sent::Busy);
        assert_eq!(
            http_client.send_turn("bad", &turn).unwrap_err().to_string(),
            "a.exe: not an image or text"
        );
        http_client
            .post_shell("s1", "ls", "a\n", Some(0), false)
            .unwrap();
        assert_eq!(http_client.undo("s1", "t1", false).unwrap(), 2);
    }

    /// The built `omnix` binary beside this test binary, refused when any
    /// source it is built from is newer (a stale binary would keep a test
    /// green); it fails, never skips, when missing.
    fn fresh_omnix() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap().parent().unwrap();
        let bin = dir.join(format!("omnix{}", std::env::consts::EXE_SUFFIX));
        let built = std::fs::metadata(&bin)
            .and_then(|m| m.modified())
            .unwrap_or_else(|e| {
                panic!(
                    "{} is missing ({e}): run `cargo test -p omnix-app`, which builds it",
                    bin.display()
                )
            });
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut newest = std::time::SystemTime::UNIX_EPOCH;
        let mut stack = vec![root.join("src"), root.join("../../crates/omnix/src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(m) = entry.metadata().and_then(|m| m.modified()) {
                    newest = newest.max(m);
                }
            }
        }
        assert!(
            built >= newest,
            "{} is older than its sources: rebuild it with `cargo build -p omnix-app`",
            bin.display()
        );
        bin
    }

    /// Kills the server a test started, by its pid, however the test ends.
    struct Served {
        child: std::process::Child,
        _user: tempfile::TempDir,
    }

    impl Drop for Served {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// A `!` line end to end through the real server's terminal routes:
    /// the session's pty runs it, its output and code come back past the
    /// shell's prompt and echo, a `cd` holds for the next line, and the
    /// posted card is the session's last log item.
    #[test]
    fn a_bang_line_runs_in_the_real_servers_terminal_and_logs_its_card() {
        let home = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join("inner")).unwrap();
        let child = omnix::process::command(fresh_omnix())
            .args(["serve", "--port", "0"])
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let served = Served { child, _user: user };
        let deadline = std::time::Instant::now() + HANG_GUARD;
        let info = loop {
            if let Ok(Some(info)) = client::read_serve_info(home.path())
                && Client::new(&info).health().unwrap_or(false)
            {
                break info;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server never answered"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let http_client = Client::new(&info);
        let session = http_client
            .create_session("chat", cwd.path().to_str())
            .unwrap();
        let mut term = open_shell(&http_client, &session).unwrap();
        let none = AtomicBool::new(false);
        let out = term.run("echo omnix-bang-ok", &none).unwrap();
        assert_eq!(out.output.trim(), "omnix-bang-ok", "{out:?}");
        assert_eq!(out.exit_code, Some(0));
        term.run("cd inner", &none).unwrap();
        let here = if cfg!(windows) {
            "(Get-Location).Path"
        } else {
            "pwd"
        };
        let where_now = term.run(here, &none).unwrap();
        assert!(where_now.output.trim().ends_with("inner"), "{where_now:?}");
        http_client
            .post_shell(
                &session,
                "echo omnix-bang-ok",
                &out.output,
                out.exit_code,
                false,
            )
            .unwrap();
        let items = http_client.read_log(&session, 0, None).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last["item"], "shell");
        assert_eq!(last["data"]["command"], "echo omnix-bang-ok");
        assert_eq!(last["data"]["exit_code"], 0);
        term.close();
        drop(served);
    }

    /// What a terminal of `rows` by `cols` shows after `bytes`, every row
    /// that scrolled off the top kept above it: printed characters, line
    /// feeds and carriage returns, and the CSI moves and erases crossterm
    /// and ConPTY write (cursor position, column, up, down, forward, back,
    /// erase in line and display, erase characters, scroll up); every other
    /// sequence is dropped. A client that redraws only the cells that
    /// changed reads whole here, as it does on a screen.
    fn screen_rows(bytes: &[u8], rows: usize, cols: usize) -> Vec<String> {
        screen_state(bytes, rows, cols).0
    }

    /// `screen_rows` and where the cursor stands, row and column from 0:
    /// what a terminal reports to a cursor position ask.
    fn screen_state(bytes: &[u8], rows: usize, cols: usize) -> (Vec<String>, (usize, usize)) {
        let text = String::from_utf8_lossy(bytes);
        let mut grid = vec![vec![' '; cols]; rows];
        let mut gone: Vec<Vec<char>> = Vec::new();
        let (mut r, mut c) = (0usize, 0usize);
        let mut chars = text.chars().peekable();
        let scroll = |grid: &mut Vec<Vec<char>>, gone: &mut Vec<Vec<char>>| {
            gone.push(grid.remove(0));
            grid.push(vec![' '; cols]);
        };
        while let Some(ch) = chars.next() {
            match ch {
                '\u{1b}' => match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        let mut fin = ' ';
                        for p in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&p) {
                                fin = p;
                                break;
                            }
                            params.push(p);
                        }
                        let nums: Vec<usize> = params
                            .trim_start_matches('?')
                            .split(';')
                            .map(|n| n.parse().unwrap_or(0))
                            .collect();
                        let n = nums.first().copied().unwrap_or(0).max(1);
                        match fin {
                            'H' | 'f' => {
                                r = nums.first().copied().unwrap_or(1).max(1) - 1;
                                c = nums.get(1).copied().unwrap_or(1).max(1) - 1;
                            }
                            'G' => c = n - 1,
                            'd' => r = n - 1,
                            'A' => r = r.saturating_sub(n),
                            'B' => r += n,
                            'C' => c += n,
                            'D' => c = c.saturating_sub(n),
                            'S' => {
                                for _ in 0..n {
                                    scroll(&mut grid, &mut gone);
                                }
                            }
                            'X' => {
                                let to = (c + n).min(cols);
                                grid[r.min(rows - 1)][c.min(to)..to].fill(' ');
                            }
                            'K' => {
                                let row = &mut grid[r.min(rows - 1)];
                                let (from, to) = match nums.first().copied().unwrap_or(0) {
                                    1 => (0, c.min(cols - 1) + 1),
                                    2 => (0, cols),
                                    _ => (c.min(cols), cols),
                                };
                                row[from..to].fill(' ');
                            }
                            'J' if nums.first().copied().unwrap_or(0) == 2 => {
                                grid = vec![vec![' '; cols]; rows];
                            }
                            'J' => {
                                grid[r.min(rows - 1)][c.min(cols)..].fill(' ');
                                for row in grid.iter_mut().skip(r + 1) {
                                    row.fill(' ');
                                }
                            }
                            _ => {}
                        }
                        r = r.min(rows - 1);
                    }
                    Some(']') => {
                        while let Some(p) = chars.next() {
                            if p == '\u{7}' {
                                break;
                            }
                            if p == '\u{1b}' {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\r' => c = 0,
                '\n' => {
                    if r + 1 == rows {
                        scroll(&mut grid, &mut gone);
                    } else {
                        r += 1;
                    }
                }
                '\u{8}' => c = c.saturating_sub(1),
                ch if ch.is_control() => {}
                ch => {
                    if c >= cols {
                        c = 0;
                        if r + 1 == rows {
                            scroll(&mut grid, &mut gone);
                        } else {
                            r += 1;
                        }
                    }
                    grid[r][c] = ch;
                    c += 1;
                }
            }
        }
        let shown = gone
            .into_iter()
            .chain(grid)
            .map(|row| row.into_iter().collect::<String>().trim_end().to_string())
            .collect();
        (shown, (r, c.min(cols - 1)))
    }

    #[test]
    fn the_screen_model_applies_moves_and_erases() {
        let bytes = b"hello world\r\n\x1b[1;7Hthere\x1b[2;1Hx\x1b[3Cy\x1b[1;1H\x1b[2X";
        assert_eq!(screen_rows(bytes, 3, 20), ["  llo there", "x   y", ""]);
    }

    /// The real client binary in a real pty against the real server (only a pty
    /// run shows an element is reachable): a `!` line is
    /// logged as its card, `@` lists the session folder's files, Esc Esc on a
    /// fresh session says there is no message to edit, and `/notify off`
    /// writes `tui.json`. The screen is read through `screen_rows`, and the
    /// cursor position asks crossterm makes on a Unix terminal are answered
    /// as a terminal would.
    #[test]
    fn the_real_client_in_a_pty_reaches_its_parity_items() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};

        let home = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join("src")).unwrap();
        std::fs::write(cwd.path().join("src").join("main.rs"), "fn main() {}\n").unwrap();
        let bin = fresh_omnix();
        let child = omnix::process::command(&bin)
            .args(["serve", "--port", "0"])
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let served = Served { child, _user: user };
        let deadline = std::time::Instant::now() + HANG_GUARD;
        let info = loop {
            if let Ok(Some(info)) = client::read_serve_info(home.path())
                && Client::new(&info).health().unwrap_or(false)
            {
                break info;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server never answered"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let http_client = Client::new(&info);

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(&bin);
        cmd.cwd(cwd.path());
        cmd.env("OMNIX_HOME", home.path());
        cmd.env("OMNIX_USER_HOME", served._user.path());
        cmd.env("TERM", "xterm-256color");
        let mut tui = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let screen = Arc::new(Mutex::new(Vec::<u8>::new()));
        {
            let (screen, writer) = (screen.clone(), writer.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = std::io::Read::read(&mut reader, &mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut seen = screen.lock().unwrap();
                    seen.extend_from_slice(&buf[..n]);
                    // A cursor position ask is answered with where the
                    // cursor really stands, as a terminal would, so the
                    // client's inline viewport opens below what is printed.
                    if buf[..n].windows(4).any(|w| w == b"\x1b[6n") {
                        let (_, (r, c)) = screen_state(&seen, 40, 120);
                        let answer = format!("\x1b[{};{}R", r + 1, c + 1);
                        let _ = writer.lock().unwrap().write_all(answer.as_bytes());
                    }
                }
            });
        }
        let send = |text: &str| {
            let mut w = writer.lock().unwrap();
            w.write_all(text.as_bytes()).unwrap();
            w.flush().unwrap();
            std::thread::sleep(Duration::from_millis(150));
        };
        let wait_for = |needle: &str| {
            let deadline = std::time::Instant::now() + HANG_GUARD;
            loop {
                let text = screen_rows(&screen.lock().unwrap(), 40, 120).join("\n");
                if text.contains(needle) {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{needle:?} never showed; the screen read:\n{text}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        wait_for("omnix v");
        let session = http_client.list_sessions().unwrap()[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        for c in "!echo pty-bang-ok".chars() {
            send(&c.to_string());
        }
        send("\r");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let items = http_client.read_log(&session, 0, None).unwrap();
            if let Some(card) = items.iter().find(|i| i["item"] == "shell") {
                assert_eq!(card["data"]["command"], "echo pty-bang-ok");
                assert_eq!(
                    card["data"]["output"].as_str().unwrap().trim(),
                    "pty-bang-ok"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no shell card was logged"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        wait_for("! echo pty-bang-ok");

        send("@");
        send("m");
        send("a");
        wait_for("@src/main.rs");
        send("\x1b");
        for _ in 0..3 {
            send("\x7f");
        }

        send("\x1b");
        send("\x1b");
        wait_for("No previous message to edit.");

        for c in "/notify off".chars() {
            send(&c.to_string());
        }
        send("\r");
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while notify::enabled(home.path()) {
            assert!(
                std::time::Instant::now() < deadline,
                "tui.json never said off"
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        // Ctrl+C on an empty idle composer quits.
        send("\x03");
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            if tui.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() > deadline {
                let _ = tui.kill();
                panic!("the client did not quit on ctrl+c");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Ok(dir) = std::env::var("OMNIX_TUI_PROOF_DIR") {
            let text = screen_rows(&screen.lock().unwrap(), 40, 120).join("\n");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(Path::new(&dir).join("pty-real-client-120.txt"), text).unwrap();
        }
        drop(served);
    }
}

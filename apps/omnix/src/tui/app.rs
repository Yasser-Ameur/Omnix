//! The model layer that ties transcript, status, approval overlay and input
//! together, and the ratatui rendering over them. Kept independent of a real
//! terminal so an end to end test can drive it with `TestBackend` and a fake
//! server (`docs/omnix.md` 4.10 to 4.11).
//!
//! This file also carries the terminal client's whole visual grammar (the
//! working indicator, styled tool cells, markdown rendering, the composer, the
//! slash popup, the approval modal, the footer and the welcome cell), each
//! matching Codex's own terminal grammar. The terminal client also has the
//! composer's `@` files, `!` lines, prompt history and stash, steering and the
//! queue, Esc Esc backtrack, `/copy`, notifications, `/rewind`, a child's own
//! approvals and a model pinned for one turn (`docs/omnix.md` 4.10's "Terminal
//! client"); its pickers draw in `overlays.rs`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line as UiLine, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::Value;

use omnix::mascot;

use crate::tui::approval::{ApprovalState, ChildRef, PendingApproval};
use crate::tui::client::{Client, Outgoing};
use crate::tui::history::History;
use crate::tui::input::{InputBox, Scope, Stash};
use crate::tui::keys::{self, Action};
use crate::tui::rewind::{Cut, Turn};
use crate::tui::slash::SlashPopup;
use crate::tui::status::Status;
use crate::tui::transcript;
use crate::tui::transcript::{ServerEvent, Transcript};
use crate::tui::ultrathink;
use crate::tui::{files, links, markdown, welcome, working};

/// The DESIGN.md terminal mapping (section "the terminal surface line"):
/// `--ink` on the default, `--ink-3` on bright black, `--wait` on yellow,
/// `--ok` on green, `--danger` on red, and never a background.
pub(crate) mod palette {
    use ratatui::style::Color;

    pub const INK: Color = Color::Reset;
    pub const INK_3: Color = Color::DarkGray;
    pub const WAIT: Color = Color::Yellow;
    pub const OK: Color = Color::Green;
    pub const DANGER: Color = Color::Red;
}

/// A side effect the caller (the real event loop in `mod.rs`, or a test
/// driving the model directly) performs after a key or event is handled;
/// `App` never touches the network itself, which is what keeps it testable.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// A turn: its text, `/mode`'s pick, `/model` and
    /// `/effort`'s pins and its `@` files.
    SendTurn(Outgoing),
    /// Enter while a turn runs: `POST /sessions/{id}/steer`.
    Steer(String, Option<String>),
    /// A decision; `session` names a child whose own approval it answers.
    Decide {
        tool_call_id: String,
        allow: bool,
        remember: bool,
        session: Option<String>,
    },
    Abort,
    Resume(String),
    /// The card's Start fresh. `mod.rs`'s loop makes
    /// a session from `fresh` (`POST /sessions`' body), opens it and sends
    /// `turn` there.
    StartFresh {
        fresh: Value,
        turn: crate::tui::client::Outgoing,
    },
    /// `/sessions` (`docs/omnix.md` 4.11): needs a `GET /sessions` call `App` has no
    /// `Client` to make itself, so `mod.rs`'s event loop makes it and turns
    /// the answer into `last_message`, the same indirection `Resume`
    /// already uses for its own network call.
    ListSessions,
    /// `/sessions <repo>`, the rows of one repository
    /// (`sessions::repo_matches`), fetched as `ListSessions` is.
    ListSessionsIn(String),
    /// `/compact idle [on|off]`, the idle compaction
    /// switch read from `GET /doctor` or written with `POST
    /// /settings/compact`; `None` reads it.
    CompactIdle(Option<bool>),
    /// `/mods`, the mods the server runs.
    ListMods,
    /// `/<name> <args>` for a command a mod registered.
    ModRun {
        name: String,
        args: String,
    },
    /// A press, an input or a select on a mod's drawing.
    ModEvent(crate::tui::mods::ModEvent),
    /// `/model`: the session route's candidates, then the
    /// other models its providers offer (`GET /routes`' `models`), which
    /// `mod.rs`'s loop fetches as it does for `ListSessions`.
    ListModels,
    /// `/mcp`: the MCP servers of the session's folder,
    /// `GET /mcp`, which `mod.rs`'s loop fetches as it does for `/model`.
    ListMcp,
    /// `/model <name> [effort]` and `/effort <level>`: the session's model pin and the next
    /// turn's effort, checked against `GET /routes`.
    PinModel(String),
    PinEffort(String),
    /// `/preset` and `/preset <name>`: `GET /presets`, then the
    /// picker or that preset.
    ListPresets,
    PickPreset(String),
    /// `/slot`, `/slot <n>`, `/slot <n> set <text>`
    /// and `/slot <n> clear`, each one call to the slots routes that
    /// `mod.rs`'s loop makes, its answer handed to [`App::slot_answer`].
    Slot(SlotAsk),
    /// `/fork`: forks this whole session through `POST
    /// /sessions/{id}/fork` and resumes the fork, as Codex's `/fork` does;
    /// `mod.rs`'s loop makes both calls, as it does for `Resume`.
    Fork,
    /// `/fork <n>`: forks just before the `n`th most
    /// recent `user` item, as the desktop's Fork from here does, and puts
    /// that message back in the input.
    ForkAt(usize),
    /// A fork cut just before a chosen message (Esc Esc, or `/rewind`'s
    /// conversation), its text put back in the composer.
    ForkCut(Cut),
    /// Esc Esc on an idle session: read the log for the picker.
    OpenBacktrack,
    /// `/rewind`: read the log for the turn picker.
    OpenRewind,
    /// `/rewind`'s choice: `undo` the turns (newest first) when `code`,
    /// then fork at `cut` when `conversation`.
    Rewind {
        cut: Cut,
        undo: Vec<String>,
        conversation: bool,
        code: bool,
    },
    /// `/compact`: `POST /sessions/{id}/compact`, never a
    /// turn; the `compaction` item it logs draws the line.
    Compact,
    /// `/undo` once confirmed, or `/redo`: `POST
    /// /sessions/{id}/turns/{turn}/undo` or `/redo`.
    Undo {
        turn: String,
        redo: bool,
    },
    /// A `!` line, run in the session's terminal; and Esc stopping it.
    Shell(String),
    StopShell,
    /// The session folder's files, for the `@` popup.
    LoadFiles,
    /// `/copy`: the text and what the status line calls it.
    Copy {
        text: String,
        label: String,
    },
    /// A terminal notification (OSC 9, OSC 777, the bell).
    Notify(String),
    /// `/notify on` or `off`, kept in `~/.omnix/tui.json`.
    SetNotify(bool),
    /// Follow a child agent's own stream, for its approvals, and let it go
    /// once the child runs no more.
    FollowChild(String),
    UnfollowChild(String),
    Quit,
    /// Dictation (4.13) is local I/O, not a server call: `mod.rs`'s event
    /// loop drives a `DictationController` directly on these two instead of
    /// routing them through `apply_command`'s `Client`.
    StartDictation,
    StopDictation,
    /// `/sandbox <mode>`, once chosen (an `unconfined` once confirmed):
    /// `POST /sessions/{id}/sandbox`.
    SetSandbox(String),
    /// `/new`, `/apply`, `/goal`, `/loop` and `/best-of`, run by `mod.rs`'s
    /// loop through `goals::run`.
    Track(crate::tui::goals::Ask),
    /// `/status`: the session's row read through `GET /sessions` and
    /// drawn as [`status_text`].
    Status,
    /// `/search <text>`: `GET /search`, its hits opened in
    /// a picker by `mod.rs`'s loop.
    Search(String),
    /// `/sessions archived`: the archived rows alone.
    ListArchived,
    /// `/archive`, `/unarchive`, `/pin` or `/unpin` on the open
    /// session, the verb as the route names it.
    SetFlag(String),
    /// `/usage`: `GET /sessions/{id}/usage` as a table.
    Usage,
    /// `/continue`: a waiting turn goes on at once.
    Continue,
}

/// The sandbox modes `/sandbox` offers, narrowest first.
pub const SANDBOX_MODES: [&str; 3] = ["read-only", "workspace-write", "unconfined"];

/// `/sandbox`'s picker: choosing a mode, or confirming
/// `unconfined`, whose No is selected first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPicker {
    Choose { selected: usize },
    ConfirmUnconfined { yes: bool },
}

/// The row's `sandbox` as one line and its reason under it.
pub fn sandbox_line(sandbox: &serde_json::Value) -> String {
    let mode = sandbox["mode"].as_str().unwrap_or("unknown");
    let enforcement = sandbox["enforcement"].as_str().unwrap_or("unknown");
    let mut out = format!("Sandbox: {mode} ({enforcement})");
    if let Some(reason) = sandbox["reason"].as_str() {
        out.push_str(&format!("\n  {reason}"));
    }
    out
}

/// `/status`: the session, its route, and its sandbox, with the CLI note
/// on a `claude_code` or `codex` route, whose CLI runs its own commands.
pub fn status_text(row: &serde_json::Value, route: Option<&str>) -> String {
    let id = row["id"].as_str().unwrap_or("?");
    let mut out = format!("Session {id}");
    if let Some(route) = route {
        out.push_str(&format!(" \u{2022} {route}"));
    }
    if let Some(mode) = row["mode"].as_str() {
        out.push_str(&format!(" \u{2022} mode {mode}"));
    }
    out.push('\n');
    out.push_str(&sandbox_line(&row["sandbox"]));
    let provider = route.and_then(|r| r.split('/').next());
    if let Some(cli @ ("claude_code" | "codex")) = provider {
        out.push_str(&format!(
            "\n  The {cli} CLI runs its own commands under its own settings; this mode reaches only Omnix's own tools."
        ));
    }
    out
}

/// A `run_command` or `apply_patch` call asking for a wider sandbox: its
/// mode and justification.
pub fn escalation_of(name: &str, input: &serde_json::Value) -> Option<(String, String)> {
    omnix::tools::sandbox::escalates(name, input).then(|| {
        (
            input["sandbox"].as_str().unwrap_or_default().to_string(),
            input["justification"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    })
}

/// Where a dictation cycle is; the status line names the two active phases
/// verbatim ("listening", "transcribing") per 4.13.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DictationPhase {
    #[default]
    Idle,
    Listening,
    Transcribing,
}

/// What a `/slot` line asks of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotAsk {
    List,
    Get(u64),
    Set(u64, String),
    Clear(u64),
}

/// `/slot` when its arguments are not one of the four forms.
pub const SLOT_USAGE: &str = "/slot [n] [set <text>|clear], n from 1 to 10";

/// `/slot`'s arguments (`docs/omnix.md` 4.10's "Prompt slots", the cases in
/// `slot_cases.json` the desktop's `parseSlot` reads too): nothing, a
/// number, a number and `set <text>` (the text may run on to the lines
/// below), or a number and `clear`. Whitespace is ASCII's alone (space,
/// tab, newline, form feed, carriage return), the desktop's rule too, so
/// U+0085 or U+FEFF is part of a word in both.
pub fn parse_slot(arg: &str) -> Result<SlotAsk, &'static str> {
    let ws = |c: char| c.is_ascii_whitespace();
    let arg = arg.trim_matches(ws);
    if arg.is_empty() {
        return Ok(SlotAsk::List);
    }
    let (n, rest) = arg.split_once(ws).unwrap_or((arg, ""));
    // Digits with no leading zero, as the route takes them: `parse` alone
    // would take `+3` and `03`.
    let n = Some(n)
        .filter(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.starts_with('0'))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| (1..=10).contains(n))
        .ok_or(SLOT_USAGE)?;
    let rest = rest.trim_start_matches(ws);
    let (verb, text) = rest.split_once(ws).unwrap_or((rest, ""));
    let text = text.trim_matches(ws);
    match verb {
        "" => Ok(SlotAsk::Get(n)),
        "clear" if text.is_empty() => Ok(SlotAsk::Clear(n)),
        "set" if !text.is_empty() => Ok(SlotAsk::Set(n, text.to_string())),
        _ => Err(SLOT_USAGE),
    }
}

/// A list to pick one row from (Esc Esc's messages, `/rewind`'s turns,
/// `/history`'s prompts): its title, each row's words and value, and the
/// highlighted row.
#[derive(Debug, Clone, PartialEq)]
pub struct Picker<T> {
    pub title: String,
    pub rows: Vec<(String, T)>,
    /// One muted line of description per row, as the slash popup has.
    pub notes: Vec<String>,
    pub selected: usize,
}

impl<T: Clone> Picker<T> {
    pub fn new(title: &str, rows: Vec<(String, T)>) -> Self {
        Picker {
            title: title.to_string(),
            rows,
            notes: Vec::new(),
            selected: 0,
        }
    }

    /// The rows' descriptions, in row order.
    pub fn with_notes(mut self, notes: Vec<String>) -> Self {
        self.notes = notes;
        self
    }

    /// Up, Down, a digit, Enter or Esc: `Some(Some(value))` once a row is
    /// chosen, `Some(None)` once closed, `None` while still open.
    fn key(&mut self, code: KeyCode) -> Option<Option<T>> {
        let n = self.rows.len();
        match code {
            KeyCode::Up if n > 0 => self.selected = (self.selected + n - 1) % n,
            KeyCode::Down if n > 0 => self.selected = (self.selected + 1) % n,
            KeyCode::Enter => return Some(self.rows.get(self.selected).map(|r| r.1.clone())),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    return Some(Some(self.rows[i].1.clone()));
                }
            }
            KeyCode::Esc => return Some(None),
            _ => {}
        }
        None
    }
}

/// `/rewind` once a turn is chosen: the three ways back, Claude Code's
/// `/rewind` words.
pub const REWIND_MODES: [&str; 3] = ["conversation", "code", "both"];

/// `/rewind`'s two steps.
#[derive(Debug, Clone, PartialEq)]
pub enum RewindPicker {
    Turns(Picker<Turn>),
    Mode { turn: Turn, selected: usize },
}

/// A message posted as a steer and not logged yet: drawn as
/// `Steering <text>` at the foot of the transcript until a `user` item
/// with `steer: true`, the same text and read after the post replaces it.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSteer {
    pub text: String,
    /// How many items this client had read when it posted.
    pub after: u64,
}

/// What a `/model` pin sends: the model id and the provider of the entry
/// it matched.
#[derive(Debug, Clone, PartialEq)]
pub struct PinnedModel {
    pub model: String,
    pub provider: Option<String>,
    /// The efforts that model takes (`GET /routes`' `efforts`).
    pub efforts: Vec<String>,
}

/// What a `/preset` pick sends: the preset's name, its model
/// and effort kept for the footer and for `ultrathink`.
#[derive(Debug, Clone, PartialEq)]
pub struct PresetPick {
    pub name: String,
    pub model: String,
    pub effort: Option<String>,
}

/// The server's permission modes `/permissions` takes (`docs/omnix.md` 4.10's Mode
/// per turn), `ask` read as `default`.
pub const PERMISSION_MODES: [&str; 7] = [
    "default",
    "plan",
    "acceptEdits",
    "dontAsk",
    "bypassPermissions",
    "auto",
    "ask",
];

/// A session the `GET /events` firehose names: what the child watch and
/// the finished-turn notification read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RowInfo {
    pub parent: Option<String>,
    pub state: String,
    pub title: String,
    pub agent: Option<String>,
    /// The row's `resume_warn_at`, `capability` and
    /// `cwd`, what `resume_warning::fresh` reads.
    pub resume: Value,
}

impl RowInfo {
    pub fn of(row: &Value) -> RowInfo {
        RowInfo {
            parent: row["parent"].as_str().map(String::from),
            state: row["state"].as_str().unwrap_or_default().to_string(),
            title: row["title"].as_str().unwrap_or_default().to_string(),
            agent: row["agent"].as_str().map(String::from),
            resume: serde_json::json!({
                "resume_warn_at": row["resume_warn_at"],
                "capability": row["capability"],
                "cwd": row["cwd"],
            }),
        }
    }
}

pub struct App {
    pub transcript: Transcript,
    pub status: Status,
    pub approval: ApprovalState,
    pub input: InputBox,
    pub utf8: bool,
    pub last_route_line: Option<String>,
    pub last_message: Option<String>,
    last_esc: Option<Instant>,
    /// `[dictation] key` (4.13), parsed once at startup by
    /// `crate::tui::dictation`'s caller and handed in here so `keys::map_key`
    /// knows which key to treat as `Action::Dictate`.
    pub dictation_key: KeyCode,
    /// `/voice` arms or disarms the key; disarmed, `Action::Dictate` does
    /// nothing, so a key that also serves another binding is not silently
    /// stolen for a user who never asked for dictation.
    pub voice_armed: bool,
    pub dictation_phase: DictationPhase,
    /// The popup: only its selection lives here, since whether it
    /// shows at all is derived from the input box's current line
    /// (`slash::should_show`).
    pub slash_popup: SlashPopup,
    /// `?` on an empty line opens the shortcut table; any key
    /// closes it again.
    pub shortcuts_open: bool,
    /// Which of the approval overlay's three options is
    /// highlighted, cycled by Up/Down and confirmed by Enter.
    pub approval_selected: usize,
    /// Whether the working indicator may shimmer, read once at
    /// startup from `COLORTERM`/`NO_COLOR`/`OMNIX_REDUCED_MOTION` by
    /// `mod.rs`'s caller so the model layer stays free of environment
    /// lookups during a redraw.
    pub shimmer_enabled: bool,
    /// Each turn whose `checkpoint.files` named a file, oldest first, and
    /// whether its last `undo` or `redo` left it undone: what
    /// `/undo` and `/redo` act on.
    pub checkpoints: Vec<Checkpoint>,
    /// `/undo`'s confirmation, open until `a`/Enter posts it or `d`/Esc
    /// drops it.
    pub undo_confirm: Option<Checkpoint>,
    /// A message held while its card asks whether to
    /// resume the idle session or start fresh, with the new session's body.
    resume_ask: Option<(String, Value)>,
    /// `/sandbox`'s picker while it is open.
    pub sandbox_picker: Option<SandboxPicker>,
    /// `/mode`'s pick: the `mode` every later turn
    /// sends until another pick or a resume clears it.
    pub mode: Option<String>,
    /// The session's folder: what `@` lists and
    /// reads and what transcript paths are shown from.
    pub cwd: Option<PathBuf>,
    /// The folder's files once `@` asked for them (`files::list`), and
    /// whether the ask is out.
    pub files: Option<Vec<String>>,
    files_asked: bool,
    /// The `@` popup's highlighted row, and the word Esc closed it on.
    pub at_selected: usize,
    at_closed_on: Option<String>,
    /// `~/.omnix/history.jsonl` (`history.rs`).
    pub history: History,
    /// Steers posted and not logged yet, the messages Tab queued, and
    /// whether a Stop is on its way (the desktop's rules).
    pub steers: Vec<PendingSteer>,
    pub queue: Vec<String>,
    pub stopping: bool,
    /// How many of this session's items were read: a steer is settled only
    /// by a `user` item read after its post.
    seen: u64,
    /// False while a log is replayed (a resume, a fork): a replayed
    /// `turn.done` sends no queue and a replayed approval notifies no one.
    pub live: bool,
    /// What an event asked for beside drawing (a queued message going out,
    /// a notification, a child to follow), drained by `mod.rs`'s loop.
    pub outbox: Vec<Command>,
    /// The mods' drawings, statuses, toasts and commands.
    pub mods: crate::tui::mods::Mods,
    /// Esc Esc's message picker, `/rewind`'s, and `/history`'s.
    pub backtrack: Option<Picker<Cut>>,
    pub rewind: Option<RewindPicker>,
    pub history_popup: Option<Picker<String>>,
    /// `/slot`'s picker, each row's slot number, and
    /// the ten slots `GET /slots` last answered.
    pub slot_popup: Option<Picker<u64>>,
    slots: Vec<Value>,
    /// Every `assistant` item's text, oldest first: what `/copy` copies.
    pub replies: Vec<String>,
    /// Notifications on (`tui.json`), and whether the terminal takes OSC 8.
    pub notify_on: bool,
    pub osc8: bool,
    pub link_files: links::Files,
    /// The transcript's markdown links, parsed once per paragraph.
    pub markdown_links: links::MarkdownCache,
    /// `/model`'s pin, held for the session, with the effort
    /// its second argument gave; `/effort`'s for the next turn alone.
    pub pin_model: Option<PinnedModel>,
    pub session_effort: Option<String>,
    pub pin_effort: Option<String>,
    /// The effort the running turn runs at, what its send resolved and a
    /// steer's `ultrathink` raised; none for a turn
    /// this client did not start.
    turn_effort: Option<String>,
    /// The provider the running turn routed to, from its `route` items.
    turn_provider: Option<String>,
    turn_model: Option<String>,
    /// The level a steer asked for and the server took, until the loop's
    /// own `raised` route item says the turn runs at it.
    asked_effort: Option<String>,
    /// `/preset`'s pick, sent as `preset` on every turn of the
    /// session; a `/model` pin replaces it.
    pub preset: Option<PresetPick>,
    /// `GET /presets`' rows the picker shows, and the picker.
    presets: Vec<Value>,
    pub preset_popup: Option<Picker<String>>,
    /// `GET /routes`' table and this session's capability: whose efforts
    /// an `ultrathink` turn reads.
    routes: Vec<Value>,
    capability: String,
    /// The last `!` card this client posted, as its thread returned it:
    /// what `!!` sends, since the logged item may still be on its way.
    pub last_card: Option<ShellCard>,
    /// The one turn effort the last send took, given back if it fails.
    spent_effort: Option<String>,
    /// The `!` line running, if one is, and since when.
    pub shell_running: Option<String>,
    pub shell_since: Option<Instant>,
    /// Every session the firehose named, and the children followed.
    pub rows: HashMap<String, RowInfo>,
    pub followed: HashSet<String>,
    /// Children's own open approvals, oldest first.
    pub child_approvals: Vec<PendingApproval>,
    /// The status line's `goal 3/20` and
    /// `loops 2`.
    pub track: crate::tui::goals::Track,
    /// `/search`'s picker while it is open.
    pub search: Option<crate::tui::search::SearchPicker>,
    /// The last turn's cache share, the status line's `cache N%
    /// hit`.
    pub cache_hit: Option<u64>,
    /// When the running turn's usage limit wait ends, while it
    /// waits: its notice under the transcript, formatted as it is
    /// drawn.
    pub waiting_until: Option<i64>,
}

/// `/mode`'s words and the mode string each sends (`docs/omnix.md` 4.10's Mode per
/// turn), in the desktop picker's order.
pub const MODES: &[(&str, &str, &str)] = &[
    ("ask", "default", "asks before edits and commands"),
    (
        "auto",
        "auto",
        "Claude Code's classifier decides, risky calls still ask",
    ),
    (
        "edits",
        "acceptEdits",
        "file edits run unasked, commands still ask",
    ),
    ("plan", "plan", "reads and plans, changes nothing"),
    (
        "bypass",
        "bypassPermissions",
        "nothing asks, nothing is checked",
    ),
];

/// One turn `/undo` can write back: its id and the files it changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    pub turn: String,
    pub files: Vec<String>,
    pub undone: bool,
}

/// A `!` card as posted: its command, output and exit code.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellCard {
    pub command: String,
    pub output: String,
    pub exit_code: Option<i64>,
}

/// When a running `!` line's row adds that Esc stops a shell left waiting.
pub const SHELL_HINT_AFTER: Duration = Duration::from_secs(10);

/// The most of a child's name the approval overlay shows.
const CHILD_NAME_CHARS: usize = 40;

/// How many rows `text` takes wrapped by words at `width` columns, as the
/// overlay's paragraph wraps it; a word longer than the width breaks.
fn wrapped_rows(text: &str, width: usize) -> usize {
    wrap_words(text, width).len()
}

/// The columns `text` takes on a terminal (a wide character two).
fn cols(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text` wrapped by words at `width` columns of display width (a wide
/// character counts two), a word wider than the width broken; always at
/// least one row.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    for word in text.split(' ') {
        let used = rows.last().map_or(0, |r| cols(r));
        if used > 0 && used + 1 + cols(word) <= width {
            let last = rows.last_mut().expect("one row");
            last.push(' ');
            last.push_str(word);
            continue;
        }
        if used > 0 {
            rows.push(String::new());
        }
        for c in word.chars() {
            let last = rows.last_mut().expect("one row");
            let mut buf = [0u8; 4];
            if !last.is_empty() && cols(last) + cols(c.encode_utf8(&mut buf)) > width {
                rows.push(String::new());
            }
            rows.last_mut().expect("one row").push(c);
        }
    }
    rows
}

/// The route's words before the first turn, on the footer, the welcome
/// box and `/route` alike (one constant).
pub const NO_ROUTE: &str = "no route yet";

/// The unix seconds now, for the history file.
fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `capability`'s row of `GET /routes`' table, else the default route's.
/// A route whose CLI fixes its effort at launch, so a steer's raise reaches
/// the turn chained after it, not the one running.
fn is_cli_provider(provider: &str) -> bool {
    matches!(provider, "claude_code" | "codex")
}

fn route_of<'a>(table: &'a [Value], capability: &str) -> Option<&'a Value> {
    table
        .iter()
        .find(|r| r["capability"] == capability)
        .or_else(|| table.iter().find(|r| r["capability"] == "default"))
}

/// A route's candidates, then its `models` entries.
fn route_entries(route: &Value) -> Vec<Value> {
    let list = |key: &str| route[key].as_array().cloned().unwrap_or_default();
    let mut out = list("candidates");
    out.extend(list("models"));
    out
}

/// A preset's model and effort as the picker and the footer word them.
fn preset_words(preset: &Value) -> String {
    let model = preset["model"].as_str().unwrap_or_default();
    match preset["effort"].as_str() {
        Some(effort) => format!("{model} {effort}"),
        None => model.to_string(),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

impl App {
    pub fn new(session_id: String, utf8: bool, dictation_key: KeyCode) -> Self {
        Self::new_with_shimmer(
            session_id,
            utf8,
            dictation_key,
            working::shimmer_enabled_from_env(),
        )
    }

    /// The full constructor `mod.rs` uses; `new` is the test convenience
    /// that reads the environment itself, kept so every existing test call
    /// site stays unchanged.
    pub fn new_with_shimmer(
        session_id: String,
        utf8: bool,
        dictation_key: KeyCode,
        shimmer_enabled: bool,
    ) -> Self {
        let mut status = Status::new();
        status.session_id = Some(session_id);
        App {
            transcript: Transcript::new(),
            status,
            approval: ApprovalState::default(),
            input: InputBox::new(),
            utf8,
            last_route_line: None,
            last_message: None,
            last_esc: None,
            dictation_key,
            voice_armed: false,
            dictation_phase: DictationPhase::Idle,
            slash_popup: SlashPopup::new(),
            shortcuts_open: false,
            approval_selected: 0,
            shimmer_enabled,
            checkpoints: Vec::new(),
            undo_confirm: None,
            resume_ask: None,
            sandbox_picker: None,
            mode: None,
            cwd: None,
            files: None,
            files_asked: false,
            at_selected: 0,
            at_closed_on: None,
            history: History::default(),
            steers: Vec::new(),
            queue: Vec::new(),
            stopping: false,
            seen: 0,
            live: true,
            outbox: Vec::new(),
            mods: Default::default(),
            backtrack: None,
            rewind: None,
            history_popup: None,
            slot_popup: None,
            slots: Vec::new(),
            replies: Vec::new(),
            notify_on: false,
            osc8: false,
            link_files: links::Files::default(),
            markdown_links: links::MarkdownCache::default(),
            pin_model: None,
            session_effort: None,
            turn_effort: None,
            turn_provider: None,
            turn_model: None,
            asked_effort: None,
            pin_effort: None,
            preset: None,
            presets: Vec::new(),
            preset_popup: None,
            routes: Vec::new(),
            capability: "default".to_string(),
            shell_running: None,
            shell_since: None,
            last_card: None,
            spent_effort: None,
            rows: HashMap::new(),
            followed: HashSet::new(),
            child_approvals: Vec::new(),
            track: Default::default(),
            search: None,
            cache_hit: None,
            waiting_until: None,
        }
    }

    /// The session folder, which the transcript shows paths from too.
    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.transcript.cwd = Some(cwd.to_string_lossy().into_owned());
        self.cwd = Some(cwd);
        self.files = None;
        self.files_asked = false;
    }

    fn session_id(&self) -> String {
        self.status.session_id.clone().unwrap_or_default()
    }

    /// One `mod.*` frame from the firehose.
    pub fn on_mod_frame(&mut self, kind: &str, data: &serde_json::Value) {
        self.mods.on_frame(kind, data);
        // A row for the session on screen lands in its transcript (after
        // the reply streaming, if one is); a timer's or another session's
        // is the flash line.
        for (session, row) in std::mem::take(&mut self.mods.logged) {
            if session.is_some() && session == self.status.session_id {
                self.transcript.push_row_after_reply(row);
            } else {
                self.last_message = Some(row);
            }
        }
        // A pane opened with `focus` takes the keys while the prompt has
        // them over an empty composer.
        if let Some(pane) = self.mods.wants_focus.take()
            && self.overlay().is_none()
            && self.input.text().is_empty()
            && self.mods.focus.is_none()
        {
            let session = self.status.session_id.clone();
            self.mods.focus_pane(session.as_deref(), &pane);
        }
    }

    /// The `/` popup's rows: the client's commands, then the mods' whose
    /// name is not one of them.
    fn slash_rows(&self, query: &str) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = SlashPopup::filtered(query)
            .into_iter()
            .map(|(n, d)| (n.to_string(), d.to_string()))
            .collect();
        let lower = query.to_ascii_lowercase();
        for (name, desc) in self.mods.commands() {
            if name.starts_with(&lower) && !rows.iter().any(|(n, _)| *n == name) {
                rows.push((name, desc));
            }
        }
        rows
    }

    /// Inserts a transcript at the end of the input, wrapped in
    /// `crate::tui::dictation::mark`'s marker pair, and drops the phase back
    /// to idle. The input box has no interior cursor to insert at (`4.13`'s
    /// "at the input cursor" reads, for this one line editor, as "wherever
    /// typing would land next"), so this appends the same way a typed
    /// character would.
    pub fn insert_dictated_text(&mut self, marked: &str) {
        for c in marked.chars() {
            self.input.insert(c);
        }
        self.dictation_phase = DictationPhase::Idle;
    }

    /// A failed capture or transcription (4.13: "a failure prints one line
    /// on the status line, never a panic") never touches the input box.
    pub fn dictation_failed(&mut self, message: &str) {
        self.last_message = Some(format!("dictation: {message}"));
        self.dictation_phase = DictationPhase::Idle;
    }

    /// `/resume <id>` (`docs/omnix.md` 4.11): drops the current session's
    /// transcript and status in favour of the resumed one's, right before
    /// `mod.rs`'s `attach` replays that session's log into the now empty
    /// transcript. A fresh `Status` rather than mutating fields one at a
    /// time, so a stat this function forgets to reset (a future field) can
    /// never leak from the old session into the new one's status line.
    /// The steers, the queue and the children's approvals belong to the
    /// session left behind and go with it.
    pub fn begin_resume(&mut self, session_id: String) {
        let cwd = self.transcript.cwd.take();
        self.transcript = Transcript::new();
        self.transcript.cwd = cwd;
        self.status = Status::new();
        self.status.session_id = Some(session_id);
        self.last_route_line = None;
        self.last_message = None;
        self.approval = ApprovalState::default();
        self.checkpoints.clear();
        self.undo_confirm = None;
        self.resume_ask = None;
        self.mode = None;
        self.steers.clear();
        self.queue.clear();
        self.stopping = false;
        self.seen = 0;
        self.replies.clear();
        self.backtrack = None;
        self.rewind = None;
        self.followed.clear();
        self.child_approvals.clear();
        self.pin_model = None;
        self.session_effort = None;
        self.pin_effort = None;
        self.turn_effort = None;
        self.turn_provider = None;
        self.turn_model = None;
        self.asked_effort = None;
        self.preset = None;
        self.last_card = None;
        self.markdown_links = links::MarkdownCache::default();
        // The new session's children already running are followed now,
        // not only once their row next changes.
        let known: Vec<Value> = self
            .rows
            .iter()
            .map(|(id, r)| serde_json::json!({"id": id, "parent": r.parent, "state": r.state, "title": r.title, "agent": r.agent}))
            .collect();
        self.on_rows(&known, true);
        self.search = None;
        self.cache_hit = None;
        self.waiting_until = None;
    }

    /// What the stream carries for the session view beside the
    /// transcript: a wait starting or ending, a turn's cache share.
    pub fn on_side(&mut self, side: &crate::tui::sessions::Side) {
        use crate::tui::sessions::Side;
        match side {
            Side::Waiting { until } => self.waiting_until = Some(*until),
            Side::Resumed => self.waiting_until = None,
            Side::Cache(hit) => self.cache_hit = *hit,
        }
    }

    /// `/search`'s answer: its hits in a picker, or a line saying none;
    /// `older` sessions dropped their oldest items under the index cap.
    pub fn open_search(&mut self, query: &str, hits: Vec<serde_json::Value>, older: usize) {
        if hits.is_empty() {
            let mut said = format!("search: no session holds \"{query}\"");
            if let Some(note) = crate::tui::search::older_note(older) {
                said.push_str(&format!(" ({note})"));
            }
            self.last_message = Some(said);
            return;
        }
        let mut picker = crate::tui::search::SearchPicker::new(query, hits);
        picker.older = older;
        self.search = Some(picker);
    }

    pub fn on_server_event(&mut self, event: &ServerEvent) {
        self.seen += 1;
        if let ServerEvent::Route {
            provider,
            model,
            effort,
        } = event
        {
            self.last_route_line = Some(format!("{provider}/{model}"));
            // What the running turn runs at is the server's last word, a
            // turn another client started included.
            self.turn_effort = effort.clone();
            self.turn_provider = Some(provider.clone());
            self.turn_model = Some(model.clone());
            if self.asked_effort.is_some() && self.asked_effort == *effort {
                self.asked_effort = None;
                self.last_message = Some(format!(
                    "ultrathink: the rest of this turn runs at {}",
                    effort.as_deref().unwrap_or_default()
                ));
            }
        }
        if let ServerEvent::ApprovalNeeded {
            approval_id,
            tool_call_id,
            name,
            input,
        } = event
        {
            self.approval_selected = 0;
            self.approval.open(PendingApproval {
                approval_id: approval_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                input: input.clone(),
                child: None,
            });
            self.notify(format!(
                "Approval needed: {}",
                crate::tui::approval::question(name, input)
            ));
        }
        if let ServerEvent::Error { message, .. } = event {
            self.notify(format!("Error: {message}"));
        }
        // `docs/omnix.md` 4.10 drops an approval card a fork's copy ended on.
        if let ServerEvent::Fork { .. } = event {
            self.approval = Default::default();
        }
        // A card whose call got its result (closed timed out or aborted) or
        // whose turn ended has nothing left to decide: a key would post a
        // decision the server refuses.
        let settled = match (event, &self.approval) {
            (ServerEvent::TurnDone { .. }, _) => true,
            (ServerEvent::ToolResult { id, .. }, ApprovalState::Open(pending)) => {
                *id == pending.tool_call_id
            }
            _ => false,
        };
        if settled {
            self.approval = ApprovalState::default();
        }
        // A turn's end ends its wait, a Stop's included.
        if let ServerEvent::TurnDone { .. } = event {
            self.waiting_until = None;
            self.turn_effort = None;
            self.turn_provider = None;
            self.turn_model = None;
            self.asked_effort = None;
        }
        match event {
            // The latest list a turn logged stands (a steer's chained turn
            // logs it again); one naming no file offers no undo.
            ServerEvent::CheckpointFiles { turn, files } => {
                self.checkpoints.retain(|c| c.turn != *turn);
                if !files.is_empty() {
                    self.checkpoints.push(Checkpoint {
                        turn: turn.clone(),
                        files: files.clone(),
                        undone: false,
                    });
                }
            }
            ServerEvent::Undone { turn, redo, .. } => {
                if let Some(c) = self.checkpoints.iter_mut().find(|c| c.turn == *turn) {
                    c.undone = !redo;
                }
            }
            // A fork's copied turns keep their snapshots with the source.
            ServerEvent::Fork { .. } => self.checkpoints.clear(),
            ServerEvent::Assistant { text } if !text.trim().is_empty() => {
                self.replies.push(text.clone());
            }
            // A logged steer replaces the oldest pending line with its
            // words posted before it was read.
            ServerEvent::User {
                text, steer: true, ..
            } => {
                let seen = self.seen;
                if let Some(i) = self
                    .steers
                    .iter()
                    .position(|s| s.text == *text && seen > s.after)
                {
                    self.steers.remove(i);
                }
            }
            _ => {}
        }
        self.status.apply(event);
        self.transcript.apply(event);
        if let ServerEvent::TurnDone { reason } = event
            && self.live
        {
            self.turn_ended(reason.as_deref());
        }
    }

    /// A live `turn.done`: after a Stop, or one the server ended
    /// as aborted, every pending steer and the queue go back into the
    /// composer; a turn that ended on its own with no steer pending sends
    /// the oldest queued message.
    fn turn_ended(&mut self, reason: Option<&str>) {
        if self.stopping || reason == Some("aborted") {
            self.stopping = false;
            self.hand_back();
        } else if self.steers.is_empty() && !self.queue.is_empty() {
            let text = self.queue.remove(0);
            match self.outgoing(&text) {
                Ok(turn) => self.outbox.push(Command::SendTurn(turn)),
                Err(why) => {
                    self.last_message = Some(why);
                    self.restore(vec![text]);
                }
            }
        }
    }

    /// The steers the server never took and the queue, back in the
    /// composer one per line, ahead of anything typed since.
    fn hand_back(&mut self) {
        let mut items: Vec<String> = self.steers.drain(..).map(|s| s.text).collect();
        items.append(&mut self.queue);
        self.restore(items);
    }

    fn restore(&mut self, mut items: Vec<String>) {
        if items.is_empty() {
            return;
        }
        let typed = self.input.text().to_string();
        if !typed.is_empty() {
            items.push(typed);
        }
        self.input.replace(&items.join("\n"));
    }

    /// A steer carrying `effort` the server took (its 202 means asked): the
    /// turn's running effort moves only when the loop's own `raised` route
    /// item arrives (`on_server_event`). A CLI route's turn keeps its own
    /// and says so when the steer is typed.
    pub fn steer_accepted(&mut self, effort: Option<&str>) {
        let cli = self.turn_provider.as_deref().is_some_and(is_cli_provider);
        if let Some(effort) = effort.filter(|_| !cli) {
            self.asked_effort = Some(effort.to_string());
            self.last_message = Some(format!("ultrathink: asked for {effort}"));
        }
    }

    /// The running turn's model and the efforts it lists, read off the
    /// cached `GET /routes` table by the turn's own last `route` item.
    fn running_efforts(&self) -> Option<(String, Vec<String>)> {
        let (provider, model) = (self.turn_provider.as_ref()?, self.turn_model.as_ref()?);
        let efforts = route_of(&self.routes, &self.capability)
            .map(route_entries)
            .unwrap_or_default()
            .into_iter()
            .find(|e| e["model"] == model.as_str() && e["provider"] == provider.as_str())
            .map(|e| strings(&e["efforts"]))
            .unwrap_or_default();
        Some((model.clone(), efforts))
    }

    /// A steer the server refused (its 409: the turn just ended): the
    /// message joins the queue, and goes at once when nothing runs.
    pub fn steer_refused(&mut self, text: &str) {
        self.asked_effort = None;
        if let Some(i) = self.steers.iter().position(|s| s.text == text) {
            self.steers.remove(i);
        }
        self.queue.push(text.to_string());
        if !self.status.is_running() {
            self.turn_ended(None);
        }
    }

    /// A turn the server refused with a 409 (another one runs): it heads
    /// the queue, sent when that one ends.
    pub fn send_refused(&mut self, turn: &Outgoing) {
        self.queue.insert(0, turn.text.clone());
    }

    /// A send that failed: the pins it spent come back
    /// unless newer ones were set since, and its text comes back into an
    /// empty composer; over typed text it stays in the history, for Up.
    pub fn send_failed(&mut self, turn: &Outgoing, error: &str) {
        let effort = self.spent_effort.take();
        if self.pin_effort.is_none() {
            self.pin_effort = effort;
        }
        if self.input.text().is_empty() {
            self.input.replace(&turn.text);
            self.last_message = Some(format!("send: {error}"));
        } else {
            self.last_message = Some(format!("send: {error}; Up brings the message back"));
        }
    }

    /// A `!` line's thread ended: its card is kept for
    /// `!!` and its error said only while its session is still the open
    /// one, so a line still running across a `/resume` never lands in the
    /// new session.
    pub fn shell_ended(&mut self, session: &str, card: Option<ShellCard>, error: Option<String>) {
        self.shell_running = None;
        self.shell_since = None;
        if session != self.session_id() {
            return;
        }
        if card.is_some() {
            self.last_card = card;
        }
        if let Some(error) = error {
            self.last_message = Some(format!("! line: {error}"));
        }
    }

    /// A notification, when on and live.
    fn notify(&mut self, text: String) {
        if self.notify_on && self.live {
            self.outbox.push(Command::Notify(text));
        }
    }

    /// One frame of the firehose: `initial` for a
    /// `session.list`, whose rows only set what later changes compare to.
    /// A row whose parent chain reaches the open session is followed for
    /// its own approvals while it runs; a session not on screen leaving
    /// `running` or `awaiting` for an end says so.
    pub fn on_rows(&mut self, rows: &[Value], initial: bool) {
        for row in rows {
            let Some(id) = row["id"].as_str().map(String::from) else {
                continue;
            };
            let info = RowInfo::of(row);
            let before = self.rows.insert(id.clone(), info.clone());
            let busy = |s: &str| matches!(s, "running" | "awaiting");
            if !initial
                && id != self.session_id()
                && before.as_ref().is_some_and(|b| busy(&b.state))
                && matches!(info.state.as_str(), "done" | "idle" | "error")
            {
                let who = if info.title.is_empty() {
                    format!("Session {id}")
                } else {
                    crate::tui::rewind::label(&info.title)
                };
                self.notify(format!("{who} finished its turn"));
            }
            if busy(&info.state) && !self.followed.contains(&id) && self.descends(&id) {
                self.followed.insert(id.clone());
                self.outbox.push(Command::FollowChild(id));
            } else if !busy(&info.state) && self.followed.remove(&id) {
                // A child no longer running or awaiting waits on nobody: its
                // approvals are over and its stream is let go, so a session
                // that spawns many children never holds a stream per child.
                self.child_approvals
                    .retain(|a| a.child.as_ref().is_none_or(|c| c.id != id));
                self.outbox.push(Command::UnfollowChild(id));
            }
        }
    }

    /// A deleted session: its own approvals go.
    pub fn on_row_deleted(&mut self, id: &str) {
        self.rows.remove(id);
        self.followed.remove(id);
        self.child_approvals
            .retain(|a| a.child.as_ref().is_none_or(|c| c.id != id));
    }

    /// Whether `id`'s parent chain reaches the open session, at most 32
    /// steps up.
    fn descends(&self, id: &str) -> bool {
        let me = self.session_id();
        let mut at = id.to_string();
        for _ in 0..32 {
            match self.rows.get(&at).and_then(|r| r.parent.clone()) {
                Some(parent) if parent == me => return true,
                Some(parent) => at = parent,
                None => return false,
            }
        }
        false
    }

    /// The name the overlay gives a child: its agent's name, else `Agent`,
    /// and its title.
    fn child_name(&self, id: &str) -> String {
        let row = self.rows.get(id).cloned().unwrap_or_default();
        let agent = row.agent.unwrap_or_else(|| "Agent".to_string());
        if row.title.is_empty() {
            agent
        } else {
            format!("{agent} ({})", crate::tui::rewind::label(&row.title))
        }
    }

    /// One event of a followed child's stream: its `approval.needed`
    /// opens the overlay for it, and its result, a decision or its turn's
    /// end closes it. `live` is false while the child's log is replayed.
    pub fn on_child_event(&mut self, child: &str, event: &ServerEvent, live: bool) {
        match event {
            ServerEvent::ApprovalNeeded {
                approval_id,
                tool_call_id,
                name,
                input,
            } => {
                // Keyed on the child and the call: two
                // children of a provider that numbers calls from `call_0`
                // share ids.
                if self.child_approvals.iter().any(|a| {
                    a.tool_call_id == *tool_call_id
                        && a.child.as_ref().is_some_and(|c| c.id == child)
                }) {
                    return;
                }
                let child_name = self.child_name(child);
                self.child_approvals.push(PendingApproval {
                    approval_id: approval_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    child: Some(ChildRef {
                        id: child.to_string(),
                        name: child_name.clone(),
                    }),
                });
                if live {
                    self.notify(format!(
                        "Approval needed: {child_name} asks: {}",
                        crate::tui::approval::question(name, input)
                    ));
                }
            }
            ServerEvent::ToolResult { id, .. } | ServerEvent::Decision { tool_call_id: id } => {
                self.child_approvals.retain(|a| {
                    !(a.tool_call_id == *id && a.child.as_ref().is_some_and(|c| c.id == child))
                });
            }
            ServerEvent::TurnDone { .. } | ServerEvent::Fork { .. } => {
                self.child_approvals
                    .retain(|a| a.child.as_ref().is_none_or(|c| c.id != child));
            }
            _ => {}
        }
    }

    /// The approval the overlay shows: this session's own first, else the
    /// oldest child's.
    pub fn overlay(&self) -> Option<&PendingApproval> {
        match &self.approval {
            ApprovalState::Open(pending) => Some(pending),
            ApprovalState::None => self.child_approvals.first(),
        }
    }

    /// Whether the slash popup should be showing right now: the
    /// line being typed starts with `/` and has no space yet, and no
    /// approval overlay is stealing input.
    pub fn slash_popup_visible(&self) -> bool {
        self.overlay().is_none()
            && self.undo_confirm.is_none()
            && self.resume_ask.is_none()
            && self.sandbox_picker.is_none()
            && self.search.is_none()
            && crate::tui::slash::should_show(self.input.current_line())
    }

    fn slash_query(&self) -> Option<String> {
        self.slash_popup_visible()
            .then(|| self.input.current_line()[1..].to_string())
    }

    /// The `@` word being typed, while its popup may show: the folder's
    /// files are known and Esc did not close it on this word.
    fn at_query(&self) -> Option<String> {
        if self.overlay().is_some() || self.slash_popup_visible() {
            return None;
        }
        let word = files::typing(self.input.current_line())?;
        (self.at_closed_on.as_deref() != Some(word)).then(|| word.to_string())
    }

    /// The `@` popup's rows, best first; empty while it is closed.
    pub fn at_rows(&self) -> Vec<String> {
        match (self.at_query(), &self.files) {
            (Some(query), Some(paths)) => files::rank(paths, &query),
            _ => Vec::new(),
        }
    }

    /// Replaces the `@` word being typed with the chosen path and a space.
    fn complete_at(&mut self) -> bool {
        let rows = self.at_rows();
        let Some(path) = rows.get(self.at_selected.min(rows.len().saturating_sub(1))) else {
            return false;
        };
        let text = self.input.text().to_string();
        let Some(at) = text.rfind('@') else {
            return false;
        };
        self.input.replace(&format!("{}@{path} ", &text[..at]));
        self.at_selected = 0;
        true
    }

    /// A turn of `text`: the mode, the pins (spent here) and the `@` files,
    /// or why a file cannot go, as the desktop says it.
    fn outgoing(&mut self, text: &str) -> Result<Outgoing, String> {
        // Checked here by their metadata; read by the send's own thread.
        let files = match &self.cwd {
            Some(cwd) => files::check(text, cwd)?,
            None => Vec::new(),
        };
        let once = self.pin_effort.take();
        self.spent_effort = once.clone();
        // What the turn sends without the keyword, and the effort it runs
        // at: that, else the preset's, else the candidate's configured one.
        let sent = once.clone().or_else(|| self.session_effort.clone());
        // `ultrathink` raises this turn alone, never lowering
        // that effort; a turn's own `/effort` wins over it.
        let ultra = match once {
            None if ultrathink::mentions(text) => {
                let (model, efforts, configured) = self.candidate();
                let current = sent
                    .clone()
                    .or_else(|| self.preset.as_ref().and_then(|p| p.effort.clone()))
                    .or(configured);
                let level = ultrathink::level(&efforts);
                let raised = level.filter(|l| ultrathink::raises(l, current.as_deref()));
                self.last_message = Some(match (level, raised, &current) {
                    _ if self.routes.is_empty() && self.pin_model.is_none() => {
                        "ultrathink: no routes are loaded yet, so no effort is sent".to_string()
                    }
                    (Some(level), None, Some(current)) => {
                        format!("ultrathink: effort stays {current}, at or above {level}")
                    }
                    (Some(level), _, _) => format!("ultrathink: effort {level} for this turn"),
                    (None, _, _) => format!("ultrathink: {model} takes no effort setting"),
                });
                raised.map(str::to_string)
            }
            Some(once) if ultrathink::mentions(text) => {
                self.last_message = Some(format!("ultrathink: /effort {once} wins for this turn"));
                None
            }
            _ => None,
        };
        let effort = ultra.or(sent);
        let pin = self.pin_model.as_ref();
        Ok(Outgoing {
            text: text.to_string(),
            mode: self.mode.clone(),
            model: pin.map(|p| p.model.clone()),
            provider: pin.and_then(|p| p.provider.clone()),
            effort,
            preset: self.preset.as_ref().map(|p| p.name.clone()),
            attachments: Vec::new(),
            files,
        })
    }

    /// The model the next turn runs on, its efforts and the effort its
    /// route candidate is configured at: the `/model` pin, else the
    /// preset's model, else the route's first candidate, read off the
    /// cached `GET /routes` table.
    fn candidate(&self) -> (String, Vec<String>, Option<String>) {
        let route = route_of(&self.routes, &self.capability);
        let candidates = route
            .and_then(|r| r["candidates"].as_array().cloned())
            .unwrap_or_default();
        let configured = |model: &str, provider: Option<&str>| {
            candidates
                .iter()
                .find(|c| c["model"] == model && provider.is_none_or(|p| c["provider"] == p))
                .and_then(|c| c["effort"].as_str().map(String::from))
        };
        if let Some(pin) = &self.pin_model {
            let effort = configured(&pin.model, pin.provider.as_deref());
            return (pin.model.clone(), pin.efforts.clone(), effort);
        }
        let entry = match (&self.preset, route) {
            (Some(preset), Some(route)) => route_entries(route)
                .into_iter()
                .find(|e| e["model"] == preset.model.as_str()),
            _ => candidates.first().cloned(),
        }
        .unwrap_or_default();
        let model = entry["model"].as_str().unwrap_or("this model").to_string();
        let effort = configured(&model, None);
        (model, strings(&entry["efforts"]), effort)
    }

    /// `GET /routes`' table and this session's capability, refreshed by
    /// `mod.rs` whenever it reads them.
    pub fn set_routes(&mut self, table: Vec<Value>, capability: &str) {
        self.routes = table;
        self.capability = capability.to_string();
    }

    /// Handles one key event, returning the command it produced, if any.
    /// A key's release is no key: crossterm reports one for every key on
    /// Windows, where every character would otherwise type twice (found by
    /// the real pty test).
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Command> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.overlay().is_none() {
            if self.sandbox_picker.is_some() {
                return self.on_picker_key(key.code);
            }
            if let Some(answer) = self.on_list_key(key.code) {
                return answer;
            }
        }
        // `/search`'s picker takes every key while open.
        if let Some(picker) = self.search.as_mut()
            && !self.approval.is_open()
        {
            use crate::tui::search::Picked;
            return match picker.on_key(key.code) {
                Picked::Stay => None,
                Picked::Close => {
                    self.search = None;
                    None
                }
                Picked::Open(id) => {
                    self.search = None;
                    Some(Command::Resume(id))
                }
            };
        }
        // While a mod's element has the keys they are its;
        // Tab on an empty prompt hands them to the first one. A key the
        // element does not use, and every Ctrl chord, hands them back and
        // goes on to the prompt.
        if self.overlay().is_none() {
            let session = self.status.session_id.clone();
            if self.mods.focus.is_some() {
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
                {
                    self.mods.focus = None;
                } else if key.code == crossterm::event::KeyCode::Tab {
                    self.mods.tab(session.as_deref());
                    return None;
                } else {
                    match self.mods.key(session.as_deref(), key.code) {
                        crate::tui::mods::KeyAnswer::Event(e) => return Some(Command::ModEvent(e)),
                        crate::tui::mods::KeyAnswer::Kept => return None,
                        crate::tui::mods::KeyAnswer::Pass => {}
                    }
                }
            }
            if key.code == crossterm::event::KeyCode::Tab
                && self.input.text().is_empty()
                && self.mods.tab(session.as_deref())
            {
                return None;
            }
        }
        // Enter on the card starts fresh, never spends
        // the limit; `a` resumes anyway.
        if self.resume_ask.is_some() && key.code == crossterm::event::KeyCode::Enter {
            return self.confirm_resume('s');
        }
        let action = keys::map_key(
            key,
            self.overlay().is_some() || self.undo_confirm.is_some() || self.resume_ask.is_some(),
            self.dictation_key,
            self.input.text().is_empty(),
        );

        // The shortcut table and the slash popup both
        // close on Esc before Esc's ordinary meaning runs; the popup
        // closing needs to clear the buffer, since `/` is what opened it in
        // the first place. The `@` popup closes and keeps the text.
        if action == Action::Abort {
            if self.shortcuts_open {
                self.shortcuts_open = false;
                return None;
            }
            if self.slash_popup_visible() {
                self.input.clear();
                return None;
            }
            if let Some(word) = self.at_query()
                && !self.at_rows().is_empty()
            {
                self.at_closed_on = Some(word);
                return None;
            }
        }

        match action {
            Action::InsertChar(c) => {
                self.input.insert(c);
                if self.slash_popup_visible() {
                    self.slash_popup.reset();
                }
                self.at_selected = 0;
                if self.at_query().is_some() && self.files.is_none() && !self.files_asked {
                    self.files_asked = true;
                    return Some(Command::LoadFiles);
                }
                None
            }
            Action::Backspace => {
                self.input.backspace();
                if self.slash_popup_visible() {
                    self.slash_popup.reset();
                }
                self.at_selected = 0;
                None
            }
            Action::Newline => {
                self.input.newline();
                None
            }
            Action::Submit => self.on_submit(),
            Action::Abort => self.on_esc(),
            Action::ApprovalKey(c) if self.resume_ask.is_some() => self.confirm_resume(c),
            Action::ApprovalKey(c) if self.undo_confirm.is_some() => self.confirm_undo(c),
            Action::ApprovalKey(c) => self.decide_approval(c),
            Action::Dictate => self.on_dictate(),
            Action::Up => {
                self.on_up();
                None
            }
            Action::Down => {
                self.on_down();
                None
            }
            Action::UpAll => {
                let all = self.history.texts(None);
                self.input.history_prev(Scope::All, &all);
                None
            }
            Action::DownAll => {
                let all = self.history.texts(None);
                self.input.history_next(Scope::All, &all);
                None
            }
            Action::Stash => {
                self.last_message = Some(
                    match self.input.toggle_stash() {
                        Stash::Stashed => "Draft stashed; ctrl+s brings it back",
                        Stash::Restored => "Draft restored",
                        Stash::Nothing => "Nothing to stash",
                    }
                    .to_string(),
                );
                None
            }
            Action::Tab => self.on_tab(),
            Action::CtrlC => self.on_ctrl_c(),
            Action::ExpandFully => {
                if let Some(index) = self.transcript.last_foldable_index() {
                    self.transcript.expand_fully(index);
                }
                None
            }
            Action::Shortcuts => {
                self.shortcuts_open = !self.shortcuts_open;
                None
            }
            Action::None => None,
        }
    }

    /// The open list's key (Esc Esc's messages, `/rewind`, `/history`):
    /// `None` when none is open. An open list takes every key, so nothing
    /// typed meanwhile lands in the composer behind it.
    fn on_list_key(&mut self, code: KeyCode) -> Option<Option<Command>> {
        if let Some(picker) = &mut self.backtrack {
            return Some(match picker.key(code) {
                None => None,
                Some(Some(cut)) => {
                    self.backtrack = None;
                    Some(Command::ForkCut(cut))
                }
                Some(None) => {
                    self.backtrack = None;
                    None
                }
            });
        }
        if let Some(picker) = &mut self.preset_popup {
            return Some(match picker.key(code) {
                None => None,
                Some(picked) => {
                    self.preset_popup = None;
                    if let Some(name) = picked {
                        let list = std::mem::take(&mut self.presets);
                        self.preset_from(&list, &name);
                        self.presets = list;
                    }
                    None
                }
            });
        }
        if let Some(picker) = &mut self.slot_popup {
            return Some(match picker.key(code) {
                None => None,
                Some(picked) => {
                    self.slot_popup = None;
                    if let Some(n) = picked {
                        self.slot_into_composer(n);
                    }
                    None
                }
            });
        }
        if let Some(picker) = &mut self.history_popup {
            return Some(match picker.key(code) {
                None => None,
                Some(Some(text)) => {
                    self.history_popup = None;
                    self.input.replace(&text);
                    None
                }
                Some(None) => {
                    self.history_popup = None;
                    None
                }
            });
        }
        match self.rewind.take()? {
            RewindPicker::Turns(mut picker) => match picker.key(code) {
                None => {
                    self.rewind = Some(RewindPicker::Turns(picker));
                    Some(None)
                }
                Some(Some(turn)) => {
                    self.rewind = Some(RewindPicker::Mode { turn, selected: 0 });
                    Some(None)
                }
                Some(None) => Some(None),
            },
            RewindPicker::Mode { turn, selected } => {
                let n = REWIND_MODES.len();
                let chosen = match code {
                    KeyCode::Up => {
                        self.rewind = Some(RewindPicker::Mode {
                            turn,
                            selected: (selected + n - 1) % n,
                        });
                        return Some(None);
                    }
                    KeyCode::Down => {
                        self.rewind = Some(RewindPicker::Mode {
                            turn,
                            selected: (selected + 1) % n,
                        });
                        return Some(None);
                    }
                    KeyCode::Enter => selected,
                    KeyCode::Char(c @ '1'..='3') => c as usize - '1' as usize,
                    KeyCode::Esc => return Some(None),
                    _ => {
                        self.rewind = Some(RewindPicker::Mode { turn, selected });
                        return Some(None);
                    }
                };
                let mode = REWIND_MODES[chosen];
                Some(Some(Command::Rewind {
                    cut: turn.cut,
                    undo: turn.undo,
                    conversation: mode != "code",
                    code: mode != "conversation",
                }))
            }
        }
    }

    /// Enter: with the `@` popup open it inserts the chosen path; with the
    /// slash popup open it first fills the buffer with the highlighted
    /// command, the same as Tab, then submits it exactly as if it had been
    /// typed in full.
    fn on_submit(&mut self) -> Option<Command> {
        if !self.at_rows().is_empty() && self.complete_at() {
            return None;
        }
        self.complete_slash();
        self.submit()
    }

    /// Tab: completes the slash or `@` popup's row; while a turn runs, it
    /// queues the message for after it.
    fn on_tab(&mut self) -> Option<Command> {
        if self.slash_popup_visible() {
            self.complete_slash();
            return None;
        }
        if !self.at_rows().is_empty() {
            self.complete_at();
            return None;
        }
        if self.status.is_running() && !self.input.text().trim().is_empty() {
            let text = self.input.take();
            let _ = self.history.push(&text, &self.session_id(), now_secs());
            self.queue.push(text);
        }
        None
    }

    fn on_up(&mut self) {
        if self.slash_popup_visible() {
            let query = self.slash_query().unwrap_or_default();
            self.slash_popup.move_up(self.slash_rows(&query).len());
        } else if !self.at_rows().is_empty() {
            let n = self.at_rows().len();
            self.at_selected = (self.at_selected + n - 1) % n;
        } else {
            let mine = self.history.texts(Some(&self.session_id()));
            self.input.history_prev(Scope::Session, &mine);
        }
    }

    fn on_down(&mut self) {
        if self.slash_popup_visible() {
            let query = self.slash_query().unwrap_or_default();
            self.slash_popup.move_down(self.slash_rows(&query).len());
        } else if !self.at_rows().is_empty() {
            let n = self.at_rows().len();
            self.at_selected = (self.at_selected + 1) % n;
        } else {
            let mine = self.history.texts(Some(&self.session_id()));
            self.input.history_next(Scope::Session, &mine);
        }
    }

    /// Tab: replaces the buffer with `/<selected command> `, leaving room
    /// to type an argument; does nothing when the popup is not open.
    fn complete_slash(&mut self) {
        let Some(query) = self.slash_query() else {
            return;
        };
        let rows = self.slash_rows(&query);
        let picked = rows
            .get(self.slash_popup.selected.min(rows.len().saturating_sub(1)))
            .map(|(name, _)| name.clone());
        if let Some(name) = picked {
            self.input.replace(&format!("/{name} "));
        }
    }

    /// Claude Code's progressive Ctrl+C (its documented key bindings): stop a running `!` line or abort a running turn first,
    /// then clear a non empty buffer, and only quit once neither applies.
    fn on_ctrl_c(&mut self) -> Option<Command> {
        if self.shell_running.is_some() {
            Some(Command::StopShell)
        } else if self.status.is_running() {
            self.stopping = true;
            Some(Command::Abort)
        } else if !self.input.text().is_empty() {
            self.input.clear();
            None
        } else {
            Some(Command::Quit)
        }
    }

    /// Toggle based (`F5` starts, `F5` again stops and transcribes): the
    /// terminal's practical reading of 4.13's "hold a key" until crossterm's
    /// keyboard enhancement protocol's release events can be relied on
    /// across the terminals this client targets (`docs/omnix.md` 4.11,
    /// Windows Terminal first). Disarmed, or already transcribing, the key
    /// does nothing.
    fn on_dictate(&mut self) -> Option<Command> {
        if !self.voice_armed {
            return None;
        }
        match self.dictation_phase {
            DictationPhase::Idle => {
                self.dictation_phase = DictationPhase::Listening;
                Some(Command::StartDictation)
            }
            DictationPhase::Listening => {
                self.dictation_phase = DictationPhase::Transcribing;
                Some(Command::StopDictation)
            }
            DictationPhase::Transcribing => None,
        }
    }

    fn submit(&mut self) -> Option<Command> {
        let text = self.input.take();
        if text.is_empty() {
            // Enter on an empty input line unfolds (or refolds) the last
            // tool call or result line, per 4.11's "Enter on it unfolds".
            self.toggle_last_foldable();
            return None;
        }
        // Every submitted line is history but `/history` itself, which
        // would always head its own list.
        if text.trim() != "/history" {
            let _ = self.history.push(&text, &self.session_id(), now_secs());
        }
        if let Some(stripped) = text.strip_prefix('/') {
            return self.slash_command(stripped.trim());
        }
        if text.trim() == "!!" {
            return self.bang_bang();
        }
        if let Some(command) = text.strip_prefix('!') {
            let command = command.trim();
            if command.is_empty() {
                self.last_message = Some("! runs a command in this session's terminal: !ls".into());
                return None;
            }
            if self.shell_running.is_some() {
                self.input.replace(&text);
                self.last_message = Some("A ! line is still running; esc stops it".into());
                return None;
            }
            self.shell_running = Some(command.to_string());
            self.shell_since = Some(Instant::now());
            return Some(Command::Shell(command.to_string()));
        }
        self.send_or_steer(text)
    }

    /// Enter on a message: a steer while a turn runs (one with files is
    /// queued instead, since a steer carries none), else a turn.
    fn send_or_steer(&mut self, text: String) -> Option<Command> {
        if self.status.is_running() {
            // Whether files ride along, without reading them.
            let has_files = self
                .cwd
                .as_ref()
                .is_some_and(|cwd| !files::named_files(&text, cwd).is_empty());
            if has_files {
                self.queue.push(text);
                return None;
            }
            // The word raises the rest of the
            // running turn, never lowering it; the steer carries the level.
            let mut effort = None;
            if ultrathink::mentions(&text) {
                // The turn's own route item says what it runs on and at;
                // before it arrives the steer carries no effort.
                let running = self.running_efforts();
                let (model, efforts) = running.clone().unwrap_or_default();
                let current = self.turn_effort.clone();
                let level = ultrathink::level(&efforts);
                let raised = level
                    .filter(|l| ultrathink::raises(l, current.as_deref()))
                    .filter(|_| running.is_some());
                let cli = self.turn_provider.clone().filter(|p| is_cli_provider(p));
                // An API raise says nothing until the server answers: the
                // 202 asks (`steer_accepted`), a refusal clears it.
                let line = match (level, raised, &current) {
                    _ if running.is_none() => Some(
                        "ultrathink: this turn's effort is not known yet, so no effort is sent"
                            .to_string(),
                    ),
                    _ if self.routes.is_empty() => Some(
                        "ultrathink: no routes are loaded yet, so no effort is sent".to_string(),
                    ),
                    (Some(level), None, Some(current)) => Some(format!(
                        "ultrathink: effort stays {current}, at or above {level}"
                    )),
                    (Some(level), _, _) => cli.map(|provider| {
                        format!(
                            "ultrathink: {provider} keeps its effort for this turn; the next turn runs at {level}"
                        )
                    }),
                    (None, _, _) => Some(format!("ultrathink: {model} takes no effort setting")),
                };
                if line.is_some() {
                    self.last_message = line;
                }
                effort = raised.map(str::to_string);
            }
            self.steers.push(PendingSteer {
                text: text.clone(),
                after: self.seen,
            });
            return Some(Command::Steer(text, effort));
        }
        // An idle plan session that is big asks first.
        let fresh = self
            .rows
            .get(&self.session_id())
            .and_then(|row| crate::tui::resume_warning::fresh(&row.resume, now_secs()));
        if let Some(fresh) = fresh {
            self.resume_ask = Some((text, fresh));
            return None;
        }
        self.send_now(text)
    }

    fn send_now(&mut self, text: String) -> Option<Command> {
        match self.outgoing(&text) {
            Ok(turn) => Some(Command::SendTurn(turn)),
            Err(why) => {
                self.input.replace(&text);
                self.last_message = Some(why);
                None
            }
        }
    }

    /// The resume card: `a` sends here anyway, `s` (or Enter) sends the
    /// message in a new session of the same folder and route, `d` (or Esc)
    /// puts the message back. The choice covers this one send.
    fn confirm_resume(&mut self, key: char) -> Option<Command> {
        let (text, fresh) = self.resume_ask.take()?;
        match key {
            'a' => self.send_now(text),
            's' => match self.outgoing(&text) {
                Ok(turn) => Some(Command::StartFresh { fresh, turn }),
                Err(why) => {
                    self.input.replace(&text);
                    self.last_message = Some(why);
                    None
                }
            },
            _ => {
                self.input.replace(&text);
                None
            }
        }
    }

    /// `!!`: the last `!` line's command and output to the model as a
    /// message.
    fn bang_bang(&mut self) -> Option<Command> {
        // A newer line still running would make the last card the wrong
        // one.
        if self.shell_running.is_some() {
            self.input.replace("!!");
            self.last_message =
                Some("A ! line is still running; !! sends its output once it ends".into());
            return None;
        }
        // The card this client's last line returned first (its item may not be
        // back on the stream yet), else the log's.
        let mine = self
            .last_card
            .as_ref()
            .map(|c| (c.command.as_str(), c.output.as_str(), c.exit_code));
        let Some((command, output, code)) = mine.or_else(|| self.transcript.last_shell()) else {
            self.last_message = Some("No ! line has run in this session yet".into());
            return None;
        };
        let text = crate::tui::shell::as_message(command, output, code);
        self.send_or_steer(text)
    }

    fn slash_command(&mut self, rest: &str) -> Option<Command> {
        let mut parts = rest.splitn(2, ' ');
        let name = parts.next().unwrap_or_default();
        let arg = parts.next().unwrap_or_default().trim();
        // The goals, loops and worktree commands (`goals::parse`).
        match crate::tui::goals::parse(name, arg) {
            Some(Ok(ask)) => return Some(Command::Track(ask)),
            Some(Err(usage)) => {
                self.last_message = Some(usage);
                return None;
            }
            None => {}
        }
        match name {
            "model" if arg.is_empty() => Some(Command::ListModels),
            "model" => Some(Command::PinModel(arg.to_string())),
            "effort" if arg.is_empty() => {
                self.last_message = Some(match (&self.pin_effort, &self.pin_model) {
                    (Some(e), _) => format!("Effort {e} for the next turn"),
                    _ => "/effort <level> sets the next turn's effort".to_string(),
                });
                None
            }
            "effort" => Some(Command::PinEffort(arg.to_string())),
            "permissions" => {
                match PERMISSION_MODES.iter().find(|m| **m == arg) {
                    Some(&mode) => {
                        let mode = if mode == "ask" { "default" } else { mode };
                        self.mode = Some(mode.to_string());
                        self.last_message = Some(format!("Mode {mode} from the next turn"));
                    }
                    None => {
                        let (last, rest) = PERMISSION_MODES.split_last().unwrap_or((&"", &[]));
                        self.last_message = Some(format!(
                            "/permissions <mode>: {} or {last}",
                            rest.join(", ")
                        ));
                    }
                }
                None
            }
            "preset" if arg.is_empty() => Some(Command::ListPresets),
            "preset" if arg == "off" => {
                self.preset = None;
                self.last_message = Some("Preset off".to_string());
                None
            }
            "preset" => Some(Command::PickPreset(arg.to_string())),
            "mcp" => Some(Command::ListMcp),
            "route" => {
                self.last_message = Some(
                    self.last_route_line
                        .clone()
                        .unwrap_or_else(|| crate::tui::app::NO_ROUTE.to_string()),
                );
                None
            }
            "resume" if !arg.is_empty() => Some(Command::Resume(arg.to_string())),
            "sessions" if arg == "archived" => Some(Command::ListArchived),
            "sessions" if !arg.is_empty() => Some(Command::ListSessionsIn(arg.to_string())),
            "sessions" => Some(Command::ListSessions),
            // Search, flags, usage and the wait.
            "search" if arg.is_empty() => {
                self.last_message = Some("/search <words>: finds them in every session".into());
                None
            }
            "search" => Some(Command::Search(arg.to_string())),
            "archive" | "unarchive" | "pin" | "unpin" => Some(Command::SetFlag(name.to_string())),
            "usage" => Some(Command::Usage),
            "continue" => Some(Command::Continue),
            "mods" => Some(Command::ListMods),
            "fork" if arg.is_empty() => Some(Command::Fork),
            "fork" => match arg.parse::<usize>() {
                Ok(n) if n > 0 => Some(Command::ForkAt(n)),
                _ => {
                    self.last_message = Some(
                        "/fork <n>: n counts your messages back from the last, 1 or more".into(),
                    );
                    None
                }
            },
            "rewind" => Some(Command::OpenRewind),
            "copy" => {
                let n = if arg.is_empty() {
                    Some(1)
                } else {
                    arg.parse::<usize>().ok().filter(|n| *n > 0)
                };
                let Some(n) = n else {
                    self.last_message =
                        Some("/copy <n>: n counts replies back from the last, 1 or more".into());
                    return None;
                };
                match self.replies.iter().rev().nth(n - 1) {
                    Some(text) => Some(Command::Copy {
                        text: text.clone(),
                        label: if n == 1 {
                            "the last reply".to_string()
                        } else {
                            format!("reply {n} back")
                        },
                    }),
                    None if self.replies.is_empty() => {
                        self.last_message = Some("No reply to copy yet".into());
                        None
                    }
                    None => {
                        self.last_message = Some(format!("There is no reply {n} back"));
                        None
                    }
                }
            }
            "slot" => match parse_slot(arg) {
                Ok(ask) => Some(Command::Slot(ask)),
                Err(usage) => {
                    self.last_message = Some(usage.to_string());
                    None
                }
            },
            "history" => {
                let texts = self.history.frecent(now_secs());
                let notes = texts
                    .iter()
                    .map(|t| match self.history.uses(t) {
                        1 => "sent once".to_string(),
                        n => format!("sent {n} times"),
                    })
                    .collect();
                let rows: Vec<(String, String)> = texts
                    .into_iter()
                    .map(|t| (crate::tui::rewind::label(&t), t))
                    .collect();
                if rows.is_empty() {
                    self.last_message = Some("No prompt history yet".into());
                } else {
                    self.history_popup = Some(Picker::new("history", rows).with_notes(notes));
                }
                None
            }
            "notify" => match arg {
                "on" | "off" => {
                    self.notify_on = arg == "on";
                    self.last_message = Some(format!("Notifications {arg}"));
                    Some(Command::SetNotify(arg == "on"))
                }
                _ => {
                    self.last_message = Some(format!(
                        "Notifications {}; /notify on or /notify off",
                        if self.notify_on { "on" } else { "off" }
                    ));
                    None
                }
            },
            "compact" if arg == "idle" || arg.starts_with("idle ") => {
                match arg.strip_prefix("idle").map(str::trim) {
                    Some("") => Some(Command::CompactIdle(None)),
                    Some("on") => Some(Command::CompactIdle(Some(true))),
                    Some("off") => Some(Command::CompactIdle(Some(false))),
                    _ => {
                        self.last_message = Some("/compact idle [on|off]".to_string());
                        None
                    }
                }
            }
            "compact" => Some(Command::Compact),
            "status" => Some(Command::Status),
            "sandbox" if arg.is_empty() => {
                self.sandbox_picker = Some(SandboxPicker::Choose { selected: 1 });
                None
            }
            "sandbox" => match omnix::tools::sandbox::Mode::parse(arg) {
                Some(mode) => self.choose_sandbox(mode.as_str()),
                None => {
                    self.last_message = Some(
                        "/sandbox <mode>: read-only, workspace-write or unconfined".to_string(),
                    );
                    None
                }
            },
            "mode" if arg.is_empty() => {
                self.last_message = Some(match &self.mode {
                    Some(mode) => {
                        let (word, _, desc) =
                            MODES.iter().find(|m| m.1 == mode).copied().unwrap_or(("?", "", ""));
                        format!("Mode: {word} ({mode}), {desc}; sent with every turn until changed")
                    }
                    None => "Mode: the session's own; /mode ask|auto|edits|plan|bypass picks the next turn's"
                        .to_string(),
                });
                None
            }
            "mode" => {
                match MODES.iter().find(|m| m.0 == arg || m.1 == arg) {
                    Some((word, mode, desc)) => {
                        self.mode = Some(mode.to_string());
                        self.last_message =
                            Some(format!("Mode: {word} ({mode}) from the next turn, {desc}"));
                    }
                    None => {
                        self.last_message =
                            Some("/mode <mode>: ask, auto, edits, plan or bypass".to_string());
                    }
                }
                None
            }
            "undo" => {
                match self.checkpoints.iter().rev().find(|c| !c.undone) {
                    Some(c) => self.undo_confirm = Some(c.clone()),
                    None => self.last_message = Some("nothing to undo".to_string()),
                }
                None
            }
            "redo" => match self.checkpoints.iter().rev().find(|c| c.undone) {
                Some(c) => Some(Command::Undo {
                    turn: c.turn.clone(),
                    redo: true,
                }),
                None => {
                    self.last_message = Some("nothing to redo".to_string());
                    None
                }
            },
            "voice" => {
                self.voice_armed = !self.voice_armed;
                self.last_message = Some(if self.voice_armed {
                    "voice armed, F5 to dictate".to_string()
                } else {
                    "voice disarmed".to_string()
                });
                None
            }
            "pet" => {
                // The same shape as `/model`: one transcript line, read
                // straight off the state already driving the status line,
                // never a panel of its own.
                let frame_index = mascot::frame(
                    Instant::now(),
                    self.status.state_since,
                    mascot::TERMINAL_SPINNER_FRAMES,
                );
                self.last_message =
                    Some(mascot::pet_line(self.status.state, frame_index, self.utf8));
                None
            }
            "help" => {
                self.last_message = Some(
                    "/model [name] [effort] /effort <level> /permissions <mode> /preset [name|off] /route /status /mode [mode] /sandbox [mode] /mcp /resume <id> /sessions [archived] /search <words> /archive /unarchive /pin /unpin /usage /continue /new [--worktree] /fork [n] /rewind /compact /undo /redo /apply [n] [mode] /goal [text|stop] /loop [interval prompt|stop id] /best-of [n] /copy [n] /history /slot [n] [set <text>|clear] /notify [on|off] /voice /pet /help; @ files, ! commands, !! sends the last output"
                        .to_string(),
                );
                None
            }
            "quit" => Some(Command::Quit),
            // A command a mod registered.
            _ if self.mods.has_command(name) => Some(Command::ModRun {
                name: name.to_string(),
                args: arg.to_string(),
            }),
            _ => {
                self.last_message = Some(format!("unknown command /{name}"));
                None
            }
        }
    }

    /// `/model <name> [effort]` against `GET /routes`' table: a candidate
    /// or a `models` entry of `capability`'s route (the default route's
    /// when it has none), by model id, alias or `provider/model`, any case.
    /// The pin, held for the session with the effort when one is given and
    /// that model takes it, or the list of what this session can
    /// pick.
    pub fn pin_model_from(&mut self, table: &[Value], capability: &str, arg: &str) {
        let mut words = arg.split_whitespace();
        let name = words.next().unwrap_or_default();
        let level = words.next();
        if words.next().is_some() {
            self.last_message =
                Some("/model <name> [effort]: one model and at most one effort".to_string());
            return;
        }
        let Some(route) = route_of(table, capability) else {
            self.last_message = Some("No route to pick a model from".into());
            return;
        };
        let want = name.to_lowercase();
        let entries = route_entries(route);
        let hit = entries.iter().find(|e| {
            let model = e["model"].as_str().unwrap_or_default().to_lowercase();
            let alias = e["alias"].as_str().unwrap_or_default().to_lowercase();
            let both = format!("{}/{model}", e["provider"].as_str().unwrap_or_default());
            model == want || (!alias.is_empty() && alias == want) || both == want
        });
        match hit {
            Some(entry) => {
                let model = entry["model"].as_str().unwrap_or_default().to_string();
                let efforts = strings(&entry["efforts"]);
                if let Some(level) = level {
                    if efforts.is_empty() {
                        self.last_message = Some(format!("{model} takes no effort setting"));
                        return;
                    }
                    if !efforts.iter().any(|e| e == level) {
                        self.last_message = Some(format!(
                            "Unknown effort {level}; {model} takes: {}",
                            efforts.join(", ")
                        ));
                        return;
                    }
                }
                self.last_message = Some(match level {
                    Some(level) => format!("Model {model} at effort {level} for this session"),
                    None => format!("Model {model} for this session"),
                });
                self.session_effort = level.map(str::to_string);
                self.preset = None;
                self.pin_model = Some(PinnedModel {
                    model,
                    provider: entry["provider"].as_str().map(String::from),
                    efforts,
                });
            }
            None => {
                // Each model once, with its alias where any entry gives
                // one.
                let mut names: Vec<(String, Option<String>)> = Vec::new();
                for e in &entries {
                    let model = e["model"].as_str().unwrap_or_default().to_string();
                    let alias = e["alias"].as_str().map(String::from);
                    match names.iter_mut().find(|(m, _)| *m == model) {
                        Some((_, known)) => {
                            if known.is_none() {
                                *known = alias;
                            }
                        }
                        None => names.push((model, alias)),
                    }
                }
                let names: Vec<String> = names
                    .into_iter()
                    .map(|(model, alias)| match alias {
                        Some(alias) => format!("{model} ({alias})"),
                        None => model,
                    })
                    .collect();
                self.last_message = Some(format!(
                    "Unknown model {name}; this session can pick: {}",
                    names.join(", ")
                ));
            }
        }
    }

    /// The presets `GET /presets` answered that this session may pick:
    /// those of no capability or of its own whose model its route offers,
    /// as the desktop's picker lists them.
    fn presets_here<'a>(&self, list: &'a [Value]) -> Vec<&'a Value> {
        let offered = route_of(&self.routes, &self.capability)
            .map(route_entries)
            .unwrap_or_default();
        list.iter()
            .filter(|p| p["capability"].is_null() || p["capability"] == self.capability.as_str())
            .filter(|p| offered.iter().any(|e| e["model"] == p["model"]))
            .collect()
    }

    /// A `/slot` call's answer, `(status, body)` or why
    /// the call failed. Every route answers the ten slots on a 200.
    pub fn slot_answer(&mut self, ask: &SlotAsk, answer: Result<(u16, Value), String>) {
        let body = match answer {
            Ok((200, body)) => body,
            Ok((_, body)) => {
                let why = body["error"].as_str().unwrap_or("the server refused it");
                self.last_message = Some(format!("slot: {why}"));
                return;
            }
            Err(e) => {
                self.last_message = Some(format!("slot: {e}"));
                return;
            }
        };
        self.slots = body["slots"].as_array().cloned().unwrap_or_default();
        match ask {
            SlotAsk::List => {
                let rows = (1..=10u64)
                    .map(|n| {
                        let text = self.slot_field(n, "text");
                        let label = if text.is_empty() {
                            "<empty>".to_string()
                        } else {
                            crate::tui::rewind::label(&text)
                        };
                        (format!("{n}  {label}"), n)
                    })
                    .collect();
                let notes = (1..=10u64).map(|n| self.slot_field(n, "name")).collect();
                self.slot_popup = Some(Picker::new("slots", rows).with_notes(notes));
            }
            SlotAsk::Get(n) => self.slot_into_composer(*n),
            SlotAsk::Set(n, _) => self.last_message = Some(format!("Slot {n} saved")),
            SlotAsk::Clear(n) => self.last_message = Some(format!("Slot {n} cleared")),
        }
    }

    /// Slot `n`'s `text` or `name` as `GET /slots` last answered it, empty
    /// for none.
    fn slot_field(&self, n: u64, field: &str) -> String {
        self.slots
            .iter()
            .find(|s| s["n"] == n)
            .and_then(|s| s[field].as_str())
            .unwrap_or_default()
            .to_string()
    }

    /// Slot `n`'s text into the composer, never sent.
    fn slot_into_composer(&mut self, n: u64) {
        let text = self.slot_field(n, "text");
        if text.is_empty() {
            self.last_message = Some(format!(
                "Slot {n} is empty; /slot {n} set <text> stores one"
            ));
        } else {
            self.input.replace(&text);
            self.last_message = Some(format!("Slot {n} is in the composer"));
        }
    }

    /// `/preset`: the picker over this session's presets, each row its
    /// name with the model and effort it sends.
    pub fn open_presets(&mut self, list: &[Value]) {
        self.presets = list.to_vec();
        let here = self.presets_here(list);
        if here.is_empty() {
            self.last_message = Some(
                "No presets; add [presets.<name>] with a model and effort to config.toml".into(),
            );
            return;
        }
        let rows = here
            .iter()
            .map(|p| {
                let name = p["name"].as_str().unwrap_or_default().to_string();
                (name.clone(), name)
            })
            .collect();
        let notes = here.iter().map(|p| preset_words(p)).collect();
        self.preset_popup = Some(Picker::new("presets", rows).with_notes(notes));
    }

    /// `/preset <name>`, or a pick from the picker: held for the session
    /// in place of a `/model` pin.
    pub fn preset_from(&mut self, list: &[Value], name: &str) {
        let here = self.presets_here(list);
        let Some(found) = here.iter().find(|p| p["name"] == name) else {
            let names: Vec<&str> = here.iter().filter_map(|p| p["name"].as_str()).collect();
            self.last_message = Some(format!(
                "Unknown preset {name}; this session can pick: {}",
                names.join(", ")
            ));
            return;
        };
        self.last_message = Some(format!(
            "Preset {name}: {} for this session",
            preset_words(found)
        ));
        self.preset = Some(PresetPick {
            name: name.to_string(),
            model: found["model"].as_str().unwrap_or_default().to_string(),
            effort: found["effort"].as_str().map(String::from),
        });
        self.pin_model = None;
        self.session_effort = None;
    }

    /// `/effort <level>`: checked against the pinned model's efforts, else
    /// the preset's model's, else the route's first candidate's.
    pub fn pin_effort_from(&mut self, table: &[Value], capability: &str, level: &str) {
        let (model, efforts) = match &self.pin_model {
            Some(pin) => (pin.model.clone(), pin.efforts.clone()),
            None => {
                // The preset's model when one is picked, else
                // the route's first candidate.
                let route = route_of(table, capability);
                // A preset whose model the route no longer offers falls
                // back to the first candidate too.
                let first = || {
                    route
                        .and_then(|r| r["candidates"].as_array())
                        .and_then(|c| c.first())
                        .cloned()
                };
                let entry = self
                    .preset
                    .as_ref()
                    .and_then(|preset| {
                        route.map(route_entries).and_then(|entries| {
                            entries
                                .into_iter()
                                .find(|e| e["model"] == preset.model.as_str())
                        })
                    })
                    .or_else(first)
                    .unwrap_or_default();
                (
                    entry["model"].as_str().unwrap_or("this model").to_string(),
                    strings(&entry["efforts"]),
                )
            }
        };
        if efforts.is_empty() {
            self.last_message = Some(format!("{model} takes no effort setting"));
        } else if efforts.iter().any(|e| e == level) {
            self.pin_effort = Some(level.to_string());
            self.last_message = Some(format!("Effort {level} for the next turn"));
        } else {
            self.last_message = Some(format!(
                "Unknown effort {level}; {model} takes: {}",
                efforts.join(", ")
            ));
        }
    }

    /// Esc: closes what is open first (see `on_key`), then stops a running
    /// `!` line or turn; on an idle session with an empty composer the
    /// first Esc says what a second one does, and a second within two
    /// seconds opens the message picker (Codex's backtrack). Ctrl+C and
    /// `/quit` quit.
    fn on_esc(&mut self) -> Option<Command> {
        if self.shell_running.is_some() {
            return Some(Command::StopShell);
        }
        if self.status.is_running() {
            self.stopping = true;
            return Some(Command::Abort);
        }
        if !self.input.text().is_empty() {
            return None;
        }
        let now = Instant::now();
        if let Some(previous) = self.last_esc
            && now.duration_since(previous) <= Duration::from_secs(2)
        {
            self.last_esc = None;
            self.last_message = None;
            return Some(Command::OpenBacktrack);
        }
        self.last_esc = Some(now);
        self.last_message = Some("esc again to edit a previous message".to_string());
        None
    }

    fn toggle_last_foldable(&mut self) {
        if let Some(index) = self.transcript.last_foldable_index() {
            self.transcript.toggle_fold(index);
        }
    }

    /// `/sandbox`'s picker: Up and Down move, a digit or Enter picks, Esc
    /// closes; `unconfined` asks again with No selected, and only Yes (or
    /// `y`) switches.
    fn on_picker_key(&mut self, code: KeyCode) -> Option<Command> {
        let picker = self.sandbox_picker?;
        match picker {
            SandboxPicker::Choose { selected } => {
                let pick = match code {
                    KeyCode::Up => {
                        let selected = (selected + SANDBOX_MODES.len() - 1) % SANDBOX_MODES.len();
                        self.sandbox_picker = Some(SandboxPicker::Choose { selected });
                        return None;
                    }
                    KeyCode::Down => {
                        let selected = (selected + 1) % SANDBOX_MODES.len();
                        self.sandbox_picker = Some(SandboxPicker::Choose { selected });
                        return None;
                    }
                    KeyCode::Enter => selected,
                    KeyCode::Char(c @ '1'..='3') => c as usize - '1' as usize,
                    KeyCode::Esc => {
                        self.sandbox_picker = None;
                        return None;
                    }
                    _ => return None,
                };
                self.sandbox_picker = None;
                self.choose_sandbox(SANDBOX_MODES[pick])
            }
            SandboxPicker::ConfirmUnconfined { yes } => match code {
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                    self.sandbox_picker = Some(SandboxPicker::ConfirmUnconfined { yes: !yes });
                    None
                }
                KeyCode::Char('y') => {
                    self.sandbox_picker = None;
                    Some(Command::SetSandbox("unconfined".into()))
                }
                KeyCode::Enter if yes => {
                    self.sandbox_picker = None;
                    Some(Command::SetSandbox("unconfined".into()))
                }
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n') => {
                    self.sandbox_picker = None;
                    None
                }
                _ => None,
            },
        }
    }

    /// A mode chosen by name: `unconfined` is confirmed first.
    fn choose_sandbox(&mut self, mode: &str) -> Option<Command> {
        if mode == "unconfined" {
            self.sandbox_picker = Some(SandboxPicker::ConfirmUnconfined { yes: false });
            return None;
        }
        Some(Command::SetSandbox(mode.to_string()))
    }

    /// `/undo`'s confirmation: `a` (or Enter) posts the undo, `d` (or Esc)
    /// drops it; `s` means nothing here.
    fn confirm_undo(&mut self, key: char) -> Option<Command> {
        match key {
            'a' => self.undo_confirm.take().map(|c| Command::Undo {
                turn: c.turn,
                redo: false,
            }),
            'd' => {
                self.undo_confirm = None;
                None
            }
            _ => None,
        }
    }

    fn decide_approval(&mut self, key: char) -> Option<Command> {
        // An escalation offers only Yes and No: nothing about it is
        // remembered, so "for the session" is not a choice.
        if key == 's'
            && let Some(pending) = self.overlay()
            && (escalation_of(&pending.name, &pending.input).is_some() || pending.name == "guard")
        {
            return None;
        }
        let (approval, decision) = if self.approval.is_open() {
            self.approval.decide(key)?
        } else {
            let mut child = ApprovalState::default();
            child.open(self.child_approvals.first()?.clone());
            let decided = child.decide(key)?;
            self.child_approvals.remove(0);
            decided
        };
        self.approval_selected = 0;
        let (allow, remember) = decision.wire_fields();
        Some(Command::Decide {
            tool_call_id: approval.tool_call_id,
            allow,
            remember,
            session: approval.child.map(|c| c.id),
        })
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let queued = if self.queue.is_empty() { 0 } else { 1 };
        // The band above the prompt (a pane too when the
        // terminal is too narrow to dock it), one status line per mod
        // under the footer.
        let session = self.session_id();
        let docked = area.width >= crate::tui::mods::DOCK_COLUMNS && !self.mods.panes.is_empty();
        let pane_width = crate::tui::mods::dock_width(area.width, self.mods.dock_columns_asked());
        let mut band = self.mods.band_lines(&session, area.width);
        // The prompt hint a mod drew, then each mod's status.
        let mut statuses = self.mods.status_lines(&session);
        if let Some(hint) = self.mods.hint_line(&session, area.width) {
            statuses.insert(0, hint);
        }
        // Too narrow to dock: the panes go inline above the band, in the
        // rows the layout spares (a pane's `rows` asks for fewer), the rest
        // behind an `n more` row.
        let mut inline_rows = None;
        if !docked && !self.mods.panes.is_empty() {
            let fixed = band.len() + statuses.len() + queued as usize + 2;
            let spare = (area.height as usize).saturating_sub(fixed + 3);
            let rows = self
                .mods
                .inline_rows_asked()
                .map_or(spare, |want| want.min(spare))
                .max(2);
            let mut inline = self.mods.pane_lines(&session, area.width);
            // The panes' last blank row stays when a band follows: a gap
            // between the two.
            if band.is_empty() && inline.last().is_some_and(|l| l.spans.is_empty()) {
                inline.pop();
            }
            if inline.len() > rows {
                let more = inline.len() - rows + 1;
                inline.truncate(rows - 1);
                inline.push(UiLine::styled(
                    format!("{more} more"),
                    Style::default().fg(palette::INK_3),
                ));
            }
            inline_rows = Some(rows);
            inline.append(&mut band);
            band = inline;
        }
        self.mods.view.set(crate::tui::mods::View {
            width: area.width,
            inline_rows,
            dock_width: if docked { pane_width } else { 0 },
        });
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(band.len() as u16),
                Constraint::Length(queued),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(statuses.len() as u16),
            ])
            .split(area);
        let transcript_area = if docked {
            let split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(1), Constraint::Length(pane_width)])
                .split(chunks[0]);
            let lines = self.mods.pane_lines(&session, pane_width.saturating_sub(2));
            frame.render_widget(
                Paragraph::new(lines).block(
                    ratatui::widgets::Block::default()
                        .borders(ratatui::widgets::Borders::LEFT)
                        .border_style(Style::default().fg(palette::INK_3)),
                ),
                split[1],
            );
            split[0]
        } else {
            chunks[0]
        };
        if !band.is_empty() {
            frame.render_widget(Paragraph::new(band), chunks[1]);
        }
        if !statuses.is_empty() {
            frame.render_widget(Paragraph::new(statuses), chunks[5]);
        }
        let chunks = [transcript_area, chunks[2], chunks[3], chunks[4]];

        self.render_transcript(frame, chunks[0]);
        // The mods' toasts, a stack over the transcript's top right, the
        // newest first, as many as half the transcript holds.
        let room = (chunks[0].height / 2).max(1) as usize;
        let toasts = self.mods.live_toasts();
        let hidden = toasts.len().saturating_sub(room);
        let mut stack: Vec<String> = toasts
            .iter()
            .take(if hidden > 0 { room - 1 } else { room })
            .map(|t| format!(" {t} "))
            .collect();
        if hidden > 0 {
            stack.push(format!(" {} more ", hidden + 1));
        }
        for (row, text) in stack.into_iter().enumerate() {
            let text: String = text.chars().take(chunks[0].width as usize).collect();
            let width = text.chars().count() as u16;
            let at = Rect {
                x: chunks[0].x + chunks[0].width - width,
                y: chunks[0].y + row as u16,
                width,
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(Span::styled(
                    text,
                    Style::default().add_modifier(Modifier::REVERSED),
                )),
                at,
            );
        }
        if queued > 0 {
            self.render_queue(frame, chunks[1]);
        }
        self.render_input(frame, chunks[2]);
        self.render_status(frame, chunks[3]);

        // Both popups sit on the transcript's last rows, right above the
        // queue and the composer, never over them.
        if self.slash_popup_visible() {
            self.render_slash_popup(frame, chunks[0]);
        } else if !self.at_rows().is_empty() {
            self.render_at_popup(frame, chunks[0]);
        }

        if let Some(approval) = self.overlay() {
            self.render_approval(frame, area, approval);
        } else if let Some(picker) = self.sandbox_picker {
            self.render_sandbox_picker(frame, area, picker);
        } else if let Some(confirm) = &self.undo_confirm {
            self.render_undo_confirm(frame, area, confirm);
        } else if self.resume_ask.is_some() {
            self.render_resume_ask(frame, area);
        } else if let Some(picker) = &self.backtrack {
            self.render_picker(frame, chunks[0], picker, "enter to fork here, esc to close");
        } else if let Some(rewind) = &self.rewind {
            self.render_rewind(frame, chunks[0], rewind);
        } else if let Some(picker) = &self.history_popup {
            self.render_picker(frame, chunks[0], picker, "enter to use it, esc to close");
        } else if let Some(picker) = &self.slot_popup {
            self.render_picker(
                frame,
                chunks[0],
                picker,
                "enter or a digit puts it in the composer, esc to close",
            );
        } else if let Some(picker) = &self.preset_popup {
            self.render_picker(
                frame,
                chunks[0],
                picker,
                "enter or a digit picks, esc to close",
            );
        } else if let Some(picker) = &self.search {
            picker.render(frame, area, self.utf8);
        } else if self.shortcuts_open {
            self.render_shortcuts(frame, area);
        }
    }

    /// One row of the transcript, coloured by what it starts with: a diff
    /// add/remove gutter (with or without `diff_gutter_lines`'s leading
    /// line number), an error or "Running" marker, the `⎿` result prefix,
    /// or plain ink (per line gutter colouring on unfold).
    fn style_row(row: &str) -> UiLine<'static> {
        let after_gutter = Self::strip_diff_gutter_number(row);
        let style = if after_gutter.starts_with('+') {
            Style::default().fg(palette::OK)
        } else if after_gutter.starts_with('-')
            || row.contains("error:")
            || row.starts_with("\u{2717}")
        {
            Style::default().fg(palette::DANGER)
        } else if row.contains("Running ") {
            Style::default().fg(palette::WAIT)
        } else if row.starts_with(transcript::RESULT_GLYPH) || row.starts_with('\u{2026}') {
            Style::default().fg(palette::INK_3)
        } else {
            Style::default().fg(palette::INK)
        };
        UiLine::from(Span::styled(row.to_string(), style))
    }

    /// Drops a `"<n> "` diff gutter prefix (`transcript::diff_gutter_lines`'s
    /// `"1 +alpha"`) so the `+`/`-` sign coloring above reads the same way
    /// whether the row carries a line number or not.
    fn strip_diff_gutter_number(row: &str) -> &str {
        match row.split_once(' ') {
            Some((digits, rest))
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
            {
                rest
            }
            _ => row,
        }
    }

    /// A `!` line's card rows: the command in ink, its output muted, a
    /// failure in the error tone and an interrupted line quiet (the
    /// desktop's exec card words).
    fn shell_row(row: &str) -> UiLine<'static> {
        let style = if row.starts_with("  Failed (exit") {
            Style::default().fg(palette::DANGER)
        } else if row.starts_with("! ") {
            Style::default().fg(palette::INK)
        } else {
            Style::default().fg(palette::INK_3)
        };
        UiLine::from(Span::styled(row.to_string(), style))
    }

    /// The transcript's rows, each styled by its line's kind: prose (and the
    /// reply still streaming) through markdown, an auto line muted or in the
    /// error tone by the line itself, a message the user sent dimmed (4.11), a
    /// `!` card by `shell_row`, and tool rows by `style_row`, never by what a
    /// prose line starts with.
    fn transcript_rows(&self, width: u16) -> Vec<UiLine<'static>> {
        use crate::tui::transcript::Line;
        let mut rows: Vec<UiLine> = Vec::new();
        let lines = self.transcript.visible_lines(self.utf8);
        if lines.is_empty() {
            rows.extend(self.welcome_rows(width));
        }
        for (i, line) in lines.iter().enumerate() {
            match self.transcript.lines.get(i) {
                None | Some(Line::Paragraph(_)) => rows.extend(markdown::render(line, width)),
                Some(Line::Auto { error, .. }) => {
                    let tone = if *error {
                        palette::DANGER
                    } else {
                        palette::INK_3
                    };
                    rows.push(UiLine::from(Span::styled(
                        line.clone(),
                        Style::default().fg(tone),
                    )));
                }
                Some(Line::Hook(_)) => rows.push(UiLine::from(Span::styled(
                    line.clone(),
                    Style::default().fg(palette::INK_3),
                ))),
                Some(Line::User { .. }) => {
                    for row in line.split('\n') {
                        rows.push(UiLine::from(Span::styled(
                            row.to_string(),
                            Style::default()
                                .fg(palette::INK_3)
                                .add_modifier(Modifier::DIM),
                        )));
                    }
                }
                Some(Line::Shell { .. }) => {
                    rows.extend(line.split('\n').map(Self::shell_row));
                }
                // A tool row a mod drew, in the engine's place.
                Some(Line::ToolCall { id, .. })
                    if self.mods.site_lines("ToolUse", id, width).is_some() =>
                {
                    rows.extend(
                        self.mods
                            .site_lines("ToolUse", id, width)
                            .unwrap_or_default(),
                    );
                }
                Some(Line::ToolResult { id, .. })
                    if self.mods.site_lines("ToolResult", id, width).is_some() =>
                {
                    rows.extend(
                        self.mods
                            .site_lines("ToolResult", id, width)
                            .unwrap_or_default(),
                    );
                }
                Some(_) => {
                    for row in line.split('\n') {
                        rows.push(Self::style_row(row));
                    }
                }
            }
        }
        rows
    }

    /// The rows under the transcript that are this client's own and no log
    /// item yet: a `!` line still running and each
    /// steer posted and not logged, `Steering` in the wait tone as the
    /// desktop marks its card.
    fn pending_rows(&self) -> Vec<UiLine<'static>> {
        let mut rows = Vec::new();
        if let Some(command) = &self.shell_running {
            rows.push(UiLine::from(Span::styled(
                format!("Running ! {command}\u{2026} (esc stops it)"),
                Style::default().fg(palette::WAIT),
            )));
            // A line still running after 10 s may be a shell waiting for
            // more input, a stray quote's open group.
            if self
                .shell_since
                .is_some_and(|at| at.elapsed() >= SHELL_HINT_AFTER)
            {
                rows.push(UiLine::from(Span::styled(
                    "Still running after 10 s; if the shell waits for more input (an unclosed quote), esc stops it"
                        .to_string(),
                    Style::default().fg(palette::INK_3),
                )));
            }
        }
        for steer in &self.steers {
            for (i, line) in steer.text.split('\n').enumerate() {
                let lead = if i == 0 { "Steering " } else { "         " };
                rows.push(UiLine::from(vec![
                    Span::styled(lead, Style::default().fg(palette::WAIT)),
                    Span::styled(line.to_string(), Style::default().fg(palette::INK_3)),
                ]));
            }
        }
        rows
    }

    fn render_transcript(&self, frame: &mut Frame, area: Rect) {
        let mut rows = self.transcript_rows(area.width);
        rows.extend(self.pending_rows());
        // A slash command's answer (`/status`, `/route`, `/sessions`) under
        // the transcript, until the next one replaces it.
        // Wrapped at the width, never cut mid word.
        if let Some(message) = &self.last_message {
            for line in message.split('\n') {
                // A `/mods` row of a mod that failed to load, in red.
                let colour = if line.starts_with(crate::tui::mods::FAILED_MARK) {
                    ratatui::style::Color::Red
                } else {
                    palette::INK_3
                };
                for row in wrap_words(line, area.width.max(1) as usize) {
                    rows.push(UiLine::from(Span::styled(row, Style::default().fg(colour))));
                }
            }
        }
        // A usage limit wait, its countdown read off the
        // clock at each draw.
        if let Some(until) = self.waiting_until {
            rows.push(UiLine::from(Span::styled(
                crate::tui::sessions::wait_text(until, chrono::Utc::now().timestamp()),
                Style::default().fg(palette::WAIT),
            )));
        }
        let height = area.height as usize;
        let start = rows.len().saturating_sub(height);
        let visible = rows[start..].to_vec();
        frame.render_widget(Paragraph::new(visible), area);
        // Links once the text is drawn: OSC 8
        // where the terminal takes it, underlined everywhere.
        let markdown = self.markdown_links.links(
            self.transcript.lines.iter().filter_map(|line| match line {
                crate::tui::transcript::Line::Paragraph(text) => Some(text.as_str()),
                _ => None,
            }),
            self.transcript.partial(),
        );
        links::hyperlink(
            frame.buffer_mut(),
            area,
            self.osc8,
            self.cwd.as_deref(),
            &self.link_files,
            &markdown,
        );
    }

    /// The queued messages on one row above the composer, the
    /// desktop's `Queued` lead, each cut to one line.
    fn render_queue(&self, frame: &mut Frame, area: Rect) {
        let items: Vec<String> = self
            .queue
            .iter()
            .map(|q| crate::tui::rewind::label(q))
            .collect();
        let line = UiLine::from(vec![
            Span::styled("Queued ", Style::default().fg(palette::WAIT)),
            Span::styled(
                items.join(" \u{00b7} "),
                Style::default().fg(palette::INK_3),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    fn welcome_rows(&self, width: u16) -> Vec<UiLine<'static>> {
        let version = env!("CARGO_PKG_VERSION");
        let model_line = self
            .last_route_line
            .clone()
            .unwrap_or_else(|| crate::tui::app::NO_ROUTE.to_string());
        let directory = self
            .cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        // The folder fits the line, cut at a separator.
        let room = (width as usize).saturating_sub(model_line.chars().count() + 3);
        let directory = welcome::elide_path(&directory, room.max(12));
        welcome::body_lines(version, &model_line, &directory, self.utf8)
            .into_iter()
            .map(|s| UiLine::from(Span::styled(s, Style::default().fg(palette::INK_3))))
            .collect()
    }

    fn render_input(&self, frame: &mut Frame, area: Rect) {
        // The input line is one row tall; in multi line mode (armed by
        // Shift+Enter) only the line being typed now is worth showing, with
        // a marker that more lines sit above it.
        let marker = if self.input.is_multiline() {
            "\u{2026} "
        } else {
            "\u{203a} "
        };
        let current_line = self.input.current_line();
        // The composer stays live while a turn runs: its
        // placeholder then says Enter steers and Tab queues.
        let style = Style::default().fg(palette::INK);
        let text = if current_line.is_empty() && self.status.is_running() {
            format!("{marker}{}", crate::tui::input::PLACEHOLDER_RUNNING)
        } else if current_line.is_empty() {
            format!("{marker}{}", crate::tui::input::PLACEHOLDER)
        } else {
            format!("{marker}{current_line}")
        };
        let text_style = if current_line.is_empty() {
            Style::default()
                .fg(palette::INK_3)
                .add_modifier(Modifier::DIM)
        } else {
            style
        };
        frame.render_widget(Paragraph::new(Span::styled(text, text_style)), area);
    }

    fn render_status(&self, frame: &mut Frame, area: Rect) {
        if self.status.is_running() {
            self.render_working_line(frame, area);
            return;
        }
        let color = match self.status.state {
            crate::tui::status::RunState::Idle => palette::INK_3,
            crate::tui::status::RunState::Thinking | crate::tui::status::RunState::Tool => {
                palette::WAIT
            }
            crate::tui::status::RunState::Waiting => palette::WAIT,
            crate::tui::status::RunState::Done => palette::OK,
            crate::tui::status::RunState::Error => palette::DANGER,
        };
        // The footer: the status line's own text, the token count
        // once known, and the `? for shortcuts` hint every idle footer
        // carries.
        let mut text = self.status.line(self.utf8);
        if let Some(tokens) = self.status.tokens {
            text.push_str(&format!(" {tokens} tok"));
        }
        text.push_str(&self.footer_extras());
        text.push_str(&self.track.status());
        if let Some(hit) = self.cache_hit {
            text.push_str(&format!(" \u{2022} cache {hit}% hit"));
        }
        text.push_str(" \u{2022} ? for shortcuts");
        frame.render_widget(
            Paragraph::new(Span::styled(text, Style::default().fg(color))),
            area,
        );
    }

    /// The working indicator: a `•` bullet, the shimmering (or
    /// static dim, degraded) header word, and the exact
    /// `(Ns • esc to interrupt)` suffix, with a token count once usage has
    /// arrived.
    fn render_working_line(&self, frame: &mut Frame, area: Rect) {
        let mut spans = vec![Span::styled(
            "\u{2022} ",
            Style::default().fg(palette::WAIT),
        )];
        spans.extend(working::render(
            working::HEADER_WORD,
            self.status.elapsed(),
            self.shimmer_enabled,
        ));
        spans.push(Span::styled(
            working::suffix(self.status.elapsed(), self.status.tokens),
            Style::default()
                .fg(palette::INK_3)
                .add_modifier(Modifier::DIM),
        ));
        match self.dictation_phase {
            DictationPhase::Listening => spans.push(Span::raw(" listening")),
            DictationPhase::Transcribing => spans.push(Span::raw(" transcribing")),
            DictationPhase::Idle => {}
        }
        let extras = self.footer_extras();
        if !extras.is_empty() {
            spans.push(Span::styled(extras, Style::default().fg(palette::INK_3)));
        }
        frame.render_widget(Paragraph::new(UiLine::from(spans)), area);
    }

    /// What the footer adds: the next
    /// turn's model, effort and mode where any is set, the preset named,
    /// and a stashed draft.
    pub fn footer_extras(&self) -> String {
        let mut out = String::new();
        let preset = self.preset.as_ref();
        let pin: Vec<&str> = [
            self.pin_model
                .as_ref()
                .map(|p| p.model.as_str())
                .or(preset.map(|p| p.model.as_str())),
            self.pin_effort
                .as_deref()
                .or(self.session_effort.as_deref())
                .or(preset.and_then(|p| p.effort.as_deref())),
            self.mode.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !pin.is_empty() {
            out.push_str(&format!(" \u{2022} next turn: {}", pin.join(" ")));
            if let Some(preset) = preset {
                out.push_str(&format!(" (preset {})", preset.name));
            }
        }
        if self.input.has_stash() {
            out.push_str(" \u{2022} stash: 1 draft (ctrl+s)");
        }
        out
    }

    /// The `/` popup: two columns, name and description, the
    /// selected row picked out with a leading marker since a terminal
    /// reverse video row can read poorly against `--ink-3` descriptions.
    fn render_slash_popup(&self, frame: &mut Frame, area: Rect) {
        use crate::tui::overlays::{boxed, column, hint, row};
        let query = self.slash_query().unwrap_or_default();
        let rows = self.slash_rows(&query);
        let selected = self.slash_popup.selected.min(rows.len().saturating_sub(1));
        let labels: Vec<String> = rows.iter().map(|(name, _)| format!("/{name}")).collect();
        let width = column(labels.iter().map(String::as_str));
        let mut lines: Vec<UiLine> = labels
            .into_iter()
            .zip(&rows)
            .enumerate()
            .map(|(i, (label, (_, desc)))| row(label, desc.as_str(), width, i == selected))
            .collect();
        // With more commands than the screen
        // holds, the rows scroll with the selection, so the hint and the
        // borders always show.
        let room = (area.height as usize).saturating_sub(3).max(1);
        if lines.len() > room {
            let start = (selected + 1).saturating_sub(room).min(lines.len() - room);
            lines = lines.into_iter().skip(start).take(room).collect();
        }
        lines.push(hint("tab to complete, enter to run, esc to close"));
        boxed(frame, area, "commands", lines);
    }

    /// The approval modal: the desktop card's question (`Run this
    /// command?`, `Make these edits?`, `Allow <tool>?`, the same words for
    /// the open session's call and a child's, the child named before it),
    /// the call's input in words, the numbered options and the closing
    /// hint line. The box is as tall as its lines once wrapped at its width
    ///  (a fixed nine rows cut the hint, and a long child
    /// title pushed an option out).
    fn render_approval(&self, frame: &mut Frame, area: Rect, approval: &PendingApproval) {
        let width = area.width.min(64);
        let trust = approval.name == "trust";
        let escalation = escalation_of(&approval.name, &approval.input);
        // The usage guard's question, answered once, with the
        // server's reason under it.
        let guard = approval.name == "guard";
        let child = approval
            .child
            .as_ref()
            .map(|c| crate::tui::rewind::cut_to(&c.name, CHILD_NAME_CHARS));
        let asked = crate::tui::approval::question(&approval.name, &approval.input);
        let question = if trust {
            "Trust this project's hooks?".to_string()
        } else if let Some((mode, _)) = &escalation {
            format!(
                "{} outside the sandbox, under {mode}",
                asked.trim_end_matches('?')
            ) + "?"
        } else if let Some(child) = &child {
            format!("{child} asks: {asked}")
        } else {
            asked
        };
        let reason = if trust {
            format!(
                "Reason: {} has hooks that run commands; none runs until you trust them",
                approval.input["root"].as_str().unwrap_or_default()
            )
        } else if let Some((_, why)) = &escalation {
            format!("Why: {why}")
        } else if guard {
            approval.input["reason"]
                .as_str()
                .unwrap_or("the usage guard asks")
                .to_string()
        } else if child.is_some() {
            format!(
                "{}, answered in the agent's own session",
                crate::tui::approval::detail(&approval.name, &approval.input)
            )
        } else {
            crate::tui::approval::detail(&approval.name, &approval.input)
        };
        let hooks = if trust {
            trust_rows(&approval.input)
        } else {
            Vec::new()
        };
        let options: &[(&str, char)] = if trust {
            &[
                ("1. Yes, trust these hooks (a)", 'a'),
                ("2. No, do not trust them (d)", 'd'),
            ]
        } else if escalation.is_some() || guard {
            &[("1. Yes, this once (a)", 'a'), ("2. No (d)", 'd')]
        } else {
            &[
                ("1. Yes, allow (a)", 'a'),
                ("2. No, deny (d)", 'd'),
                ("3. Yes, allow for the session (s)", 's'),
            ]
        };
        let mut lines = vec![
            UiLine::from(Span::styled(
                question,
                Style::default().add_modifier(Modifier::BOLD),
            )),
            UiLine::from(Span::styled(
                reason,
                Style::default()
                    .fg(palette::INK_3)
                    .add_modifier(Modifier::ITALIC),
            )),
        ];
        for row in hooks {
            lines.push(UiLine::from(Span::raw(row)));
        }
        lines.push(UiLine::from(""));
        for (i, (label, _)) in options.iter().enumerate() {
            let selected = i == self.approval_selected.min(options.len() - 1);
            let marker = if selected { "\u{203a} " } else { "  " };
            let style = if selected {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            lines.push(UiLine::from(Span::styled(
                format!("{marker}{label}"),
                style,
            )));
        }
        lines.push(UiLine::from(""));
        let muted = Style::default()
            .fg(palette::INK_3)
            .add_modifier(Modifier::DIM);
        lines.push(UiLine::from(vec![
            Span::styled("Press ", muted),
            Span::styled("enter", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(" to confirm or ", muted),
            Span::styled("esc", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(" to cancel", muted),
        ]));
        let inner = width.saturating_sub(2).max(1) as usize;
        let rows: usize = lines
            .iter()
            .map(|l| wrapped_rows(&l.to_string(), inner))
            .sum();
        let height = (rows as u16 + 2).min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let title = match &child {
            Some(child) => format!("approval needed \u{00b7} {child}"),
            None => "approval needed".to_string(),
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette::WAIT));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .alignment(Alignment::Left)
                .wrap(Wrap { trim: false }),
            popup,
        );
    }

    /// `?` on an empty line: the shortcut table.
    fn render_shortcuts(&self, frame: &mut Frame, area: Rect) {
        let width = area.width.min(64);
        let height = 15.min(area.height);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let popup = Rect {
            x,
            y,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let rows = [
            "enter         send",
            "shift+enter   newline",
            "up / down     this session's history, or move in a popup",
            "ctrl+up/down  every session's history",
            "ctrl+s        stash the draft, again to restore",
            "tab           complete, or queue while a turn runs",
            "esc           interrupt, esc esc edits a message",
            "@ / ! / !!    attach a file / run a command / send its output",
            "ctrl+c        interrupt, then clear, then quit",
            "ctrl+o        expand a folded tool result fully",
            "/             open the command popup",
        ];
        let lines: Vec<UiLine> = rows
            .iter()
            .map(|r| UiLine::from(Span::raw((*r).to_string())))
            .collect();
        let block = Block::default()
            .title("shortcuts")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette::INK_3));
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }
}

/// One row per hook a `trust` proposal lists: event, matcher, what it
/// runs (command, url or prompt) and the first 12 characters of its hash.
pub fn trust_rows(input: &serde_json::Value) -> Vec<String> {
    input["hooks"]
        .as_array()
        .map(|hooks| {
            hooks
                .iter()
                .map(|hook| {
                    let field = |key: &str| hook[key].as_str().unwrap_or_default();
                    let runs = [field("command"), field("url"), field("prompt")]
                        .into_iter()
                        .find(|s| !s.is_empty())
                        .unwrap_or_default();
                    let hash: String = field("hash").chars().take(12).collect();
                    let matcher = match field("matcher") {
                        "" => String::new(),
                        m => format!(" [{m}]"),
                    };
                    format!("  {}{matcher} {runs} {hash}", field("event"))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl App {
    /// `/undo`'s question: the files the newest turn not undone changed.
    /// `/sandbox`'s picker, or its `unconfined` confirmation.
    fn render_sandbox_picker(&self, frame: &mut Frame, area: Rect, picker: SandboxPicker) {
        let width = area.width.min(64);
        let height = 8.min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let row = |label: String, selected: bool| {
            let (marker, style) = if selected {
                (
                    "\u{203a} ",
                    Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED),
                )
            } else {
                ("  ", Style::default())
            };
            UiLine::from(Span::styled(format!("{marker}{label}"), style))
        };
        let mut lines = Vec::new();
        match picker {
            SandboxPicker::Choose { selected } => {
                lines.push(UiLine::from(Span::styled(
                    "Run this session's commands under",
                    Style::default().add_modifier(Modifier::BOLD),
                )));
                for (i, mode) in SANDBOX_MODES.iter().enumerate() {
                    lines.push(row(format!("{}. {mode}", i + 1), i == selected));
                }
            }
            SandboxPicker::ConfirmUnconfined { yes } => {
                lines.push(UiLine::from(Span::styled(
                    "Run every command with no sandbox at all?",
                    Style::default().add_modifier(Modifier::BOLD),
                )));
                lines.push(UiLine::from(Span::styled(
                    "Commands may then write anything you may.",
                    Style::default().fg(palette::INK_3),
                )));
                lines.push(row("No".to_string(), !yes));
                lines.push(row("Yes, unconfined".to_string(), yes));
            }
        }
        lines.push(UiLine::from(Span::styled(
            "enter to choose, esc to keep the mode",
            Style::default().fg(palette::INK_3),
        )));
        let block = Block::default()
            .title("sandbox")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette::WAIT));
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }

    fn render_resume_ask(&self, frame: &mut Frame, area: Rect) {
        let width = area.width.min(64);
        let height = 7.min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let lines = vec![
            UiLine::from(Span::styled(
                "Resume this idle conversation?",
                Style::default().add_modifier(Modifier::BOLD),
            )),
            UiLine::from("It is large and has sat idle, so resuming re-sends it all and"),
            UiLine::from("may use a big share of your five hour limit."),
            UiLine::from(""),
            UiLine::from(Span::styled(
                "enter or s start fresh, a resume anyway, esc edit",
                Style::default().fg(palette::INK_3),
            )),
        ];
        let block = Block::default()
            .title("resume")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette::WAIT));
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }

    fn render_undo_confirm(&self, frame: &mut Frame, area: Rect, confirm: &Checkpoint) {
        let shown = confirm.files.len().min(6);
        let width = area.width.min(64);
        let height = (6 + shown as u16).min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let n = confirm.files.len();
        let noun = if n == 1 { "file" } else { "files" };
        let mut lines = vec![UiLine::from(Span::styled(
            format!("Undo {n} {noun} this turn changed?"),
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        for file in &confirm.files[..shown] {
            lines.push(UiLine::from(Span::raw(format!("  {file}"))));
        }
        if n > shown {
            lines.push(UiLine::from(Span::styled(
                format!("  \u{2026} and {} more", n - shown),
                Style::default().fg(palette::INK_3),
            )));
        }
        lines.push(UiLine::from(""));
        lines.push(UiLine::from(Span::styled(
            "a or enter to undo, d or esc to keep them",
            Style::default().fg(palette::INK_3),
        )));
        let block = Block::default()
            .title("undo")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette::WAIT));
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }
}

/// Applies a `Command` against a live server connection. Split out of `App`
/// itself so the model stays free of I/O; `mod.rs`'s real event loop and the
/// end to end test both call this the same way.
pub fn apply_command(client: &Client, session_id: &str, command: Command) -> Result<bool> {
    match command {
        // Whether the server took it; a 409 (`Sent::Busy`) reads false, and
        // `mod.rs`'s loop queues the message then.
        Command::SendTurn(turn) => Ok(matches!(
            client.send_turn(session_id, &turn)?,
            crate::tui::client::Sent::Accepted
        )),
        Command::Steer(text, effort) => Ok(matches!(
            client.steer(session_id, &text, effort.as_deref())?,
            crate::tui::client::Sent::Accepted
        )),
        Command::Decide {
            tool_call_id,
            allow,
            remember,
            session,
        } => {
            // The turn id is not tracked separately from the session in this
            // client; the server keys a decision by tool call id within the
            // session's single in flight turn, so an empty turn field is the
            // simplest reading that still names the call being answered. A
            // child's own approval goes to the child's session.
            let target = session.as_deref().unwrap_or(session_id);
            client.decide(target, "", &tool_call_id, allow, remember)?;
            Ok(true)
        }
        Command::Abort => {
            client.abort(session_id)?;
            Ok(true)
        }
        // `mod.rs`'s event loop intercepts every one of these before ever
        // reaching `apply_command`: `Quit` ends the loop outright, the
        // dictation, copy and notify commands are local I/O with no session
        // at all, and the rest each need their own `Client` calls (and an
        // answer drawn back into the app) that this function's
        // `Result<bool>` shape (one write, one outcome) has no room for.
        // This arm only keeps the match exhaustive for a caller, or a future
        // test, that hands one in anyway; it is never reached by the real
        // event loop.
        Command::Resume(_)
        | Command::StartFresh { .. }
        | Command::ListSessions
        | Command::ListSessionsIn(_)
        | Command::CompactIdle(_)
        | Command::ListMods
        | Command::ModRun { .. }
        | Command::ModEvent(_)
        | Command::ListModels
        | Command::ListMcp
        | Command::PinModel(_)
        | Command::PinEffort(_)
        | Command::ListPresets
        | Command::PickPreset(_)
        | Command::Slot(_)
        | Command::Fork
        | Command::ForkAt(_)
        | Command::ForkCut(_)
        | Command::OpenBacktrack
        | Command::OpenRewind
        | Command::Rewind { .. }
        | Command::Compact
        | Command::Undo { .. }
        | Command::Shell(_)
        | Command::StopShell
        | Command::LoadFiles
        | Command::Copy { .. }
        | Command::Notify(_)
        | Command::SetNotify(_)
        | Command::FollowChild(_)
        | Command::UnfollowChild(_)
        | Command::Quit
        | Command::StartDictation
        | Command::StopDictation
        | Command::SetSandbox(_)
        | Command::Track(_)
        | Command::Status
        | Command::Search(_)
        | Command::ListArchived
        | Command::SetFlag(_)
        | Command::Usage
        | Command::Continue => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};

    fn typed(app: &mut App, line: &str) -> Option<Command> {
        for c in line.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter))
    }

    /// `/mcp` asks the loop for `GET /mcp`, and `/help`
    /// and the slash popup list it.
    #[test]
    fn slash_mcp_lists_the_mcp_servers() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(typed(&mut app, "/mcp"), Some(Command::ListMcp));
        typed(&mut app, "/help");
        assert!(app.last_message.as_deref().unwrap().contains("/mcp"));
        assert!(
            super::super::slash::SlashPopup::filtered("mc")
                .iter()
                .any(|(name, _)| *name == "mcp")
        );
    }

    /// `/mode` names the mode, `/mode auto` sends
    /// `auto` with every later turn, a bad word says the choices, a resume
    /// clears the pick, and `/help` lists it.
    #[test]
    fn slash_mode_picks_every_later_turns_mode_and_shows_it() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(typed(&mut app, "/mode"), None);
        assert_eq!(
            app.last_message.as_deref(),
            Some("Mode: the session's own; /mode ask|auto|edits|plan|bypass picks the next turn's")
        );
        assert_eq!(
            typed(&mut app, "hi"),
            Some(Command::SendTurn(Outgoing::plain("hi", None)))
        );
        for (word, mode) in [
            ("ask", "default"),
            ("edits", "acceptEdits"),
            ("plan", "plan"),
            ("bypass", "bypassPermissions"),
            ("auto", "auto"),
        ] {
            assert_eq!(typed(&mut app, &format!("/mode {word}")), None);
            assert_eq!(app.mode.as_deref(), Some(mode));
        }
        assert_eq!(
            app.last_message.as_deref(),
            Some(
                "Mode: auto (auto) from the next turn, Claude Code's classifier decides, risky calls still ask"
            )
        );
        assert_eq!(
            typed(&mut app, "one"),
            Some(Command::SendTurn(Outgoing::plain("one", Some("auto"))))
        );
        assert_eq!(
            typed(&mut app, "two"),
            Some(Command::SendTurn(Outgoing::plain("two", Some("auto"))))
        );
        typed(&mut app, "/mode");
        assert_eq!(
            app.last_message.as_deref(),
            Some(
                "Mode: auto (auto), Claude Code's classifier decides, risky calls still ask; sent with every turn until changed"
            )
        );
        typed(&mut app, "/mode yolo");
        assert_eq!(
            app.last_message.as_deref(),
            Some("/mode <mode>: ask, auto, edits, plan or bypass")
        );
        assert_eq!(app.mode.as_deref(), Some("auto"));
        typed(&mut app, "/help");
        assert!(
            app.last_message
                .as_deref()
                .unwrap()
                .contains("/mode [mode]")
        );
        app.begin_resume("s2".into());
        assert_eq!(app.mode, None);
        assert!(
            crate::tui::slash::COMMANDS
                .iter()
                .any(|(name, _)| *name == "mode")
        );
        assert_eq!(
            crate::tui::client::turn_body("x", Some("auto")),
            serde_json::json!({"text": "x", "mode": "auto"})
        );
        assert_eq!(
            crate::tui::client::turn_body("x", None),
            serde_json::json!({"text": "x"})
        );
    }

    /// An auto line is muted, a deny in the error
    /// tone, and neither is handed to markdown as prose.
    #[test]
    fn an_auto_line_is_muted_and_a_deny_reads_as_an_error() {
        // Text alone styles nothing: a tool's output reading `Auto: ...`
        // stays plain ink.
        let fg = |row: &str| App::style_row(row).spans[0].style.fg;
        assert_eq!(fg("Auto: denied (m): rm -rf"), Some(palette::INK));
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for verdict in ["allow", "deny"] {
            app.transcript.apply(
                &ServerEvent::parse(
                    "auto.decision",
                    &format!(
                        r#"{{"call_id":"c1","verdict":"{verdict}","reason":"r","model":null}}"#
                    ),
                )
                .unwrap(),
            );
        }
        let rows = app.transcript_rows(80);
        let styled: Vec<(String, Option<ratatui::style::Color>)> = rows
            .iter()
            .map(|r| (r.spans[0].content.to_string(), r.spans[0].style.fg))
            .collect();
        assert_eq!(
            styled,
            [
                ("Auto: allowed: r".to_string(), Some(palette::INK_3)),
                ("Auto: denied: r".to_string(), Some(palette::DANGER)),
            ]
        );
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn typing_and_enter_produces_a_send_turn_command() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "hello".chars() {
            assert!(app.on_key(key(KeyCode::Char(c))).is_none());
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            command,
            Some(Command::SendTurn(Outgoing::plain("hello", None)))
        );
    }

    #[test]
    fn a_slash_route_command_reads_the_last_route_line_with_no_network_command() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::Route {
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        });
        for c in "/route".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, None);
        assert_eq!(
            app.last_message.as_deref(),
            Some("anthropic/claude-sonnet-5")
        );
    }

    #[test]
    fn a_slash_pet_command_prints_the_current_state_as_one_line() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::ToolCall {
            id: String::new(),
            name: "read".into(),
            input: serde_json::json!({}),
        });
        for c in "/pet".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, None);
        assert_eq!(app.last_message.as_deref(), Some("\u{2699} tool working"));
    }

    fn approval_needed(app: &mut App, tool_call_id: &str) {
        app.on_server_event(&ServerEvent::ApprovalNeeded {
            approval_id: "ap1".into(),
            tool_call_id: tool_call_id.into(),
            name: "hello_echo".into(),
            input: serde_json::json!({}),
        });
        assert!(app.approval.is_open());
    }

    /// The overlay closes when its call's result arrives (the server
    /// closed it timed out) or the turn ends, so no later key posts a
    /// decision; another call's result leaves it open.
    #[test]
    fn an_approval_overlay_closes_on_its_calls_result_or_the_turns_end() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        approval_needed(&mut app, "tc1");
        let other = ServerEvent::parse("tool.result", r#"{"id":"tc0","content":"ok"}"#).unwrap();
        app.on_server_event(&other);
        assert!(app.approval.is_open());
        let closed = ServerEvent::parse(
            "tool.result",
            r#"{"id":"tc1","is_error":true,"content":"No decision came.","closed":"timed_out"}"#,
        )
        .unwrap();
        app.on_server_event(&closed);
        assert!(!app.approval.is_open());
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), None);

        approval_needed(&mut app, "tc2");
        app.on_server_event(&ServerEvent::TurnDone { reason: None });
        assert!(!app.approval.is_open());
        assert_eq!(app.on_key(key(KeyCode::Char('d'))), None);
    }

    #[test]
    fn an_approval_needed_event_opens_the_overlay_and_a_key_resolves_it() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::ApprovalNeeded {
            approval_id: "ap1".into(),
            tool_call_id: "tc1".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({}),
        });
        assert!(app.approval.is_open());
        // While parked, ordinary typing does nothing to the input box.
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(app.input.text(), "");
        let command = app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            command,
            Some(Command::Decide {
                tool_call_id: "tc1".into(),
                allow: false,
                remember: false,
                session: None,
            })
        );
        assert!(!app.approval.is_open());
    }

    #[test]
    fn enter_confirms_the_default_approval_option_and_esc_cancels() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::ApprovalNeeded {
            approval_id: "ap1".into(),
            tool_call_id: "tc1".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({}),
        });
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            command,
            Some(Command::Decide {
                tool_call_id: "tc1".into(),
                allow: true,
                remember: false,
                session: None,
            })
        );
    }

    #[test]
    fn a_numbered_option_decides_the_approval_the_same_as_its_letter() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::ApprovalNeeded {
            approval_id: "ap1".into(),
            tool_call_id: "tc1".into(),
            name: "apply_patch".into(),
            input: serde_json::json!({}),
        });
        let command = app.on_key(key(KeyCode::Char('3')));
        assert_eq!(
            command,
            Some(Command::Decide {
                tool_call_id: "tc1".into(),
                allow: true,
                remember: true,
                session: None,
            })
        );
    }

    /// Esc stops a running turn (and marks the
    /// stop, so the queue comes back); on an idle session with an empty
    /// composer the first Esc says what a second does, and the second opens
    /// the message picker. Esc never quits.
    #[test]
    fn esc_stops_a_turn_and_esc_esc_on_an_idle_session_opens_the_backtrack() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::TextDelta { text: "hi".into() });
        assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Command::Abort));
        assert!(app.stopping);
        app.on_server_event(&ServerEvent::TurnDone { reason: None });
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert_eq!(
            app.last_message.as_deref(),
            Some("esc again to edit a previous message")
        );
        assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Command::OpenBacktrack));
        // With text typed, Esc leaves it alone.
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert_eq!(app.input.text(), "x");
    }

    #[test]
    fn slash_voice_arms_then_disarms_and_f5_does_nothing_while_disarmed() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert!(!app.voice_armed);
        assert_eq!(app.on_key(key(KeyCode::F(5))), None);
        assert_eq!(app.dictation_phase, DictationPhase::Idle);

        for c in "/voice".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter));
        assert!(app.voice_armed);

        for c in "/voice".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter));
        assert!(!app.voice_armed);
    }

    #[test]
    fn armed_f5_starts_then_stops_dictation_walking_idle_listening_transcribing() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.voice_armed = true;
        assert_eq!(
            app.on_key(key(KeyCode::F(5))),
            Some(Command::StartDictation)
        );
        assert_eq!(app.dictation_phase, DictationPhase::Listening);
        assert_eq!(app.on_key(key(KeyCode::F(5))), Some(Command::StopDictation));
        assert_eq!(app.dictation_phase, DictationPhase::Transcribing);
        // A third press while still transcribing does nothing.
        assert_eq!(app.on_key(key(KeyCode::F(5))), None);
    }

    #[test]
    fn a_dictated_transcript_lands_in_the_input_wrapped_in_markers() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.input.insert('h');
        app.input.insert('i');
        app.dictation_phase = DictationPhase::Transcribing;
        app.insert_dictated_text(&crate::tui::dictation::mark("hello world", true));
        assert_eq!(app.input.text(), "hi\u{2039}hello world\u{203a}");
        assert_eq!(app.dictation_phase, DictationPhase::Idle);
    }

    #[test]
    fn a_dictation_failure_prints_one_status_line_and_touches_no_input() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.dictation_phase = DictationPhase::Transcribing;
        app.dictation_failed("no dictation engine configured, run `omnix setup dictation`");
        assert_eq!(app.dictation_phase, DictationPhase::Idle);
        assert_eq!(app.input.text(), "");
        assert!(
            app.last_message
                .as_deref()
                .unwrap()
                .starts_with("dictation:")
        );
    }

    /// The frames a terminal client gets for a pane and a band.
    fn mods_app() -> App {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_mod_frame(
            "mod.list",
            &serde_json::json!({"mods": [{"name": "calls", "version": "1.0.0", "scope": "dev",
                "enabled": true, "loaded": true, "commands": [{"name": "tool-calls", "description": "Shows the calls"}]}]}),
        );
        app.on_mod_frame(
            "mod.ui",
            &serde_json::json!({"mod": "calls", "component": "Pane", "requestId": "tool-calls",
                "props": {"title": "Tool calls"},
                "tree": {"type": "Box", "props": {"flexDirection": "column"}, "children": [
                    {"type": "Text", "props": {"bold": true}, "children": ["2 calls"]},
                    {"type": "Text", "props": {"dimColor": true}, "children": ["done Read"]}]}}),
        );
        app.on_mod_frame(
            "mod.ui",
            &serde_json::json!({"mod": "band", "component": "AbovePrompt", "requestId": "s1", "session": "s1",
                "props": {}, "tree": {"type": "Box", "props": {}, "children": [
                    {"type": "Text", "props": {"dimColor": true}, "children": ["Last turn: 3s "]},
                    {"type": "Button", "props": {"label": "Hide", "onPress": {"mod": "band", "handle": 7}}, "children": []}]}}),
        );
        app.on_mod_frame(
            "mod.status",
            &serde_json::json!({"mod": "calls", "text": "watching"}),
        );
        app
    }

    fn screen(app: &App, width: u16, height: u16) -> Vec<String> {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn a_mods_pane_docks_right_at_160_columns_and_goes_inline_at_100() {
        let app = mods_app();
        let wide = screen(&app, 160, 30);
        let pane_row = wide.iter().find(|r| r.contains("Tool calls")).unwrap();
        assert!(pane_row.find("Tool calls").unwrap() > 100, "{pane_row}");
        assert!(
            wide.iter().any(|r| r.contains("Last turn: 3s [ Hide ]")),
            "{wide:#?}"
        );
        assert!(
            wide.iter().any(|r| r.contains("calls: watching")),
            "{wide:#?}"
        );
        let narrow = screen(&app, 100, 30);
        let pane_row = narrow
            .iter()
            .position(|r| r.contains("Tool calls"))
            .unwrap();
        let band_row = narrow.iter().position(|r| r.contains("Last turn")).unwrap();
        assert!(narrow[pane_row].starts_with("Tool calls"), "{narrow:#?}");
        assert!(pane_row < band_row, "{narrow:#?}");
        // A blank row between the inline pane and the band.
        assert!(narrow[band_row - 1].trim().is_empty(), "{narrow:#?}");
    }

    #[test]
    fn tab_hands_the_keys_to_a_mods_button_and_enter_presses_it() {
        let mut app = mods_app();
        assert_eq!(app.on_key(key(KeyCode::Tab)), None);
        match app.on_key(key(KeyCode::Enter)) {
            Some(Command::ModEvent(event)) => {
                assert_eq!(event.mod_name, "band");
                assert_eq!(event.kind, "press");
                assert_eq!(event.body["element"], 7);
            }
            other => panic!("{other:?}"),
        }
        // Esc gives the keys back to the prompt.
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert_eq!(app.mods.focus, None);
    }

    #[test]
    fn a_mods_log_row_lands_in_its_sessions_transcript_after_the_reply() {
        use super::super::transcript::{Line, ServerEvent};
        let mut app = mods_app();
        let paragraphs = |app: &App| -> Vec<String> {
            app.transcript
                .lines
                .iter()
                .filter_map(|l| match l {
                    Line::Paragraph(p) => Some(p.clone()),
                    _ => None,
                })
                .collect()
        };
        app.on_server_event(&ServerEvent::TextDelta {
            text: "part one ".into(),
        });
        app.on_mod_frame(
            "mod.log",
            &serde_json::json!({"mod": "guard", "session": "s1", "text": "saw Read", "to": "transcript"}),
        );
        app.on_server_event(&ServerEvent::TextDelta {
            text: "part two".into(),
        });
        // Held while the reply streams: no flash line, no row inside it.
        assert!(paragraphs(&app).is_empty(), "{:?}", paragraphs(&app));
        assert_eq!(app.last_message, None);
        app.on_server_event(&ServerEvent::TurnDone { reason: None });
        assert_eq!(
            paragraphs(&app),
            vec![
                "part one part two".to_string(),
                "guard: saw Read".to_string()
            ]
        );
        // Another session's row, or a timer's (no session), is a flash line.
        for session in [serde_json::json!("s2"), serde_json::Value::Null] {
            app.last_message = None;
            app.on_mod_frame(
                "mod.log",
                &serde_json::json!({"mod": "guard", "session": session, "text": "elsewhere", "to": "transcript"}),
            );
            assert_eq!(app.last_message.as_deref(), Some("guard: elsewhere"));
        }
        assert_eq!(paragraphs(&app).len(), 2);
        // A tool call ending the reply follows the row, in the order the
        // log records them.
        app.on_server_event(&ServerEvent::TextDelta {
            text: "reading".into(),
        });
        app.on_mod_frame(
            "mod.log",
            &serde_json::json!({"mod": "guard", "session": "s1", "text": "saw it", "to": "transcript"}),
        );
        app.on_server_event(&ServerEvent::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "a.txt"}),
        });
        let tail: Vec<String> = app.transcript.lines[app.transcript.lines.len() - 3..]
            .iter()
            .map(|l| match l {
                Line::Paragraph(p) => p.clone(),
                Line::ToolCall { .. } => "tool".to_string(),
                _ => "other".to_string(),
            })
            .collect();
        assert_eq!(tail, vec!["reading", "guard: saw it", "tool"]);
    }

    #[test]
    fn slash_mods_lists_them_and_a_mods_command_goes_to_the_server() {
        let mut app = mods_app();
        assert_eq!(typed(&mut app, "/mods"), Some(Command::ListMods));
        assert_eq!(
            typed(&mut app, "/tool-calls now"),
            Some(Command::ModRun {
                name: "tool-calls".into(),
                args: "now".into()
            })
        );
        assert!(
            app.slash_rows("tool")
                .iter()
                .any(|(n, d)| n == "tool-calls" && d.contains("(calls)"))
        );
        app.on_mod_frame(
            "mod.log",
            &serde_json::json!({"mod": "calls", "text": "noted", "to": "transcript"}),
        );
        assert_eq!(app.last_message.as_deref(), Some("calls: noted"));
    }

    /// The example mods' frames (`mods/`): those a server sent a terminal
    /// (`OMNIX_MODS_FRAMES/terminal.json`, written by `apps/omnix/tests/
    /// mods.rs`), else the same trees written here. The pane docks at 160
    /// columns and goes inline at 100, the band above the prompt; with
    /// `OMNIX_MODS_PROOF` set each screen is written there as a grid of
    /// `[symbol, fg, bg, modifiers]` for the proof captures.
    #[test]
    fn the_example_mods_draw_docked_at_160_and_inline_at_100() {
        use serde_json::{Value, json};
        let (session, frames): (String, Vec<(String, Value)>) = match std::env::var_os(
            "OMNIX_MODS_FRAMES",
        ) {
            Some(dir) => {
                let text =
                    std::fs::read_to_string(std::path::Path::new(&dir).join("terminal.json"))
                        .unwrap();
                let v: Value = serde_json::from_str(&text).unwrap();
                let frames = v["frames"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| (f[0].as_str().unwrap().to_string(), f[1].clone()))
                    .collect();
                (v["session"].as_str().unwrap().to_string(), frames)
            }
            None => (
                "s1".to_string(),
                vec![
                    (
                        "mod.ui".to_string(),
                        json!({"mod": "band", "component": "AbovePrompt", "requestId": "s1", "session": "s1", "props": {},
                            "tree": {"type": "Box", "props": {"gap": 1}, "children": [
                                {"type": "Text", "props": {"dimColor": true}, "children": ["Last turn:"]},
                                {"type": "Text", "props": {}, "children": ["0", "s, ", "2", " ", "tool calls", ", brief"]},
                                {"type": "Button", "props": {"label": "Hide", "onPress": {"mod": "band", "handle": 2}}, "children": []}]}}),
                    ),
                    (
                        "mod.ui".to_string(),
                        json!({"mod": "tool-calls", "component": "Pane", "requestId": "tool-calls", "session": "s1",
                            "props": {"title": "Tool calls"},
                            "tree": {"type": "Box", "props": {"flexDirection": "column"}, "children": [
                                {"type": "Text", "props": {"bold": true}, "children": ["2", " ", "tool calls"]},
                                {"type": "Text", "props": {"color": "error"}, "children": ["denied", " ", "Bash"]},
                                {"type": "Text", "props": {"dimColor": true}, "children": ["done", " ", "Read"]}]}}),
                    ),
                ],
            ),
        };
        let mut app = App::new(session, true, KeyCode::F(5));
        for (event, data) in &frames {
            app.on_mod_frame(event, data);
        }
        for width in [160u16, 100] {
            let rows = screen(&app, width, 30);
            let title = rows.iter().position(|r| r.contains("Tool calls")).unwrap();
            let band = rows.iter().position(|r| r.contains("Last turn:")).unwrap();
            assert!(rows[band].contains("2 tool calls, brief"), "{rows:#?}");
            assert!(rows.iter().any(|r| r.contains("denied Bash")), "{rows:#?}");
            if width == 160 {
                assert!(rows[title].find("Tool calls").unwrap() > 100, "{rows:#?}");
            } else {
                assert!(
                    rows[title].starts_with("Tool calls") && title < band,
                    "{rows:#?}"
                );
            }
            if let Some(dir) = std::env::var_os("OMNIX_MODS_PROOF") {
                use ratatui::Terminal;
                use ratatui::backend::TestBackend;
                let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                terminal.draw(|frame| app.render(frame)).unwrap();
                let buffer = terminal.backend().buffer().clone();
                let grid: Vec<Vec<Value>> = (0..30)
                    .map(|y| {
                        (0..width)
                            .map(|x| {
                                let c = &buffer[(x, y)];
                                json!([
                                    c.symbol(),
                                    format!("{:?}", c.fg),
                                    format!("{:?}", c.bg),
                                    format!("{:?}", c.modifier)
                                ])
                            })
                            .collect()
                    })
                    .collect();
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("mods-pane-band-{width}.json")),
                    serde_json::to_string(&grid).unwrap(),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn rendering_with_a_test_backend_does_not_panic_at_80_by_24() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::TextDelta {
            text: "hello there".into(),
        });
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
    }

    #[test]
    fn the_welcome_cell_shows_before_anything_streams_in() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let app = App::new("s1".into(), true, KeyCode::F(5));
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("omnix v"));
    }

    #[test]
    fn typing_a_slash_opens_the_popup_and_tab_completes_the_highlighted_command() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_key(key(KeyCode::Char('/')));
        assert!(app.slash_popup_visible());
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.slash_popup.selected, 1);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input.text(), "/route ");
        assert!(!app.slash_popup_visible());
    }

    #[test]
    fn esc_closes_the_slash_popup_by_clearing_the_input() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "/mod".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(app.slash_popup_visible());
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.input.text(), "");
        assert!(!app.slash_popup_visible());
    }

    #[test]
    fn ctrl_c_clears_a_non_empty_idle_buffer_before_it_quits() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_key(key(KeyCode::Char('x')));
        let command = app.on_key(key_with(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(command, None);
        assert_eq!(app.input.text(), "");
        let command = app.on_key(key_with(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(command, Some(Command::Quit));
    }

    #[test]
    fn ctrl_c_aborts_instead_of_clearing_while_a_turn_is_running() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::TextDelta { text: "hi".into() });
        app.on_key(key(KeyCode::Char('x')));
        let command = app.on_key(key_with(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(command, Some(Command::Abort));
    }

    #[test]
    fn model_slash_command_parses_into_a_list_models_command() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "/model".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, Some(Command::ListModels));
    }

    #[test]
    fn sessions_slash_command_parses_into_a_list_sessions_command() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "/sessions".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, Some(Command::ListSessions));
    }

    #[test]
    fn resume_slash_command_parses_into_a_resume_command_with_the_given_id() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "/resume r42".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, Some(Command::Resume("r42".to_string())));
    }

    #[test]
    fn a_replayed_fork_of_a_parked_session_shows_its_marker_and_settles_idle() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for (event, data) in [
            (
                "tool.call",
                r#"{"id":"c1","name":"apply_patch","input":{}}"#,
            ),
            (
                "approval.needed",
                r#"{"approval_id":"a","tool_call_id":"c1","name":"apply_patch","input":{}}"#,
            ),
            (
                "usage",
                r#"{"input":900,"output":100,"cache_read":0,"cache_write":0,"reasoning":0,"cost_usd":0.25}"#,
            ),
            (
                "fork",
                r#"{"source":"s0","at_item":4,"title":"Plan the release"}"#,
            ),
            (
                "tool.result",
                r#"{"id":"c1","is_error":true,"content":"Not run: the session was forked before this call finished.","forked":"not_run"}"#,
            ),
        ] {
            app.on_server_event(&ServerEvent::parse(event, data).unwrap());
        }
        assert!(
            !app.approval.is_open(),
            "the copied approval card is dropped"
        );
        assert_eq!(app.status.state, omnix::mascot::PetState::Idle);
        assert!(!app.status.is_running());
        assert_eq!(app.status.cost_usd, None, "the source paid for the copy");
        assert_eq!(app.status.tokens, None, "the source's tokens stay its own");
        let lines = app.transcript.visible_lines(true);
        assert!(
            lines.iter().any(|l| l == "Forked from Plan the release"),
            "{lines:?}"
        );

        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for c in "/fork".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let command = app.on_key(key(KeyCode::Enter));
        assert_eq!(command, Some(Command::Fork));
    }

    #[test]
    fn a_replayed_fork_that_settles_a_background_child_stays_idle() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        for (event, data) in [
            (
                "fork",
                r#"{"source":"s0","at_item":6,"title":"Plan the release"}"#,
            ),
            (
                "tool.call",
                r#"{"id":"fork-c7","name":"agent_done","input":{"child_id":"c7"}}"#,
            ),
            (
                "tool.result",
                r#"{"id":"fork-c7","is_error":true,"content":"This background agent belongs to the source session: its result reaches that session, never this fork.","forked":"source"}"#,
            ),
        ] {
            app.on_server_event(&ServerEvent::parse(event, data).unwrap());
        }
        assert_eq!(app.status.state, omnix::mascot::PetState::Idle);
        assert!(!app.status.is_running());
        assert!(app.status.turn_started.is_none());
    }

    #[test]
    fn wrap_words_breaks_at_spaces_and_cuts_a_word_too_long() {
        assert_eq!(wrap_words("", 5), [""]);
        assert_eq!(wrap_words("ab cd ef", 5), ["ab cd", "ef"]);
        assert_eq!(wrap_words("abcdefgh x", 3), ["abc", "def", "gh", "x"]);
        assert_eq!(wrapped_rows("one two three", 6), 3);
        assert_eq!(wrap_words("a b", 0), ["a", "b"]);
        // Display width, not chars: each CJK
        // character takes two columns.
        assert_eq!(
            wrap_words("\u{4e2d}\u{6587}\u{5b57} ab", 4),
            ["\u{4e2d}\u{6587}", "\u{5b57}", "ab"]
        );
    }

    #[test]
    fn begin_resume_drops_the_old_sessions_transcript_and_status() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::TextDelta {
            text: "leftover from s1".into(),
        });
        app.on_server_event(&ServerEvent::Route {
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        });
        app.begin_resume("s2".to_string());
        assert!(app.transcript.visible_lines(true).is_empty());
        assert_eq!(app.status.session_id.as_deref(), Some("s2"));
        assert_eq!(app.status.provider, None);
        assert_eq!(app.last_route_line, None);
    }

    #[test]
    fn up_history_is_skipped_while_the_slash_popup_is_open() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_key(key(KeyCode::Char('h')));
        app.on_key(key(KeyCode::Enter));
        for c in "/".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Up));
        // Up moved the popup selection, not the input text.
        assert_eq!(app.input.text(), "/");
    }

    fn type_line(app: &mut App, text: &str) -> Option<Command> {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        // Esc closes the slash popup's selection only when it is open; the
        // typed text is what Enter submits.
        app.on_key(key(KeyCode::Enter))
    }

    fn checkpoint(app: &mut App, turn: &str, files: &str) {
        let data = format!(r#"{{"turn":"{turn}","files":{files}}}"#);
        app.on_server_event(&ServerEvent::parse("checkpoint.files", &data).unwrap());
    }

    /// `/new --worktree`, `/apply`, `/goal`,
    /// `/loop` and `/best-of` are server asks, never a turn's text; a
    /// malformed one shows its usage; a goal round, a loop run, a best of N
    /// and its compare table each draw as a line.
    #[test]
    fn this_tracks_commands_are_server_asks_and_their_items_draw_as_lines() {
        use crate::tui::goals::Ask;
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(
            type_line(&mut app, "/new --worktree"),
            Some(Command::Track(Ask::NewSession { worktree: true }))
        );
        assert_eq!(
            type_line(&mut app, "/apply squash"),
            Some(Command::Track(Ask::Apply {
                target: None,
                mode: Some("squash".into())
            }))
        );
        assert_eq!(
            type_line(&mut app, "/goal make it pass"),
            Some(Command::Track(Ask::SetGoal("make it pass".into())))
        );
        assert_eq!(
            type_line(&mut app, "/goal stop"),
            Some(Command::Track(Ask::StopGoal))
        );
        assert_eq!(type_line(&mut app, "/loop soon x"), None);
        assert!(
            app.last_message
                .as_deref()
                .unwrap()
                .starts_with("/loop <interval> <prompt>")
        );
        assert_eq!(
            type_line(&mut app, "/best-of 2"),
            Some(Command::Track(Ask::BestOf(Some(2))))
        );
        for (kind, data, says) in [
            (
                "user",
                r#"{"text":"next step","goal":true}"#,
                "Goal: next step",
            ),
            (
                "user",
                r#"{"text":"check","loop":true,"loop_id":"L"}"#,
                "Loop: check",
            ),
            (
                "best_of",
                r#"{"runs":[{"id":"a","model":"m"}],"text":"x"}"#,
                "Best of 1 running: m",
            ),
        ] {
            match ServerEvent::parse(kind, data) {
                Some(ServerEvent::Notice { text }) => assert_eq!(text, says),
                other => panic!("{kind}: {other:?}"),
            }
        }
        assert!(matches!(
            ServerEvent::parse("user", r#"{"text":"plain"}"#),
            Some(ServerEvent::User { .. })
        ));
        assert!(
            ServerEvent::parse("usage", r#"{"input":3,"output":1,"kind":"goal"}"#).is_none(),
            "a goal's judgement is not the turn's usage"
        );
    }

    /// `/compact` asks the server to compact; it never
    /// sends `/compact` to the model as a turn's text.
    #[test]
    fn slash_compact_asks_the_server_rather_than_sending_a_turn() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(type_line(&mut app, "/compact"), Some(Command::Compact));
    }

    /// `/undo` names the newest turn not undone whose `checkpoint.files`
    /// lists a file, asks first, and posts only once confirmed; `/redo`
    /// posts the newest undone turn.
    #[test]
    fn slash_undo_confirms_the_newest_turn_not_undone_then_redo_puts_it_back() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(type_line(&mut app, "/undo"), None);
        assert_eq!(app.last_message.as_deref(), Some("nothing to undo"));

        checkpoint(&mut app, "t1", r#"["a.rs"]"#);
        checkpoint(&mut app, "t2", r#"["b.rs","c.rs"]"#);
        checkpoint(&mut app, "t3", "[]");
        assert_eq!(type_line(&mut app, "/undo"), None);
        let confirm = app.undo_confirm.clone().unwrap();
        assert_eq!(confirm.turn, "t2");
        assert_eq!(confirm.files, ["b.rs", "c.rs"]);
        // Esc keeps the files; the next `/undo` asks again.
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert!(app.undo_confirm.is_none());
        type_line(&mut app, "/undo");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Command::Undo {
                turn: "t2".into(),
                redo: false
            })
        );

        let undone =
            ServerEvent::parse("undo", r#"{"turn":"t2","files":["b.rs","c.rs"]}"#).unwrap();
        app.on_server_event(&undone);
        assert_eq!(
            type_line(&mut app, "/redo"),
            Some(Command::Undo {
                turn: "t2".into(),
                redo: true
            })
        );
        type_line(&mut app, "/undo");
        assert_eq!(app.undo_confirm.as_ref().unwrap().turn, "t1");
    }

    /// `/fork <n>` forks at a message; `/fork` alone keeps the whole log.
    #[test]
    fn slash_fork_with_a_number_forks_before_that_message() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(type_line(&mut app, "/fork 2"), Some(Command::ForkAt(2)));
        assert_eq!(type_line(&mut app, "/fork"), Some(Command::Fork));
        assert_eq!(type_line(&mut app, "/fork 0"), None);
    }

    /// A `trust` proposal lists each hook by event, matcher, command and
    /// hash, offers trust or not, and answers through the decide route.
    #[test]
    fn a_trust_proposal_lists_its_hooks_and_answers_through_the_decide_route() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::parse(
            "approval.needed",
            r#"{"approval_id":"ap1","tool_call_id":"trust-1","name":"trust","kind":"trust","input":{"root":"C:/w/app","hooks_hash":"ff","hooks":[{"event":"PreToolUse","matcher":"Bash","type":"command","command":"lint.sh","hash":"0123456789abcdef0123"}]}}"#,
        ).unwrap());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Trust this project's hooks?"), "{screen}");
        assert!(
            screen.contains("PreToolUse [Bash] lint.sh 0123456789ab"),
            "{screen}"
        );
        assert!(!screen.contains("for the session"), "{screen}");
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Some(Command::Decide {
                tool_call_id: "trust-1".into(),
                allow: true,
                remember: false,
                session: None,
            })
        );
    }
}

#[cfg(test)]
mod sandbox_tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn type_line(app: &mut App, line: &str) -> Option<Command> {
        for c in line.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter))
    }

    fn screen(app: &App) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn slash_status_reads_the_row_and_draws_its_sandbox() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(type_line(&mut app, "/status"), Some(Command::Status));
        let row = json!({"id": "s1", "mode": "default", "sandbox": {"mode": "workspace-write", "enforcement": "partial", "reason": "writes only"}});
        let text = status_text(&row, Some("local/test-model"));
        assert!(
            text.contains("Sandbox: workspace-write (partial)\n  writes only"),
            "{text}"
        );
        assert!(!text.contains("CLI"));
        app.last_message = Some(text);
        assert!(screen(&app).contains("Sandbox: workspace-write (partial)"));
    }

    #[test]
    fn status_on_a_cli_route_says_the_cli_keeps_its_own_sandbox() {
        let row = json!({"id": "s1", "sandbox": {"mode": "read-only", "enforcement": "full", "reason": null}});
        let text = status_text(&row, Some("claude_code/sonnet"));
        assert!(text.contains("Sandbox: read-only (full)"), "{text}");
        assert!(
            text.contains("The claude_code CLI runs its own commands"),
            "{text}"
        );
    }

    #[test]
    fn slash_sandbox_with_a_mode_switches_and_unconfined_asks_first_with_no_selected() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(
            type_line(&mut app, "/sandbox read-only"),
            Some(Command::SetSandbox("read-only".into()))
        );
        assert_eq!(type_line(&mut app, "/sandbox unconfined"), None);
        assert_eq!(
            app.sandbox_picker,
            Some(SandboxPicker::ConfirmUnconfined { yes: false })
        );
        assert!(screen(&app).contains("no sandbox at all"));
        assert_eq!(app.on_key(key(KeyCode::Enter)), None, "No is the default");
        assert_eq!(app.sandbox_picker, None);
        type_line(&mut app, "/sandbox danger-full-access");
        app.on_key(key(KeyCode::Down));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Command::SetSandbox("unconfined".into()))
        );
        assert_eq!(type_line(&mut app, "/sandbox off"), None);
        assert!(app.last_message.as_deref().unwrap().contains("read-only"));
    }

    #[test]
    fn the_sandbox_picker_moves_and_picks_a_mode() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(type_line(&mut app, "/sandbox"), None);
        assert_eq!(
            app.sandbox_picker,
            Some(SandboxPicker::Choose { selected: 1 })
        );
        assert!(screen(&app).contains("workspace-write"));
        app.on_key(key(KeyCode::Up));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Command::SetSandbox("read-only".into()))
        );
        type_line(&mut app, "/sandbox");
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert_eq!(app.sandbox_picker, None);
    }

    #[test]
    fn an_escalation_approval_names_its_mode_and_reason_and_offers_only_yes_and_no() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_server_event(&ServerEvent::ApprovalNeeded {
            approval_id: "ap1".into(),
            tool_call_id: "t1".into(),
            name: "run_command".into(),
            input: json!({"command": ["npm", "install"], "sandbox": "unconfined", "justification": "needs the npm cache"}),
        });
        let shown = screen(&app);
        assert!(
            shown.contains("outside the sandbox, under unconfined"),
            "{shown}"
        );
        assert!(shown.contains("Why: needs the npm cache"), "{shown}");
        assert!(!shown.contains("for the session"), "{shown}");
        assert_eq!(app.on_key(key(KeyCode::Char('s'))), None);
        assert!(app.approval.is_open(), "no session choice");
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Some(Command::Decide {
                tool_call_id: "t1".into(),
                allow: true,
                remember: false,
                session: None,
            })
        );
    }
}

/// `/search`'s picker, the session commands, the usage
/// limit wait's notice and the status line's cache share.
#[cfg(test)]
mod sessions_tests {
    use super::*;
    use crate::tui::sessions::Side;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn type_line(app: &mut App, line: &str) -> Option<Command> {
        for c in line.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter))
    }

    fn screen(app: &App) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn the_session_commands_parse_into_their_routes() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        assert_eq!(
            type_line(&mut app, "/search cargo test"),
            Some(Command::Search("cargo test".into()))
        );
        assert_eq!(type_line(&mut app, "/search"), None);
        assert!(
            app.last_message
                .as_deref()
                .unwrap()
                .contains("/search <words>")
        );
        assert_eq!(
            type_line(&mut app, "/sessions archived"),
            Some(Command::ListArchived)
        );
        assert_eq!(
            type_line(&mut app, "/sessions"),
            Some(Command::ListSessions)
        );
        for verb in ["archive", "unarchive", "pin", "unpin"] {
            assert_eq!(
                type_line(&mut app, &format!("/{verb}")),
                Some(Command::SetFlag(verb.into()))
            );
        }
        assert_eq!(type_line(&mut app, "/usage"), Some(Command::Usage));
        assert_eq!(type_line(&mut app, "/continue"), Some(Command::Continue));
    }

    #[test]
    fn a_search_picker_takes_the_keys_and_enter_resumes_the_hit() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.open_search("nothing", Vec::new(), 0);
        assert!(app.search.is_none());
        assert!(
            app.last_message
                .as_deref()
                .unwrap()
                .contains("no session holds")
        );
        app.open_search(
            "deploy",
            vec![
                json!({"session": "a", "title": "One", "kind": "user", "snippet": "deploy one"}),
                json!({"session": "b", "title": "Two", "kind": "assistant", "snippet": "deploy two"}),
            ],
            0,
        );
        let shown = screen(&app);
        assert!(shown.contains("Search: deploy"), "{shown}");
        assert!(!shown.contains("not indexed"), "{shown}");
        assert!(shown.contains("Two \u{00b7} reply: deploy two"), "{shown}");
        assert!(!app.slash_popup_visible());
        assert_eq!(
            app.on_key(key(KeyCode::Char('x'))),
            None,
            "typing goes nowhere"
        );
        assert!(app.input.text().is_empty());
        assert_eq!(app.on_key(key(KeyCode::Down)), None);
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Command::Resume("b".into()))
        );
        assert!(app.search.is_none());
        app.open_search("deploy", vec![json!({"session": "a"})], 0);
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
        assert!(app.search.is_none(), "Esc closes without a Stop");
    }

    /// An answer whose `oldest_indexed` names sessions says
    /// their older items are not indexed, in the picker and with no hit.
    #[test]
    fn a_search_names_the_sessions_whose_older_items_are_not_indexed() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.open_search("deploy", vec![json!({"session": "a", "title": "One"})], 2);
        let shown = screen(&app);
        assert!(
            shown.contains("older items of 2 sessions are not indexed"),
            "{shown}"
        );
        app.on_key(key(KeyCode::Esc));
        app.open_search("nothing", Vec::new(), 1);
        let said = app.last_message.clone().unwrap();
        assert!(
            said.contains("older items of 1 session are not indexed"),
            "{said}"
        );
    }

    #[test]
    fn a_wait_shows_its_countdown_until_it_resumes_or_the_turn_ends() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        let until = chrono::Utc::now().timestamp() + 3 * 3600;
        app.on_side(&Side::Waiting { until });
        let shown = screen(&app);
        assert!(
            shown.contains("Waiting for the usage limit to reset at"),
            "{shown}"
        );
        assert!(
            shown.contains("(in 2h 59m)") || shown.contains("(in 3h 0m)"),
            "{shown}"
        );
        app.on_side(&Side::Resumed);
        assert!(!screen(&app).contains("Waiting for the usage limit"));
        app.on_side(&Side::Waiting { until });
        app.on_server_event(&ServerEvent::TurnDone {
            reason: Some("aborted".into()),
        });
        assert_eq!(app.waiting_until, None, "a Stop's end ends the wait");
    }

    #[test]
    fn the_status_line_reads_the_last_turns_cache_share() {
        let mut app = App::new("s1".into(), true, KeyCode::F(5));
        app.on_side(&Side::Cache(Some(72)));
        assert!(screen(&app).contains("cache 72% hit"));
        app.on_side(&Side::Cache(None));
        assert!(!screen(&app).contains("% hit"), "none with no cache read");
    }
}

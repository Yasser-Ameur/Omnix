//! Mods (`docs/omnix.md` 4.18): what the mods draw in the terminal.
//! The server sends each drawing as a `mod.ui` frame on `GET
//! /events?surface=terminal&columns=<n>`, a tree it already checked
//! against the terminal's elements and drew at this terminal's width; this
//! module keeps the frames and draws them with ratatui: panes docked right
//! of the transcript (inline above the prompt below 110 columns), the band
//! above the prompt, one status line per mod under it, the toast stack,
//! and the `/` palette's rows for mod commands. Buttons, inputs, selects
//! and the engine's own marks (a band's `[-]`, a pane's `[x]`) take the
//! keys while focused: Tab walks the ones on screen for this session, Esc
//! gives the keys back to the prompt (or closes a `closeOnEscape` pane),
//! and any key they do not use goes back to the prompt with the keys. A
//! press goes back as `POST /mods/{name}/ui/press|input|select|close`.
//!
//! A tree draws once per node and width. A row offers each child the width
//! the tree alone says it needs (`natural`, no drawing), squeezes them in
//! proportion when they need more than the row has, and draws each child
//! once at its share; one `draw` keeps every node's lines by node and width
//! (`MEMO`), so nested rows cost what the nodes do, never twice per level.
//! What Tab walks (`cycle`) is worked out once per frame, session and
//! screen (`cycle_cache`), its controls' rows read against one plain draw.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Value, json};

/// The columns from which a pane docks beside the transcript.
pub const DOCK_COLUMNS: u16 = 110;
/// The rows the band above the prompt takes at most.
pub const BAND_ROWS: usize = 6;
/// The toasts held at once.
const TOASTS: usize = 50;

/// One drawing a mod sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Drawing {
    pub mod_name: String,
    pub request: String,
    pub session: Option<String>,
    pub props: Value,
    pub tree: Value,
}

impl Drawing {
    fn title(&self) -> String {
        self.props["title"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| self.request.clone())
    }

    fn flag(&self, key: &str) -> bool {
        self.props[key] == true
    }
}

/// A toast, how long it shows, and when it first showed (a toast waits
/// unshown behind a `holdToasts` pane).
#[derive(Debug, Clone)]
pub struct Toast {
    pub mod_name: String,
    pub text: String,
    pub showing: Duration,
    pub since: Cell<Option<Instant>>,
}

/// Something on screen that takes the keys.
#[derive(Debug, Clone, PartialEq)]
pub struct Focusable {
    pub mod_name: String,
    pub request: String,
    pub handle: u64,
    pub kind: FocusKind,
    pub hotkey: Option<char>,
    /// An input's `onInput` handle, the one a `change` goes to (`handle`
    /// is its `onSubmit` when it has one).
    pub on_input: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FocusKind {
    Button,
    Input,
    Select(Vec<(String, String)>),
    /// A pane's close mark `[x]`.
    Close,
    /// The band's collapse mark `[-]` (`[+]` collapsed).
    Collapse,
}

/// What a focused element's key asks the server to do.
#[derive(Debug, Clone, PartialEq)]
pub struct ModEvent {
    pub mod_name: String,
    pub kind: &'static str,
    pub body: Value,
}

/// A key while the mods have the keys.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyAnswer {
    /// Something to post.
    Event(ModEvent),
    /// Used here; nothing to post.
    Kept,
    /// Not the mods': the keys go back to the prompt, which takes it.
    Pass,
}

/// Where the mods sit on the screen the last frame drew: the terminal's
/// width, and the rows an inline pane had (`None` while panes dock).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct View {
    pub width: u16,
    pub inline_rows: Option<usize>,
    pub dock_width: u16,
}

/// Whether `a` and `b` are the same thing on screen (a select's options
/// may change under it).
fn same(a: &Focusable, b: &Focusable) -> bool {
    a.mod_name == b.mod_name
        && a.request == b.request
        && a.handle == b.handle
        && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
}

/// What `cycle` was last worked out for: the frames seen, the session and
/// the screen.
type CycleKey = (u64, Option<String>, View);

/// The mods' state in the terminal client.
#[derive(Debug, Default)]
pub struct Mods {
    /// Panes by mod and id, in the order they sort.
    pub panes: BTreeMap<(String, String), Drawing>,
    /// The band above the prompt and the prompt hint, by session.
    pub bands: HashMap<String, Drawing>,
    pub hints: HashMap<String, Drawing>,
    /// Bands the person collapsed with `[-]`, by session.
    pub collapsed: HashSet<String>,
    /// A tool call's drawing, by site (`ToolUse`, `ToolResult`) and
    /// request id.
    pub sites: HashMap<(String, String), Drawing>,
    /// One status line per mod and session (`None`: every session's).
    pub statuses: BTreeMap<(String, Option<String>), String>,
    pub toasts: VecDeque<Toast>,
    /// `GET /mods`' rows as the last `mod.list` sent them.
    pub list: Vec<Value>,
    /// This client's id on the server (`mod.client`), for a resize.
    pub client: Option<u64>,
    /// The element that has the keys, by what it is (its mod, request,
    /// handle and kind), so a frame that moves it keeps it focused.
    pub focus: Option<Focusable>,
    /// The session on screen: the one every method reads (the app tells
    /// it with each call that names one).
    pub session: RefCell<Option<String>>,
    /// Bumped by every frame and collapse: what `cycle` is cached against.
    pub generation: u64,
    cycle_cache: RefCell<Option<(CycleKey, Vec<Focusable>)>>,
    /// An input's edit waiting to be posted as a `change` (100 ms after
    /// the last key).
    pending_change: Option<(ModEvent, std::time::Instant)>,
    /// Events due at once, in order (a submit after the change it ends).
    ready: VecDeque<ModEvent>,
    /// A focused input's text, and a focused select's choice.
    pub typed: String,
    pub choice: usize,
    /// A row a `mod.log` frame asks the transcript to show, with the
    /// session it names (none for a timer's).
    pub logged: Vec<(Option<String>, String)>,
    /// A pane that just opened with `focus`, waiting for the keys.
    pub wants_focus: Option<(String, String)>,
    /// The screen as the last frame drew it.
    pub view: Cell<View>,
}

impl Mods {
    /// The session on screen is `session`.
    pub fn use_session(&self, session: Option<&str>) {
        let now = session.map(str::to_string);
        if *self.session.borrow() != now {
            *self.session.borrow_mut() = now;
        }
    }

    fn current(&self) -> Option<String> {
        self.session.borrow().clone()
    }

    /// Takes one `mod.*` frame.
    pub fn on_frame(&mut self, event: &str, data: &Value) {
        self.generation += 1;
        match event {
            "mod.client" => self.client = data["id"].as_u64(),
            // A snapshot follows: what it does not carry is gone (closed
            // while this client lagged or was away).
            "mod.reset" => {
                self.panes.clear();
                self.bands.clear();
                self.hints.clear();
                self.sites.clear();
                self.statuses.clear();
                self.focus = None;
            }
            "mod.list" => {
                self.list = data["mods"].as_array().cloned().unwrap_or_default();
            }
            "mod.status" => {
                let name = data["mod"].as_str().unwrap_or_default().to_string();
                let session = data["session"].as_str().map(str::to_string);
                match data["text"].as_str() {
                    Some(text) => {
                        self.statuses
                            .insert((name, session), text.chars().take(2000).collect());
                    }
                    None => self.statuses.retain(|(m, _), _| *m != name),
                }
            }
            "mod.toast" => {
                let ms = data["timeoutMs"].as_u64().unwrap_or(4000);
                self.toasts.push_front(Toast {
                    mod_name: data["mod"].as_str().unwrap_or_default().to_string(),
                    text: data["text"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(2000)
                        .collect(),
                    showing: Duration::from_millis(ms),
                    since: Cell::new(None),
                });
                self.toasts.truncate(TOASTS);
            }
            "mod.log" => {
                if data["to"] != "debug" {
                    let name = data["mod"].as_str().unwrap_or_default();
                    let text: String = data["text"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(2000)
                        .collect();
                    let session = data["session"].as_str().map(str::to_string);
                    self.logged.push((session, format!("{name}: {text}")));
                }
            }
            "mod.ui" => self.on_ui(data),
            _ => {}
        }
    }

    fn on_ui(&mut self, data: &Value) {
        let request = data["requestId"].as_str().unwrap_or_default().to_string();
        let drawing = Drawing {
            mod_name: data["mod"].as_str().unwrap_or_default().to_string(),
            request: request.clone(),
            session: data["session"].as_str().map(str::to_string),
            props: data["props"].clone(),
            tree: data["tree"].clone(),
        };
        let gone = data["closed"] == true || !drawing.tree.is_object();
        match data["component"].as_str().unwrap_or_default() {
            "Pane" => {
                let key = (drawing.mod_name.clone(), request);
                if gone {
                    self.panes.remove(&key);
                } else {
                    if !self.panes.contains_key(&key) && drawing.flag("focus") {
                        self.wants_focus = Some(key.clone());
                    }
                    self.panes.insert(key, drawing);
                }
            }
            "AbovePrompt" => put(&mut self.bands, request, drawing, gone),
            "PromptHint" => put(&mut self.hints, request, drawing, gone),
            site => {
                let key = (site.to_string(), request);
                if gone {
                    self.sites.remove(&key);
                } else {
                    self.sites.insert(key, drawing);
                }
            }
        }
        // A focused element that went away gives the keys back: the same
        // list Tab walks, for the session on screen.
        let session = self.current();
        if self.focus.is_some() && self.focused(session.as_deref()).is_none() {
            self.focus = None;
        }
    }

    /// The toasts showing now, newest first: none while a `holdToasts`
    /// pane is open (they wait, their time not running).
    pub fn live_toasts(&self) -> Vec<String> {
        if self.panes.values().any(|p| p.flag("holdToasts")) {
            return Vec::new();
        }
        let now = Instant::now();
        self.toasts
            .iter()
            .filter(|t| {
                let since = t.since.get().unwrap_or_else(|| {
                    t.since.set(Some(now));
                    now
                });
                since + t.showing > now
            })
            .map(|t| format!("{}: {}", t.mod_name, t.text))
            .collect()
    }

    /// The commands the mods registered: `(name, description)`, each
    /// described with its mod's name.
    pub fn commands(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for row in &self.list {
            let name = row["name"].as_str().unwrap_or_default();
            for c in row["commands"].as_array().into_iter().flatten() {
                if let Some(command) = c["name"].as_str() {
                    let desc = c["description"].as_str().unwrap_or_default();
                    out.push((command.to_string(), format!("{desc} ({name})")));
                }
            }
        }
        out
    }

    /// Whether a mod registered `/name`.
    pub fn has_command(&self, name: &str) -> bool {
        self.commands().iter().any(|(c, _)| c == name)
    }

    /// `/mods`: one line per mod; a failed one starts with
    /// `FAILED_MARK` (drawn in red) and says why once.
    pub fn list_text(&self) -> String {
        if self.list.is_empty() {
            return "No mods are loaded".to_string();
        }
        let mut lines = vec!["Mods:".to_string()];
        for row in &self.list {
            let name = row["name"].as_str().unwrap_or_default();
            let head = format!(
                "{name} {}  {}",
                row["version"].as_str().unwrap_or(""),
                row["scope"].as_str().unwrap_or_default(),
            );
            let line = match row["error"].as_str() {
                Some(error) => {
                    let why = error
                        .strip_prefix(&format!("{name}: "))
                        .unwrap_or(error)
                        .trim_start_matches("did not load: ");
                    format!("{FAILED_MARK}{head}  failed to load: {why}")
                }
                None if row["enabled"] == false => format!("  {head}  disabled"),
                None if row["loaded"] == true => format!("  {head}  loaded"),
                None => format!("  {head}  not loaded"),
            };
            lines.push(line);
        }
        lines.join("\n")
    }

    /// What Tab walks for `session`: the band's controls and its mark, then
    /// each pane's controls and its close mark, only those on screen as the
    /// last frame drew them.
    pub fn cycle(&self, session: Option<&str>) -> Vec<Focusable> {
        self.use_session(session);
        let key = (
            self.generation,
            session.map(str::to_string),
            self.view.get(),
        );
        if let Some((at, list)) = &*self.cycle_cache.borrow()
            && *at == key
        {
            return list.clone();
        }
        let list = self.work_out_cycle(session);
        *self.cycle_cache.borrow_mut() = Some((key, list.clone()));
        list
    }

    fn work_out_cycle(&self, session: Option<&str>) -> Vec<Focusable> {
        let view = self.view.get();
        let mut out = Vec::new();
        if let Some(d) = session.and_then(|s| self.bands.get(s)) {
            let mut list = Vec::new();
            if !self.collapsed.contains(session.unwrap_or_default()) {
                collect(&d.tree, d, &mut list);
                let width = band_width(view.width.max(20));
                let lines = draw(&d.tree, width, None, self);
                if lines.len() > BAND_ROWS {
                    let rows = rows_of(&d.tree, width, &list, self);
                    list.retain(|f| rows.get(&f.handle).is_some_and(|r| *r < BAND_ROWS - 1));
                }
            }
            out.extend(list);
            out.push(mark(d, FocusKind::Collapse));
        }
        let inline = view.inline_rows;
        let width = if inline.is_some() {
            view.width
        } else {
            view.dock_width.saturating_sub(2)
        }
        .max(20);
        let mut row = 0;
        for d in self.panes.values() {
            // The title row, with the close mark.
            let mut list = Vec::new();
            if inline.is_none_or(|rows| row < rows) {
                list.push(mark(d, FocusKind::Close));
            }
            let mut inner = Vec::new();
            collect(&d.tree, d, &mut inner);
            let height = draw(&d.tree, width, None, self).len();
            if let Some(rows) = inline
                && row + 1 + height >= rows.saturating_sub(1)
            {
                let at = rows_of(&d.tree, width, &inner, self);
                inner.retain(|f| {
                    at.get(&f.handle)
                        .is_some_and(|r| row + 1 + r < rows.saturating_sub(1))
                });
            }
            row += 2 + height;
            // Controls first, the close mark last.
            inner.append(&mut list);
            out.extend(inner);
        }
        out
    }

    /// Tab: the keys go to the next element on screen (the first when none
    /// had them).
    pub fn tab(&mut self, session: Option<&str>) -> bool {
        self.step(session, 1)
    }

    fn step(&mut self, session: Option<&str>, by: isize) -> bool {
        let list = self.cycle(session);
        let n = list.len();
        if n == 0 {
            self.focus = None;
            return false;
        }
        let at = self
            .focus
            .as_ref()
            .and_then(|f| list.iter().position(|one| same(one, f)));
        let next = match at {
            Some(i) => (i as isize + by).rem_euclid(n as isize) as usize,
            None => 0,
        };
        self.focus = Some(list[next].clone());
        self.typed.clear();
        self.choice = 0;
        true
    }

    /// Gives the keys to the first control of pane `key` (a pane opened
    /// with `focus`); `false` when it has none on screen.
    pub fn focus_pane(&mut self, session: Option<&str>, key: &(String, String)) -> bool {
        let first = self
            .cycle(session)
            .into_iter()
            .find(|f| f.mod_name == key.0 && f.request == key.1);
        let found = first.is_some();
        if found {
            self.focus = first;
            self.typed.clear();
            self.choice = 0;
        }
        found
    }

    /// The focused element.
    pub fn focused(&self, session: Option<&str>) -> Option<Focusable> {
        let focus = self.focus.as_ref()?;
        self.cycle(session).into_iter().find(|f| same(f, focus))
    }

    /// An input's edit, once 100 ms passed with no other: its `change`.
    pub fn due_change(&mut self) -> Option<ModEvent> {
        if let Some(next) = self.ready.pop_front() {
            return Some(next);
        }
        let due = self
            .pending_change
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(100));
        if due {
            self.pending_change.take().map(|(e, _)| e)
        } else {
            None
        }
    }

    /// A key while the mods have the keys. One the focused element does not
    /// use hands the keys back and goes to the prompt (`Pass`); Esc hands
    /// them back, or closes a `closeOnEscape` pane.
    pub fn key(&mut self, session: Option<&str>, key: crossterm::event::KeyCode) -> KeyAnswer {
        use crossterm::event::KeyCode;
        let Some(focused) = self.focused(session) else {
            self.focus = None;
            return KeyAnswer::Pass;
        };
        let body = |extra: Value| {
            let mut b = json!({"requestId": focused.request, "element": focused.handle, "surface": "terminal"});
            if let (Some(b), Some(extra)) = (b.as_object_mut(), extra.as_object()) {
                b.extend(extra.clone());
            }
            b
        };
        let event = |kind: &'static str, body: Value| {
            KeyAnswer::Event(ModEvent {
                mod_name: focused.mod_name.clone(),
                kind,
                body,
            })
        };
        let pane = self
            .panes
            .get(&(focused.mod_name.clone(), focused.request.clone()))
            .filter(|_| focused.kind != FocusKind::Collapse);
        match (key, &focused.kind) {
            (KeyCode::Esc, _) => {
                self.focus = None;
                match pane.filter(|p| p.flag("closeOnEscape")) {
                    Some(p) => event("close", json!({"id": p.request})),
                    None => KeyAnswer::Kept,
                }
            }
            (KeyCode::BackTab, _) => {
                self.step(session, -1);
                KeyAnswer::Kept
            }
            (KeyCode::Enter, FocusKind::Close) => {
                self.focus = None;
                event("close", json!({"id": focused.request}))
            }
            (KeyCode::Enter, FocusKind::Collapse) => {
                let id = focused.request.clone();
                if !self.collapsed.remove(&id) {
                    self.collapsed.insert(id.clone());
                }
                self.generation += 1;
                // The mark keeps the keys.
                self.focus = self
                    .cycle(session)
                    .into_iter()
                    .find(|f| f.kind == FocusKind::Collapse && f.request == id);
                KeyAnswer::Kept
            }
            (KeyCode::Enter, FocusKind::Button) => event("press", body(json!({}))),
            (KeyCode::Enter, FocusKind::Input) => {
                // A submit runs only an `onSubmit` (the focus handle when
                // the input has one); an input with `onInput` alone hears
                // just the change still waiting.
                let has_submit = focused.on_input != Some(focused.handle);
                let submit = has_submit.then(|| ModEvent {
                    mod_name: focused.mod_name.clone(),
                    kind: "input",
                    body: body(json!({"value": self.typed, "kind": "submit"})),
                });
                // A change still waiting goes first, the submit right after.
                match (self.pending_change.take(), submit) {
                    (Some((change, _)), submit) => {
                        self.ready.extend(submit);
                        KeyAnswer::Event(change)
                    }
                    (None, Some(submit)) => KeyAnswer::Event(submit),
                    (None, None) => KeyAnswer::Kept,
                }
            }
            (KeyCode::Char(_) | KeyCode::Backspace, FocusKind::Input) => {
                match key {
                    KeyCode::Char(c) => self.typed.push(c),
                    _ => {
                        self.typed.pop();
                    }
                }
                // Each edit is a `change`, the last one posted 100 ms
                // after the typing stops (`due_change`).
                // Only to an `onInput`: a submit handler hears Enter alone.
                if let Some(on_input) = focused.on_input {
                    let change = ModEvent {
                        mod_name: focused.mod_name.clone(),
                        kind: "input",
                        body: json!({"requestId": focused.request, "element": on_input,
                                     "surface": "terminal", "value": self.typed, "kind": "change"}),
                    };
                    self.pending_change = Some((change, std::time::Instant::now()));
                }
                KeyAnswer::Kept
            }
            (KeyCode::Left | KeyCode::Up, FocusKind::Select(options)) if !options.is_empty() => {
                self.choice = (self.choice + options.len() - 1) % options.len();
                KeyAnswer::Kept
            }
            (KeyCode::Right | KeyCode::Down, FocusKind::Select(options)) if !options.is_empty() => {
                self.choice = (self.choice + 1) % options.len();
                KeyAnswer::Kept
            }
            (KeyCode::Enter, FocusKind::Select(options)) => match options.get(self.choice) {
                Some((value, _)) => event("select", body(json!({"value": value}))),
                None => KeyAnswer::Kept,
            },
            // Arrows walk the buttons and marks, as Tab does.
            (KeyCode::Left | KeyCode::Up, _) => {
                self.step(session, -1);
                KeyAnswer::Kept
            }
            (KeyCode::Right | KeyCode::Down, _) => {
                self.step(session, 1);
                KeyAnswer::Kept
            }
            // A button's hotkey presses it while the mods have the keys.
            (KeyCode::Char(c), _) => {
                let hit = self
                    .cycle(session)
                    .into_iter()
                    .find(|f| f.kind == FocusKind::Button && f.hotkey == Some(c));
                match hit {
                    Some(hit) => KeyAnswer::Event(ModEvent {
                        mod_name: hit.mod_name.clone(),
                        kind: "press",
                        body: json!({"requestId": hit.request, "element": hit.handle, "surface": "terminal"}),
                    }),
                    None => {
                        self.focus = None;
                        KeyAnswer::Pass
                    }
                }
            }
            _ => {
                self.focus = None;
                KeyAnswer::Pass
            }
        }
    }

    /// The band above the prompt for `session`, at most `BAND_ROWS` rows,
    /// its `[-]` mark on the first row (`[+] <mod>` collapsed).
    pub fn band_lines(&self, session: &str, width: u16) -> Vec<Line<'static>> {
        self.use_session(Some(session));
        let Some(d) = self.bands.get(session) else {
            return Vec::new();
        };
        let focused = self.focused(Some(session));
        let mark_style = |kind: FocusKind| {
            let on = focused
                .as_ref()
                .is_some_and(|f| f.kind == kind && f.request == d.request);
            if on {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default().fg(Color::DarkGray)
            }
        };
        if self.collapsed.contains(session) {
            return vec![Line::from(vec![
                Span::styled("[+]", mark_style(FocusKind::Collapse)),
                Span::styled(
                    format!(" {}", d.mod_name),
                    Style::default().fg(Color::DarkGray),
                ),
            ])];
        }
        let handle = focused.as_ref().map(|f| f.handle).filter(|_| {
            focused
                .as_ref()
                .is_some_and(|f| !matches!(f.kind, FocusKind::Close | FocusKind::Collapse))
        });
        let mut lines = draw(&d.tree, band_width(width), handle, self);
        if lines.len() > BAND_ROWS {
            let more = lines.len() - BAND_ROWS + 1;
            lines.truncate(BAND_ROWS - 1);
            lines.push(Line::styled(
                format!("{more} more"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if let Some(first) = lines.first_mut() {
            let w = line_width(first);
            let pad = (width as usize).saturating_sub(w + 3);
            first.spans.push(Span::raw(" ".repeat(pad)));
            first
                .spans
                .push(Span::styled("[-]", mark_style(FocusKind::Collapse)));
        }
        lines
    }

    /// One status line per mod: those of `session` and every session's.
    pub fn status_lines(&self, session: &str) -> Vec<Line<'static>> {
        self.statuses
            .iter()
            .filter(|((_, s), _)| s.as_deref().is_none_or(|s| s == session))
            .map(|((name, _), text)| {
                Line::styled(
                    format!("{name}: {text}"),
                    Style::default().fg(Color::DarkGray),
                )
            })
            .collect()
    }

    /// The panes as one column of lines `width` wide: each pane's title
    /// with its close mark `[x]`, then its body.
    pub fn pane_lines(&self, session: &str, width: u16) -> Vec<Line<'static>> {
        self.use_session(Some(session));
        let focused = self.focused(Some(session));
        let mut out = Vec::new();
        for d in self.panes.values() {
            let on = |kind: FocusKind| {
                focused.as_ref().is_some_and(|f| {
                    f.kind == kind && f.mod_name == d.mod_name && f.request == d.request
                })
            };
            let title = d.title();
            let pad = (width as usize).saturating_sub(title.chars().count() + 3);
            out.push(Line::from(vec![
                Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(" ".repeat(pad)),
                Span::styled(
                    "[x]",
                    if on(FocusKind::Close) {
                        Style::default().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    },
                ),
            ]));
            let handle = focused
                .as_ref()
                .filter(|f| f.mod_name == d.mod_name && f.request == d.request)
                .filter(|f| !matches!(f.kind, FocusKind::Close | FocusKind::Collapse))
                .map(|f| f.handle);
            out.extend(draw(&d.tree, width, handle, self));
            out.push(Line::default());
        }
        out
    }

    /// The rows an inline pane asked for (`rows`), the largest.
    pub fn inline_rows_asked(&self) -> Option<usize> {
        self.panes
            .values()
            .filter_map(|d| d.props["rows"].as_u64())
            .max()
            .map(|r| r as usize)
    }

    /// The docked width a pane asked for (`columns`), the largest.
    pub fn dock_columns_asked(&self) -> Option<u16> {
        self.panes
            .values()
            .filter_map(|d| d.props["columns"].as_u64())
            .max()
            .map(|c| c.min(u16::MAX as u64) as u16)
    }

    /// A tool row's drawing (`ToolUse` or `ToolResult`), when a mod sent
    /// one for it.
    pub fn site_lines(&self, site: &str, request: &str, width: u16) -> Option<Vec<Line<'static>>> {
        self.sites
            .get(&(site.to_string(), request.to_string()))
            .map(|d| draw(&d.tree, width, None, self))
    }

    /// The hint under the prompt for `session`, one line.
    pub fn hint_line(&self, session: &str, width: u16) -> Option<Line<'static>> {
        self.hints
            .get(session)
            .and_then(|d| draw(&d.tree, width, None, self).into_iter().next())
    }
}

/// Starts a failed row of `/mods`; the transcript draws such a row in red.
pub const FAILED_MARK: &str = "\u{2717} ";

/// The terminal's docked pane width at `columns`: a pane's own request
/// (20 at least, half the terminal at most), else a third and 40 at least.
/// The server's twin is `omnix::mods::ui::dock_columns`, which tells a mod
/// the `bodyColumns` this draws.
pub fn dock_width(columns: u16, asked: Option<u16>) -> u16 {
    match asked {
        Some(want) => want.clamp(20, (columns / 2).max(20)),
        None => (columns / 3).max(40),
    }
}

fn mark(d: &Drawing, kind: FocusKind) -> Focusable {
    Focusable {
        mod_name: d.mod_name.clone(),
        request: d.request.clone(),
        handle: 0,
        kind,
        hotkey: None,
        on_input: None,
    }
}

/// The band's body width on a terminal `width` wide (its mark takes the
/// rest).
fn band_width(width: u16) -> u16 {
    width.saturating_sub(4).max(4)
}
/// The row of each of `controls` in `tree` drawn `width` wide: one draw
/// that marks each control's span with its index (`TAGS`), then read back.
fn rows_of(tree: &Value, width: u16, controls: &[Focusable], mods: &Mods) -> HashMap<u64, usize> {
    let index: HashMap<u64, u32> = controls
        .iter()
        .enumerate()
        .map(|(i, f)| (f.handle, i as u32))
        .collect();
    TAGS.with(|t| *t.borrow_mut() = Some(index));
    let lines = draw(tree, width, None, mods);
    TAGS.with(|t| *t.borrow_mut() = None);
    let mut out = HashMap::new();
    for (row, line) in lines.iter().enumerate() {
        for span in &line.spans {
            if let Some(Color::Rgb(r, g, b)) = span.style.underline_color {
                let i = ((r as usize) << 16) | ((g as usize) << 8) | b as usize;
                if let Some(f) = controls.get(i) {
                    out.entry(f.handle).or_insert(row);
                }
            }
        }
    }
    out
}

thread_local! {
    /// While `rows_of` draws: each control's index by handle, put on its
    /// span as an underline colour no other draw sets.
    static TAGS: RefCell<Option<HashMap<u64, u32>>> = const { RefCell::new(None) };
}

/// `style` marked for `rows_of` when a draw is tagging `handle`.
fn tagged(style: Style, handle: Option<u64>) -> Style {
    let Some(handle) = handle else {
        return style;
    };
    TAGS.with(|t| match t.borrow().as_ref().and_then(|m| m.get(&handle)) {
        Some(i) => style.underline_color(Color::Rgb((i >> 16) as u8, (i >> 8) as u8, *i as u8)),
        None => style,
    })
}

fn put(map: &mut HashMap<String, Drawing>, key: String, drawing: Drawing, gone: bool) {
    if gone {
        map.remove(&key);
    } else {
        map.insert(key, drawing);
    }
}

fn collect(node: &Value, d: &Drawing, out: &mut Vec<Focusable>) {
    let props = &node["props"];
    let handler = |key: &str| props[key]["handle"].as_u64();
    let kind = node["type"].as_str().unwrap_or_default();
    if props["display"] == "none" {
        return;
    }
    let found = match kind {
        "Button" => handler("onPress").map(|h| (h, FocusKind::Button)),
        "Input" => handler("onSubmit")
            .or_else(|| handler("onInput"))
            .map(|h| (h, FocusKind::Input)),
        "Select" => handler("onSelect").map(|h| {
            let options = props["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| {
                    (
                        o["value"].as_str().unwrap_or_default().to_string(),
                        o["label"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            (h, FocusKind::Select(options))
        }),
        _ => None,
    };
    if let Some((handle, kind)) = found {
        out.push(Focusable {
            mod_name: d.mod_name.clone(),
            request: d.request.clone(),
            handle,
            kind,
            hotkey: props["hotkey"].as_str().and_then(|h| h.chars().next()),
            on_input: handler("onInput"),
        });
    }
    let mut children: Vec<&Value> = node["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c.is_object())
        .collect();
    if reversed(props) {
        children.reverse();
    }
    for child in children {
        collect(child, d, out);
    }
}

/// Whether a Box lays its children out in reverse.
fn reversed(props: &Value) -> bool {
    props["flexDirection"]
        .as_str()
        .is_some_and(|d| d.ends_with("-reverse"))
}

/// A theme colour or a named or `#rrggbb` one, as the terminal's palette
/// maps it (DESIGN.md's terminal mapping).
fn colour(name: &str) -> Option<Color> {
    Some(match name {
        "success" | "green" | "diffAdded" | "diffAddedWord" => Color::Green,
        "error" | "red" | "diffRemoved" | "diffRemovedWord" => Color::Red,
        "warning" | "yellow" => Color::Yellow,
        "inactive" | "subtle" | "gray" | "grey" | "promptBorder" => Color::DarkGray,
        "suggestion" | "blue" | "ide" => Color::Blue,
        "claude" | "permission" => Color::LightRed,
        "planMode" | "cyan" => Color::Cyan,
        "autoAccept" | "magenta" | "merged" => Color::Magenta,
        "remember" | "bashBorder" => Color::LightMagenta,
        "white" => Color::White,
        "black" | "inverseText" => Color::Black,
        "text" => Color::Reset,
        hex if hex.starts_with('#') && hex.len() == 7 => {
            let n = u32::from_str_radix(&hex[1..], 16).ok()?;
            Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)
        }
        _ => return None,
    })
}

/// `props`' text style on top of `base`.
fn styled(base: Style, props: &Value) -> Style {
    let mut s = base;
    if let Some(c) = props["color"].as_str().and_then(colour) {
        s = s.fg(c);
    }
    if let Some(c) = props["backgroundColor"].as_str().and_then(colour) {
        s = s.bg(c);
    }
    for (key, m) in [
        ("bold", Modifier::BOLD),
        ("italic", Modifier::ITALIC),
        ("underline", Modifier::UNDERLINED),
        ("strikethrough", Modifier::CROSSED_OUT),
    ] {
        if props[key] == true {
            s = s.add_modifier(m);
        }
    }
    if props["dimColor"] == true {
        s = s.fg(Color::DarkGray);
    }
    s
}

/// The text of a node's string children.
fn text_of(node: &Value) -> String {
    node["children"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| match c {
            Value::String(s) => s.clone(),
            other => text_of(other),
        })
        .collect()
}

/// A tree as lines `width` columns wide; `focused` is the handle that has
/// the keys.
pub fn draw(tree: &Value, width: u16, focused: Option<u64>, mods: &Mods) -> Vec<Line<'static>> {
    MEMO.with(|m| m.borrow_mut().clear());
    let out = lines(tree, width.max(4) as usize, focused, mods, Style::default());
    MEMO.with(|m| m.borrow_mut().clear());
    out
}

thread_local! {
    /// One draw's lines by node and width: a node drawn again at a width
    /// it was drawn at costs nothing, so nested rows stay linear.
    static MEMO: RefCell<HashMap<(usize, usize), Vec<Line<'static>>>> = RefCell::new(HashMap::new());
}

fn lines(
    node: &Value,
    width: usize,
    focused: Option<u64>,
    mods: &Mods,
    base: Style,
) -> Vec<Line<'static>> {
    let key = (node as *const Value as usize, width);
    if let Some(done) = MEMO.with(|m| m.borrow().get(&key).cloned()) {
        return done;
    }
    let out = element_lines(node, width, focused, mods, base);
    MEMO.with(|m| m.borrow_mut().insert(key, out.clone()));
    out
}

fn element_lines(
    node: &Value,
    width: usize,
    focused: Option<u64>,
    mods: &Mods,
    base: Style,
) -> Vec<Line<'static>> {
    let props = &node["props"];
    let kind = node["type"].as_str().unwrap_or_default();
    let focus_of = |key: &str| focused.is_some() && props[key]["handle"].as_u64() == focused;
    match kind {
        "Text" => wrap(spans(node, styled(base, props)), width),
        "Button" => {
            let label = props["label"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text_of(node));
            let mut style = styled(base, props);
            if props["variant"] == "primary" {
                style = style.add_modifier(Modifier::BOLD);
            }
            if focus_of("onPress") {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let hotkey = props["hotkey"]
                .as_str()
                .map(|h| format!("{h} "))
                .unwrap_or_default();
            let style = tagged(style, props["onPress"]["handle"].as_u64());
            vec![Line::from(Span::styled(
                format!("[ {hotkey}{label} ]"),
                style,
            ))]
        }
        "Link" => {
            let label = props["label"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text_of(node));
            let href = props["href"].as_str().unwrap_or_default();
            let shown = if label.is_empty() {
                href.to_string()
            } else {
                label
            };
            wrap(
                vec![Span::styled(shown, base.add_modifier(Modifier::UNDERLINED))],
                width,
            )
        }
        "Code" => {
            let source = props["source"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text_of(node));
            source
                .lines()
                .map(|l| {
                    let style = if props["format"] == "diff" && l.starts_with('+') {
                        base.fg(Color::Green)
                    } else if props["format"] == "diff" && l.starts_with('-') {
                        base.fg(Color::Red)
                    } else {
                        base
                    };
                    Line::from(vec![
                        Span::styled("\u{2502} ", Style::default().fg(Color::DarkGray)),
                        Span::styled(l.to_string(), style),
                    ])
                })
                .collect()
        }
        "Markdown" => {
            let source = props["source"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text_of(node));
            super::markdown::render(&source, width as u16)
                .into_iter()
                .flat_map(|l| wrap(l.spans, width))
                .collect()
        }
        "Input" => {
            let mine = focus_of("onSubmit") || focus_of("onInput");
            let value = if mine {
                format!("{}\u{2588}", mods.typed)
            } else {
                props["value"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| props["placeholder"].as_str().map(str::to_string))
                    .unwrap_or_default()
            };
            let label = props["label"]
                .as_str()
                .map(|l| format!("{l}: "))
                .unwrap_or_default();
            let style = tagged(
                if mine {
                    base.add_modifier(Modifier::REVERSED)
                } else {
                    base
                },
                props["onSubmit"]["handle"]
                    .as_u64()
                    .or(props["onInput"]["handle"].as_u64()),
            );
            vec![Line::from(vec![
                Span::raw(label),
                Span::styled(format!("[{value}]"), style),
            ])]
        }
        "Select" => {
            let options: Vec<&str> = props["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["label"].as_str())
                .collect();
            let mine = focus_of("onSelect");
            let shown = if mine {
                options.get(mods.choice).copied().unwrap_or("")
            } else {
                props["value"]
                    .as_str()
                    .and_then(|v| {
                        props["options"]
                            .as_array()?
                            .iter()
                            .find(|o| o["value"] == v)
                            .and_then(|o| o["label"].as_str())
                    })
                    .or(options.first().copied())
                    .unwrap_or("")
            };
            let label = props["label"]
                .as_str()
                .map(|l| format!("{l}: "))
                .unwrap_or_default();
            let style = tagged(
                if mine {
                    base.add_modifier(Modifier::REVERSED)
                } else {
                    base
                },
                props["onSelect"]["handle"].as_u64(),
            );
            vec![Line::from(vec![
                Span::raw(label),
                Span::styled(format!("< {shown} >"), style),
            ])]
        }
        _ => boxed(node, width, focused, mods, base),
    }
}

/// A Text's spans: its strings in its style, a nested Text in its own.
fn spans(node: &Value, style: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for c in node["children"].as_array().into_iter().flatten() {
        match c {
            Value::String(s) => out.push(Span::styled(s.clone(), style)),
            Value::Object(_) => out.extend(spans(c, styled(style, &c["props"]))),
            _ => {}
        }
    }
    out
}

/// The columns `node` takes unwrapped: what a row offers it before any
/// squeeze. Worked out from the tree alone (no drawing), so a row of rows
/// costs one draw per child.
fn natural(node: &Value) -> usize {
    let props = &node["props"];
    let chars = |s: &str| s.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    let text = |n: &Value| chars(&text_of(n));
    match node["type"].as_str().unwrap_or_default() {
        "Text" | "Link" => props["label"].as_str().map_or_else(|| text(node), chars),
        "Button" => {
            let label = props["label"].as_str().map_or_else(|| text(node), chars);
            let hotkey = props["hotkey"]
                .as_str()
                .map_or(0, |h| h.chars().count() + 1);
            label + hotkey + 4
        }
        "Code" => props["source"].as_str().map_or_else(|| text(node), chars) + 2,
        "Markdown" => props["source"].as_str().map_or_else(|| text(node), chars) + 2,
        "Input" => {
            let label = props["label"].as_str().map_or(0, |l| l.chars().count() + 2);
            let value = props["value"]
                .as_str()
                .or(props["placeholder"].as_str())
                .map_or(0, chars);
            label + value + 3
        }
        "Select" => {
            let label = props["label"].as_str().map_or(0, |l| l.chars().count() + 2);
            let widest = props["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["label"].as_str())
                .map(chars)
                .max()
                .unwrap_or(0);
            label + widest + 4
        }
        _ => {
            if props["display"] == "none" {
                return 0;
            }
            let num = |k: &str| props[k].as_u64().map(|n| n as usize);
            let side =
                |one: &str, axis: &str, all: &str| num(one).or(num(axis)).or(num(all)).unwrap_or(0);
            let edges = side("paddingLeft", "paddingX", "padding")
                + side("paddingRight", "paddingX", "padding")
                + side("marginLeft", "marginX", "margin")
                + side("marginRight", "marginX", "margin")
                + if props["borderStyle"].is_string() {
                    2
                } else {
                    0
                };
            let kids: Vec<usize> = node["children"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| c.is_object())
                .map(natural)
                .collect();
            let column = props["flexDirection"]
                .as_str()
                .is_some_and(|d| d.starts_with("column"));
            let body = if column {
                kids.iter().copied().max().unwrap_or(0)
            } else {
                let gap = num("gap").unwrap_or(0);
                kids.iter().sum::<usize>() + gap * kids.len().saturating_sub(1)
            };
            body + edges
        }
    }
}

/// `spans` wrapped at `width` columns, at a space where one falls in the
/// row, else mid word; every span keeps its style.
fn wrap(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut cells: Vec<(char, Style)> = Vec::new();
    for s in &spans {
        cells.extend(s.content.chars().map(|c| (c, s.style)));
    }
    if cells.len() <= width {
        return vec![Line::from(spans)];
    }
    let mut rows: Vec<Vec<(char, Style)>> = Vec::new();
    let mut rest = &cells[..];
    while rest.len() > width {
        let cut = rest[..=width]
            .iter()
            .rposition(|(c, _)| *c == ' ')
            .filter(|at| *at > 0)
            .unwrap_or(width);
        rows.push(rest[..cut].to_vec());
        rest = &rest[cut..];
        while rest.first().is_some_and(|(c, _)| *c == ' ') {
            rest = &rest[1..];
        }
    }
    if !rest.is_empty() {
        rows.push(rest.to_vec());
    }
    rows.into_iter()
        .map(|row| {
            let mut out: Vec<Span<'static>> = Vec::new();
            for (c, style) in row {
                match out.last_mut() {
                    Some(last) if last.style == style => last.content.to_mut().push(c),
                    _ => out.push(Span::styled(c.to_string(), style)),
                }
            }
            Line::from(out)
        })
        .collect()
}

/// The width of a line in columns.
fn line_width(line: &Line) -> usize {
    line.spans.iter().map(|s| s.content.chars().count()).sum()
}

/// A Box: its children in a column or a row (`flexDirection`, a row by
/// default as Ink's), with its gap, padding, margin and border.
fn boxed(
    node: &Value,
    width: usize,
    focused: Option<u64>,
    mods: &Mods,
    base: Style,
) -> Vec<Line<'static>> {
    let props = &node["props"];
    if props["display"] == "none" {
        return Vec::new();
    }
    // A side's own value, else its axis', else the whole one.
    let num = |k: &str| props[k].as_u64().map(|n| n as usize);
    let side = |one: &str, axis: &str, all: &str| num(one).or(num(axis)).or(num(all)).unwrap_or(0);
    let (pad_l, pad_r) = (
        side("paddingLeft", "paddingX", "padding"),
        side("paddingRight", "paddingX", "padding"),
    );
    let (pad_t, pad_b) = (
        side("paddingTop", "paddingY", "padding"),
        side("paddingBottom", "paddingY", "padding"),
    );
    let (margin_l, margin_r, margin_t, margin_b) = (
        side("marginLeft", "marginX", "margin"),
        side("marginRight", "marginX", "margin"),
        side("marginTop", "marginY", "margin"),
        side("marginBottom", "marginY", "margin"),
    );
    let gap = num("gap").unwrap_or(0);
    let border = match props["borderStyle"].as_str() {
        Some("single") => Some([
            '\u{250c}', '\u{2500}', '\u{2510}', '\u{2502}', '\u{2514}', '\u{2518}',
        ]),
        Some("double") => Some([
            '\u{2554}', '\u{2550}', '\u{2557}', '\u{2551}', '\u{255a}', '\u{255d}',
        ]),
        Some("round") => Some([
            '\u{256d}', '\u{2500}', '\u{256e}', '\u{2502}', '\u{2570}', '\u{256f}',
        ]),
        Some("bold") => Some([
            '\u{250f}', '\u{2501}', '\u{2513}', '\u{2503}', '\u{2517}', '\u{251b}',
        ]),
        Some("classic") => Some(['+', '-', '+', '|', '+', '+']),
        _ => None,
    };
    let inner = width
        .saturating_sub(pad_l + pad_r + margin_l + margin_r + if border.is_some() { 2 } else { 0 })
        .max(1);
    let column = props["flexDirection"]
        .as_str()
        .is_some_and(|d| d.starts_with("column"));
    let mut children: Vec<&Value> = node["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c.is_object())
        .collect();
    if reversed(props) {
        children.reverse();
    }
    let mut body: Vec<Line<'static>> = Vec::new();
    if column {
        for (i, child) in children.iter().enumerate() {
            if i > 0 {
                body.extend((0..gap).map(|_| Line::default()));
            }
            body.extend(lines(child, inner, focused, mods, base));
        }
    } else {
        // A row: each child at the width it needs; when they need more
        // than the row has, each gives up a share of it in proportion,
        // and room left over goes to the children with `flexGrow`.
        let room = inner.saturating_sub(gap * children.len().saturating_sub(1));
        let natural: Vec<usize> = children.iter().map(|c| natural(c).max(1)).collect();
        let total: usize = natural.iter().sum();
        let grow: Vec<f64> = children
            .iter()
            .map(|c| c["props"]["flexGrow"].as_f64().unwrap_or(0.0).max(0.0))
            .collect();
        let grows: f64 = grow.iter().sum();
        let shares: Vec<usize> = if total > room {
            natural
                .iter()
                .map(|n| (n * room / total.max(1)).max(1))
                .collect()
        } else if grows > 0.0 {
            let spare = (room - total) as f64;
            natural
                .iter()
                .zip(&grow)
                .map(|(n, g)| n + (spare * g / grows) as usize)
                .collect()
        } else {
            natural.clone()
        };
        // Each child drawn once, at its share.
        let drawn: Vec<Vec<Line<'static>>> = children
            .iter()
            .zip(&shares)
            .map(|(c, w)| lines(c, *w, focused, mods, base))
            .collect();
        let widths: Vec<usize> = drawn
            .iter()
            .zip(&shares)
            .map(|(d, w)| d.iter().map(line_width).max().unwrap_or(0).max(*w))
            .collect();
        let height = drawn.iter().map(Vec::len).max().unwrap_or(0);
        for row in 0..height {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (i, d) in drawn.iter().enumerate() {
                if i > 0 && gap > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                }
                let line = d.get(row).cloned().unwrap_or_default();
                let w = line_width(&line);
                spans.extend(line.spans);
                if i + 1 < drawn.len() && w < widths[i] {
                    spans.push(Span::raw(" ".repeat(widths[i] - w)));
                }
            }
            body.push(Line::from(spans));
        }
    }
    let mut padded: Vec<Line<'static>> = Vec::new();
    padded.extend((0..pad_t).map(|_| Line::default()));
    for line in body {
        let mut spans: Vec<Span<'static>> = Vec::new();
        if pad_l > 0 {
            spans.push(Span::raw(" ".repeat(pad_l)));
        }
        spans.extend(line.spans);
        padded.push(Line::from(spans));
    }
    padded.extend((0..pad_b).map(|_| Line::default()));
    let outer = |rows: Vec<Line<'static>>| -> Vec<Line<'static>> {
        let mut out: Vec<Line<'static>> = (0..margin_t).map(|_| Line::default()).collect();
        for line in rows {
            let mut spans = Vec::new();
            if margin_l > 0 {
                spans.push(Span::raw(" ".repeat(margin_l)));
            }
            spans.extend(line.spans);
            out.push(Line::from(spans));
        }
        out.extend((0..margin_b).map(|_| Line::default()));
        out
    };
    let Some([tl, h, tr, v, bl, br]) = border else {
        return outer(padded);
    };
    let inside = padded
        .iter()
        .map(line_width)
        .max()
        .unwrap_or(0)
        .max((inner + pad_l + pad_r).min(width.saturating_sub(2 + margin_l + margin_r)));
    let edge = props["borderColor"]
        .as_str()
        .and_then(colour)
        .map_or(Style::default(), |c| Style::default().fg(c));
    let edge = if props["borderDimColor"] == true {
        edge.fg(Color::DarkGray)
    } else {
        edge
    };
    let mut out = vec![Line::styled(
        format!("{tl}{}{tr}", h.to_string().repeat(inside)),
        edge,
    )];
    for line in padded {
        let w = line_width(&line);
        let mut spans = vec![Span::styled(v.to_string(), edge)];
        spans.extend(line.spans);
        spans.push(Span::raw(" ".repeat(inside.saturating_sub(w))));
        spans.push(Span::styled(v.to_string(), edge));
        out.push(Line::from(spans));
    }
    out.push(Line::styled(
        format!("{bl}{}{br}", h.to_string().repeat(inside)),
        edge,
    ));
    outer(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn band() -> Value {
        json!({"type": "Box", "props": {}, "children": [
            {"type": "Text", "props": {"dimColor": true}, "children": ["Last turn: ", "3", "s"]},
            {"type": "Button", "props": {"key": "hide", "label": "Hide", "hotkey": "h", "onPress": {"mod": "band", "handle": 4}}, "children": []},
        ]})
    }

    fn band_frame(session: &str, handle: u64) -> Value {
        json!({"mod": "band", "component": "AbovePrompt", "requestId": session, "session": session, "props": {}, "tree": {
            "type": "Box", "props": {}, "children": [
                {"type": "Button", "props": {"label": "Hide", "onPress": {"mod": "band", "handle": handle}}, "children": []}]}})
    }

    fn event(answer: KeyAnswer) -> ModEvent {
        match answer {
            KeyAnswer::Event(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_band_draws_as_a_row_and_its_button_takes_the_keys() {
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 80,
            ..View::default()
        });
        mods.on_frame("mod.ui", &json!({"mod": "band", "component": "AbovePrompt", "requestId": "s1", "session": "s1", "props": {}, "tree": band()}));
        let lines = mods.band_lines("s1", 80);
        assert_eq!(lines.len(), 1);
        assert!(
            text(&lines[0]).starts_with("Last turn: 3s[ h Hide ]"),
            "{}",
            text(&lines[0])
        );
        assert!(text(&lines[0]).ends_with("[-]"), "{}", text(&lines[0]));
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::DarkGray));
        assert!(mods.tab(Some("s1")));
        let press = event(mods.key(Some("s1"), KeyCode::Enter));
        assert_eq!(press.kind, "press");
        assert_eq!(press.mod_name, "band");
        assert_eq!(press.body["element"], 4);
        assert_eq!(press.body["requestId"], "s1");
        // The hotkey presses it too; Esc gives the keys back.
        assert!(matches!(
            mods.key(Some("s1"), KeyCode::Char('h')),
            KeyAnswer::Event(_)
        ));
        assert_eq!(mods.key(Some("s1"), KeyCode::Esc), KeyAnswer::Kept);
        assert_eq!(mods.focus, None);
        // The band's mark collapses it.
        assert!(mods.tab(Some("s1")));
        assert!(mods.tab(Some("s1")));
        assert_eq!(mods.focused(Some("s1")).unwrap().kind, FocusKind::Collapse);
        assert_eq!(mods.key(Some("s1"), KeyCode::Enter), KeyAnswer::Kept);
        assert_eq!(text(&mods.band_lines("s1", 80)[0]), "[+] band");
        assert_eq!(mods.key(Some("s1"), KeyCode::Enter), KeyAnswer::Kept);
        assert!(text(&mods.band_lines("s1", 80)[0]).starts_with("Last turn"));
        // Closed, the band goes.
        mods.on_frame("mod.ui", &json!({"mod": "band", "component": "AbovePrompt", "requestId": "s1", "tree": null, "closed": true}));
        assert!(mods.band_lines("s1", 80).is_empty());
    }

    #[test]
    fn a_stale_focus_with_two_sessions_banded_never_traps_the_keys() {
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 80,
            ..View::default()
        });
        mods.on_frame("mod.ui", &band_frame("s1", 1));
        mods.on_frame("mod.ui", &band_frame("s2", 2));
        // Tab in s2 walks s2's band alone: its button, then its mark.
        assert!(mods.tab(Some("s2")));
        assert_eq!(mods.focused(Some("s2")).unwrap().handle, 2);
        assert!(mods.tab(Some("s2")));
        assert_eq!(mods.focused(Some("s2")).unwrap().kind, FocusKind::Collapse);
        assert!(mods.tab(Some("s2")));
        assert_eq!(mods.focused(Some("s2")).unwrap().handle, 2);
        // Hide pressed: s2's band closes while s1's stays. The keys go back.
        mods.on_frame("mod.ui", &json!({"mod": "band", "component": "AbovePrompt", "requestId": "s2", "tree": null, "closed": true}));
        assert_eq!(mods.focus, None);
        // A focus left pointing past the list passes every key on.
        let ghost = Focusable {
            mod_name: "band".into(),
            request: "gone".into(),
            handle: 99,
            kind: FocusKind::Button,
            hotkey: None,
            on_input: None,
        };
        mods.focus = Some(ghost.clone());
        assert_eq!(mods.key(Some("s2"), KeyCode::Esc), KeyAnswer::Pass);
        assert_eq!(mods.focus, None);
        mods.focus = Some(ghost);
        assert_eq!(mods.key(Some("s2"), KeyCode::Char('x')), KeyAnswer::Pass);
        assert_eq!(mods.focus, None);
        // A key a focused button does not use goes to the prompt.
        assert!(mods.tab(Some("s1")));
        assert_eq!(mods.key(Some("s1"), KeyCode::Char('q')), KeyAnswer::Pass);
        assert_eq!(mods.focus, None);
    }

    #[test]
    fn a_column_box_with_a_round_border_and_a_select() {
        let tree = json!({"type": "Box", "props": {"flexDirection": "column", "borderStyle": "round"}, "children": [
            {"type": "Text", "props": {"bold": true}, "children": ["2 calls"]},
            {"type": "Select", "props": {"label": "Pick", "options": [{"value": "a", "label": "Alpha"}, {"value": "b", "label": "Beta"}], "onSelect": {"mod": "m", "handle": 9}}, "children": []},
        ]});
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 30,
            inline_rows: Some(20),
            dock_width: 0,
        });
        mods.on_frame("mod.ui", &json!({"mod": "m", "component": "Pane", "requestId": "calls", "props": {"title": "Calls"}, "tree": tree}));
        let lines = mods.pane_lines("s1", 30);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(
            rows[0].starts_with("Calls") && rows[0].ends_with("[x]"),
            "{rows:?}"
        );
        assert!(rows[1].starts_with('\u{256d}'), "{rows:?}");
        assert!(rows[2].contains("2 calls"), "{rows:?}");
        assert!(rows[3].contains("Pick: < Alpha >"), "{rows:?}");
        assert!(mods.tab(Some("s1")));
        mods.key(Some("s1"), KeyCode::Right);
        let pick = event(mods.key(Some("s1"), KeyCode::Enter));
        assert_eq!(
            (pick.kind, pick.body["value"].clone()),
            ("select", json!("b"))
        );
        // The close mark comes after the pane's controls.
        assert!(mods.tab(Some("s1")));
        let close = event(mods.key(Some("s1"), KeyCode::Enter));
        assert_eq!(
            (close.kind, close.body.clone()),
            ("close", json!({"id": "calls"}))
        );
    }

    #[test]
    fn two_mods_panes_of_one_id_are_two_panes() {
        let mut mods = Mods::default();
        for m in ["a", "b"] {
            mods.on_frame("mod.ui", &json!({"mod": m, "component": "Pane", "requestId": "main", "props": {"title": m}, "tree": {"type": "Text", "props": {}, "children": [m]}}));
        }
        assert_eq!(mods.panes.len(), 2);
        mods.on_frame("mod.ui", &json!({"mod": "a", "component": "Pane", "requestId": "main", "tree": null, "closed": true}));
        assert_eq!(mods.panes.len(), 1);
        assert!(
            mods.panes
                .contains_key(&("b".to_string(), "main".to_string()))
        );
    }

    #[test]
    fn a_dialog_pane_takes_the_keys_holds_the_toasts_and_closes_on_escape() {
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 120,
            inline_rows: None,
            dock_width: 40,
        });
        mods.on_frame(
            "mod.toast",
            &json!({"mod": "a", "text": "first", "timeoutMs": 60000}),
        );
        mods.on_frame("mod.ui", &json!({"mod": "d", "component": "Pane", "requestId": "ask",
            "props": {"title": "Ask", "focus": true, "closeOnEscape": true, "holdToasts": true},
            "tree": {"type": "Button", "props": {"label": "OK", "onPress": {"mod": "d", "handle": 3}}, "children": []}}));
        let key = mods.wants_focus.take().unwrap();
        assert!(mods.focus_pane(Some("s1"), &key));
        assert_eq!(mods.focused(Some("s1")).unwrap().handle, 3);
        assert!(
            mods.live_toasts().is_empty(),
            "a toast showed past a holdToasts pane"
        );
        let close = event(mods.key(Some("s1"), KeyCode::Esc));
        assert_eq!(
            (close.kind, close.body.clone()),
            ("close", json!({"id": "ask"}))
        );
        mods.on_frame("mod.ui", &json!({"mod": "d", "component": "Pane", "requestId": "ask", "tree": null, "closed": true}));
        assert_eq!(mods.live_toasts(), vec!["a: first".to_string()]);
    }

    #[test]
    fn an_inline_pane_skips_the_controls_it_cannot_show() {
        let rows: Vec<Value> = (0..20)
            .map(|i| json!({"type": "Button", "props": {"label": format!("b{i}"), "onPress": {"mod": "m", "handle": 100 + i}}, "children": []}))
            .collect();
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 60,
            inline_rows: Some(6),
            dock_width: 0,
        });
        mods.on_frame(
            "mod.ui",
            &json!({"mod": "m", "component": "Pane", "requestId": "p", "props": {"title": "P"},
            "tree": {"type": "Box", "props": {"flexDirection": "column"}, "children": rows}}),
        );
        let handles: Vec<u64> = mods.cycle(Some("s1")).iter().map(|f| f.handle).collect();
        // The title row, then four rows of buttons before the `n more` row.
        assert_eq!(handles, vec![100, 101, 102, 103, 0], "{handles:?}");
    }

    #[test]
    fn a_row_gives_each_child_its_width_and_wraps_long_text() {
        let tree = json!({"type": "Box", "props": {"paddingLeft": 2, "marginTop": 1}, "children": [
            {"type": "Text", "props": {}, "children": ["ab"]},
            {"type": "Text", "props": {}, "children": ["a much longer piece of text"]},
        ]});
        let lines = draw(&tree, 80, None, &Mods::default());
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(
            rows,
            vec![
                "".to_string(),
                "  aba much longer piece of text".to_string()
            ]
        );
        let long =
            json!({"type": "Text", "props": {}, "children": ["one two three four five six"]});
        let rows: Vec<String> = draw(&long, 10, None, &Mods::default())
            .iter()
            .map(text)
            .collect();
        assert_eq!(rows, vec!["one two", "three four", "five six"]);
        let reversed = json!({"type": "Box", "props": {"flexDirection": "row-reverse"}, "children": [
            {"type": "Text", "props": {}, "children": ["1"]},
            {"type": "Text", "props": {}, "children": ["2"]},
        ]});
        assert_eq!(text(&draw(&reversed, 10, None, &Mods::default())[0]), "21");
        let link = json!({"type": "Link", "props": {"href": "https://x.test", "label": "the site"}, "children": []});
        assert_eq!(
            text(&draw(&link, 20, None, &Mods::default())[0]),
            "the site"
        );
    }

    #[test]
    fn statuses_toasts_logs_and_commands_come_from_their_frames() {
        let mut mods = Mods::default();
        mods.on_frame("mod.client", &json!({"id": 7}));
        assert_eq!(mods.client, Some(7));
        mods.on_frame("mod.status", &json!({"mod": "a", "text": "busy"}));
        mods.on_frame(
            "mod.status",
            &json!({"mod": "b", "session": "s2", "text": "elsewhere"}),
        );
        mods.on_frame(
            "mod.toast",
            &json!({"mod": "a", "text": "hi", "timeoutMs": 60000}),
        );
        mods.on_frame(
            "mod.toast",
            &json!({"mod": "b", "text": "there", "timeoutMs": 60000}),
        );
        mods.on_frame(
            "mod.log",
            &json!({"mod": "a", "text": "a row", "to": "transcript"}),
        );
        mods.on_frame("mod.list", &json!({"mods": [
            {"name": "a", "version": "1.0.0", "scope": "dev", "enabled": true, "loaded": true, "commands": [{"name": "calls", "description": "Shows calls"}]},
            {"name": "c", "version": "0.1.0", "scope": "dev", "enabled": true, "loaded": false, "error": "c: did not load: register threw: x"}]}));
        let statuses: Vec<String> = mods.status_lines("s1").iter().map(text).collect();
        assert_eq!(statuses, vec!["a: busy".to_string()]);
        assert_eq!(
            mods.live_toasts(),
            vec!["b: there".to_string(), "a: hi".to_string()]
        );
        assert_eq!(mods.logged, vec![(None, "a: a row".to_string())]);
        assert!(mods.has_command("calls"));
        assert_eq!(mods.commands()[0].1, "Shows calls (a)");
        let list = mods.list_text();
        assert!(list.contains("a 1.0.0  dev  loaded"), "{list}");
        assert!(
            list.contains(&format!(
                "{FAILED_MARK}c 0.1.0  dev  failed to load: register threw: x"
            )),
            "{list}"
        );
        mods.on_frame("mod.status", &json!({"mod": "a", "text": null}));
        assert!(mods.status_lines("s1").is_empty());
    }

    #[test]
    fn thirty_two_nested_rows_draw_in_under_50_ms() {
        let mut tree =
            json!({"type": "Text", "props": {}, "children": ["leaf with some words in it"]});
        for i in 0..32 {
            tree = json!({"type": "Box", "props": {}, "children": [
                {"type": "Text", "props": {}, "children": [format!("level {i} ")]},
                tree,
            ]});
        }
        let mods = Mods::default();
        let started = std::time::Instant::now();
        let lines = draw(&tree, 40, None, &mods);
        assert!(!lines.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "32 nested rows took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_reset_drops_what_the_snapshot_does_not_carry() {
        let mut mods = Mods::default();
        mods.on_frame("mod.ui", &json!({"mod": "m", "component": "Pane", "requestId": "p", "props": {"title": "P"}, "tree": {"type": "Text", "props": {}, "children": ["x"]}}));
        mods.on_frame("mod.ui", &band_frame("s1", 1));
        mods.on_frame("mod.status", &json!({"mod": "m", "text": "on"}));
        mods.on_frame(
            "mod.toast",
            &json!({"mod": "m", "text": "hi", "timeoutMs": 60000}),
        );
        // The pane closed while the stream lagged (or the server restarted):
        // the snapshot starts with a reset and carries the band alone.
        mods.on_frame("mod.reset", &json!({}));
        mods.on_frame("mod.ui", &band_frame("s1", 1));
        assert!(mods.panes.is_empty());
        assert!(mods.statuses.is_empty());
        // A toast on screen stays: it was shown, not drawn.
        assert_eq!(mods.live_toasts(), vec!["m: hi".to_string()]);
        assert_eq!(mods.bands.len(), 1);
    }

    #[test]
    fn focus_follows_its_element_when_a_frame_moves_it() {
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 120,
            inline_rows: None,
            dock_width: 40,
        });
        mods.on_frame("mod.ui", &json!({"mod": "z", "component": "Pane", "requestId": "p", "props": {"title": "P"},
            "tree": {"type": "Button", "props": {"label": "Go", "onPress": {"mod": "z", "handle": 5}}, "children": []}}));
        assert!(mods.tab(Some("s1")));
        assert_eq!(mods.focused(Some("s1")).unwrap().handle, 5);
        // A pane that sorts first arrives: the focus stays on Go.
        mods.on_frame("mod.ui", &json!({"mod": "a", "component": "Pane", "requestId": "q", "props": {"title": "Q"},
            "tree": {"type": "Button", "props": {"label": "Other", "onPress": {"mod": "a", "handle": 9}}, "children": []}}));
        assert_eq!(mods.focused(Some("s1")).unwrap().handle, 5);
    }

    #[test]
    fn an_input_posts_a_change_once_typing_stops() {
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 120,
            inline_rows: None,
            dock_width: 40,
        });
        mods.on_frame("mod.ui", &json!({"mod": "m", "component": "Pane", "requestId": "p", "props": {"title": "P"},
            "tree": {"type": "Input", "props": {"key": "q", "onInput": {"mod": "m", "handle": 3}}, "children": []}}));
        assert!(mods.tab(Some("s1")));
        assert_eq!(mods.key(Some("s1"), KeyCode::Char('a')), KeyAnswer::Kept);
        assert_eq!(mods.key(Some("s1"), KeyCode::Char('b')), KeyAnswer::Kept);
        assert_eq!(mods.due_change(), None, "posted before the typing stopped");
        std::thread::sleep(std::time::Duration::from_millis(120));
        let change = mods.due_change().unwrap();
        assert_eq!(
            (
                change.kind,
                change.body["value"].clone(),
                change.body["kind"].clone()
            ),
            ("input", json!("ab"), json!("change"))
        );
        assert_eq!(mods.due_change(), None);
    }

    #[test]
    fn a_submit_handler_hears_enter_alone_and_a_change_goes_to_on_input() {
        let input = |props: Value| {
            let mut mods = Mods::default();
            mods.view.set(View {
                width: 120,
                inline_rows: None,
                dock_width: 40,
            });
            mods.on_frame(
                "mod.ui",
                &json!({"mod": "m", "component": "Pane", "requestId": "p", "props": {"title": "P"},
                "tree": {"type": "Input", "props": props, "children": []}}),
            );
            assert!(mods.tab(Some("s1")));
            mods.key(Some("s1"), KeyCode::Char('a'));
            std::thread::sleep(std::time::Duration::from_millis(120));
            mods
        };
        // onSubmit alone: no change at all.
        let mut alone = input(json!({"key": "q", "onSubmit": {"mod": "m", "handle": 4}}));
        assert_eq!(alone.due_change(), None);
        let submit = event(alone.key(Some("s1"), KeyCode::Enter));
        assert_eq!(submit.body["element"], 4);
        // Both: the change to onInput, Enter to onSubmit.
        let mut both = input(
            json!({"key": "q", "onSubmit": {"mod": "m", "handle": 4}, "onInput": {"mod": "m", "handle": 5}}),
        );
        assert_eq!(both.due_change().unwrap().body["element"], 5);
        let submit = event(both.key(Some("s1"), KeyCode::Enter));
        assert_eq!(
            (
                submit.body["element"].clone(),
                submit.body["value"].clone(),
                submit.body["kind"].clone()
            ),
            (json!(4), json!("a"), json!("submit"))
        );
        // Enter within the debounce: the change goes first, then the submit.
        both.key(Some("s1"), KeyCode::Char('b'));
        let change = event(both.key(Some("s1"), KeyCode::Enter));
        assert_eq!(
            (
                change.body["element"].clone(),
                change.body["value"].clone(),
                change.body["kind"].clone()
            ),
            (json!(5), json!("ab"), json!("change"))
        );
        let submit = both.due_change().unwrap();
        assert_eq!(
            (
                submit.body["element"].clone(),
                submit.body["value"].clone(),
                submit.body["kind"].clone()
            ),
            (json!(4), json!("ab"), json!("submit"))
        );
        // onInput alone: Enter sends the waiting change and no submit, as a
        // submit runs only an onSubmit.
        let mut typing = input(json!({"key": "q", "onInput": {"mod": "m", "handle": 5}}));
        typing.key(Some("s1"), KeyCode::Char('b'));
        let change = event(typing.key(Some("s1"), KeyCode::Enter));
        assert_eq!(change.body["kind"], "change");
        assert_eq!(typing.due_change(), None);
        assert!(matches!(
            typing.key(Some("s1"), KeyCode::Enter),
            KeyAnswer::Kept
        ));
    }

    #[test]
    fn two_thousand_buttons_inline_cycle_in_one_tagged_draw() {
        let rows: Vec<Value> = (0..2000)
            .map(|i| json!({"type": "Button", "props": {"label": format!("b{i}"), "onPress": {"mod": "m", "handle": 100 + i}}, "children": []}))
            .collect();
        let mut mods = Mods::default();
        mods.view.set(View {
            width: 60,
            inline_rows: Some(8),
            dock_width: 0,
        });
        mods.on_frame(
            "mod.ui",
            &json!({"mod": "m", "component": "Pane", "requestId": "p", "props": {"title": "P"},
            "tree": {"type": "Box", "props": {"flexDirection": "column"}, "children": rows}}),
        );
        let started = std::time::Instant::now();
        let list = mods.cycle(Some("s1"));
        assert_eq!(list.len(), 7, "{list:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }
}

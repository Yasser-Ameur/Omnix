//! A mod's drawing (`docs/omnix.md` 4.18): the tree a
//! `ui.render` hook answers, validated against the surface's closed element
//! table before any client sees it. A handler prop's function stays in the
//! mod; the tree carries `{mod, handle}` in its place.

use serde_json::{Map, Value, json};

/// The elements of `surface`: six everywhere, `Input` and `Select` on the
/// terminal and the desktop.
pub fn elements(surface: &str) -> &'static [&'static str] {
    match surface {
        "terminal" | "desktop" => &[
            "Box", "Text", "Button", "Link", "Code", "Markdown", "Input", "Select",
        ],
        _ => &["Box", "Text", "Button", "Link", "Code", "Markdown"],
    }
}

/// What a prop takes.
#[derive(Clone, Copy)]
enum Kind {
    Str,
    Num,
    Bool,
    NumOrStr,
    Style,
    Options,
    Handler,
    OneOf(&'static [&'static str]),
}

const FLEX: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("hover", Kind::Style),
    ("position", Kind::OneOf(&["relative", "absolute"])),
    ("top", Kind::NumOrStr),
    ("left", Kind::NumOrStr),
    ("right", Kind::NumOrStr),
    ("bottom", Kind::NumOrStr),
    (
        "flexDirection",
        Kind::OneOf(&["row", "column", "row-reverse", "column-reverse"]),
    ),
    ("flexGrow", Kind::Num),
    ("flexShrink", Kind::Num),
    ("flexWrap", Kind::OneOf(&["wrap", "nowrap", "wrap-reverse"])),
    ("alignItems", Kind::Str),
    ("alignSelf", Kind::Str),
    ("justifyContent", Kind::Str),
    ("gap", Kind::Num),
    ("columnGap", Kind::Num),
    ("rowGap", Kind::Num),
    ("width", Kind::NumOrStr),
    ("height", Kind::NumOrStr),
    ("minWidth", Kind::NumOrStr),
    ("minHeight", Kind::NumOrStr),
    ("margin", Kind::Num),
    ("marginX", Kind::Num),
    ("marginY", Kind::Num),
    ("marginTop", Kind::Num),
    ("marginBottom", Kind::Num),
    ("marginLeft", Kind::Num),
    ("marginRight", Kind::Num),
    ("padding", Kind::Num),
    ("paddingX", Kind::Num),
    ("paddingY", Kind::Num),
    ("paddingTop", Kind::Num),
    ("paddingBottom", Kind::Num),
    ("paddingLeft", Kind::Num),
    ("paddingRight", Kind::Num),
    ("borderStyle", Kind::Str),
    ("borderColor", Kind::Str),
    ("borderDimColor", Kind::Bool),
    ("backgroundColor", Kind::Str),
    ("overflow", Kind::OneOf(&["visible", "hidden"])),
    ("display", Kind::OneOf(&["flex", "none"])),
];

const TEXT: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("hover", Kind::Style),
    ("color", Kind::Str),
    ("backgroundColor", Kind::Str),
    ("dimColor", Kind::Bool),
    ("bold", Kind::Bool),
    ("italic", Kind::Bool),
    ("underline", Kind::Bool),
    ("strikethrough", Kind::Bool),
    ("wrap", Kind::Str),
];

const BUTTON: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("label", Kind::Str),
    ("hotkey", Kind::Str),
    ("action", Kind::Str),
    ("plain", Kind::Bool),
    ("dimColor", Kind::Bool),
    ("variant", Kind::OneOf(&["primary", "secondary"])),
    ("role", Kind::OneOf(&["dismiss"])),
    ("autoFocus", Kind::Bool),
    ("hover", Kind::Style),
    ("onPress", Kind::Handler),
];

const LINK: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("href", Kind::Str),
    ("label", Kind::Str),
    ("onLinkPress", Kind::Handler),
];

/// The longest link address a press may carry.
const MAX_HREF: usize = 2048;

/// The addresses of a Markdown source's links, by the desktop renderer's
/// own rule (`renderInlineMarks` in `ui/js/transcript.js`, its twin: change
/// both or neither): `[text](url)`, `[text](<url>)` or `[text](url "title")`
/// with an `http` or `https` address, none inside a code span or a fenced
/// code block (a line of three backticks and a language opens one, a line
/// of three backticks alone closes it).
fn markdown_links(source: &str) -> Vec<String> {
    static CODE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"`[^`]+`").expect("a fixed pattern"));
    static LINK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"\[([^\]]+)\]\((?:<(https?://[^\s\x01]+?)>|(https?://[^\s)\x01]+))(?:\s+"[^"]*")?\)"#,
        )
        .expect("a fixed pattern")
    });
    let mut out = Vec::new();
    let mut fenced = false;
    for line in source.lines() {
        let bare = line.trim();
        if fenced {
            fenced = bare != "```";
            continue;
        }
        if bare
            .strip_prefix("```")
            .is_some_and(|lang| !lang.contains(char::is_whitespace))
        {
            fenced = true;
            continue;
        }
        // A code span becomes a mark of its own, as the desktop's
        // placeholder is, so one in a link's text keeps it a link.
        let plain = CODE.replace_all(line, "\u{1}");
        for c in LINK.captures_iter(&plain) {
            if let Some(url) = c.get(2).or_else(|| c.get(3)) {
                out.push(url.as_str().to_string());
            }
        }
    }
    out
}

/// The element of `tree` that names handle `element` in a prop.
fn holding(tree: &Value, element: u64) -> Option<&Value> {
    let props = tree.get("props").and_then(Value::as_object);
    if props.is_some_and(|p| p.values().any(|v| v["handle"].as_u64() == Some(element))) {
        return Some(tree);
    }
    tree.get("children")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|c| holding(c, element))
}

/// A Markdown element's text as the desktop draws it: its `source`, else
/// its string children joined.
fn markdown_source(node: &Value) -> Option<String> {
    if let Some(src) = node["props"]["source"].as_str() {
        return Some(src.to_string());
    }
    let kids = node["children"].as_array()?;
    Some(kids.iter().filter_map(Value::as_str).collect())
}

/// The prop of `tree` that holds handle `element` (`onPress`, `onInput`...).
fn handle_prop(tree: &Value, element: u64) -> Option<&str> {
    let node = holding(tree, element)?;
    node["props"]
        .as_object()?
        .iter()
        .find(|(_, v)| v["handle"].as_u64() == Some(element))
        .map(|(k, _)| k.as_str())
}

/// The props whose handle an event of `kind` may run: an input's own
/// `kind` (`change` or `submit`) picks one, as Claude Code pairs them.
fn props_for(kind: &str, input_kind: Option<&str>) -> &'static [&'static str] {
    match (kind, input_kind) {
        ("press", _) => &["onPress", "onLinkPress"],
        ("input", Some("change")) => &["onInput"],
        ("input", Some("submit")) => &["onSubmit"],
        ("select", _) => &["onSelect"],
        _ => &[],
    }
}

/// The addresses a `Link` may open: the web and mail, never a file.
const LINK_SCHEMES: [&str; 3] = ["https://", "http://", "mailto:"];

const CODE: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("language", Kind::Str),
    ("format", Kind::OneOf(&["diff"])),
    ("path", Kind::Str),
    ("startLine", Kind::Num),
    ("source", Kind::Str),
];

const MARKDOWN: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("onLinkPress", Kind::Handler),
    ("pressableLinks", Kind::Bool),
    ("source", Kind::Str),
];

const INPUT: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("label", Kind::Str),
    ("placeholder", Kind::Str),
    ("value", Kind::Str),
    ("submitLabel", Kind::Str),
    ("autoFocus", Kind::Bool),
    ("onInput", Kind::Handler),
    ("onSubmit", Kind::Handler),
];

const SELECT: &[(&str, Kind)] = &[
    ("key", Kind::Str),
    ("label", Kind::Str),
    ("options", Kind::Options),
    ("value", Kind::Str),
    ("autoFocus", Kind::Bool),
    ("onSelect", Kind::Handler),
];

/// What an element may hold: other elements, strings only, or nothing.
#[derive(Clone, Copy, PartialEq)]
enum Holds {
    Elements,
    Strings,
    TextOrStrings,
    Nothing,
}

fn table(element: &str) -> Option<(&'static [(&'static str, Kind)], Holds)> {
    Some(match element {
        "Box" => (FLEX, Holds::Elements),
        "Text" => (TEXT, Holds::TextOrStrings),
        "Button" => (BUTTON, Holds::Strings),
        "Link" => (LINK, Holds::Strings),
        "Code" => (CODE, Holds::Strings),
        "Markdown" => (MARKDOWN, Holds::Strings),
        "Input" => (INPUT, Holds::Nothing),
        "Select" => (SELECT, Holds::Nothing),
        _ => return None,
    })
}

/// How deep a tree may nest, how many elements it may hold, and how much
/// text in all.
const MAX_DEPTH: usize = 32;
const MAX_ELEMENTS: usize = 10_000;
const MAX_TEXT: usize = 100_000;

/// A tree the clients may draw, and the handles it carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub tree: Value,
    pub handles: Vec<u64>,
}

/// Validates `tree` (a `ui.render` answer) for `surface`, mod `name` its
/// author: an element the surface lacks, a child where none goes, a prop of
/// the wrong kind, or a handler that is no function refuse it, naming
/// where; an unknown prop is dropped; `Fragment` becomes a column `Box`.
pub fn check(tree: &Value, surface: &str, name: &str) -> Result<Checked, String> {
    check_within(tree, surface, name, None)
}

/// `check` with the elements a `ui.resolve` hook left for the site.
pub fn check_within(
    tree: &Value,
    surface: &str,
    name: &str,
    allowed: Option<&[String]>,
) -> Result<Checked, String> {
    let mut walk = Walk {
        surface,
        name,
        allowed,
        handles: Vec::new(),
        count: 0,
        text: 0,
    };
    let tree = walk.element(tree, 0, "the tree")?;
    Ok(Checked {
        tree,
        handles: walk.handles,
    })
}

struct Walk<'a> {
    surface: &'a str,
    name: &'a str,
    allowed: Option<&'a [String]>,
    handles: Vec<u64>,
    count: usize,
    text: usize,
}

impl Walk<'_> {
    fn element(&mut self, node: &Value, depth: usize, at: &str) -> Result<Value, String> {
        if depth >= MAX_DEPTH {
            return Err(format!("{at} nests deeper than {MAX_DEPTH}"));
        }
        self.count += 1;
        if self.count > MAX_ELEMENTS {
            return Err(format!("the tree holds more than {MAX_ELEMENTS} elements"));
        }
        let Some(kind) = node.get("type").and_then(Value::as_str) else {
            return Err(format!("{at} is not an element (no type)"));
        };
        let (kind, mut props) = if kind == "Fragment" {
            ("Box", json!({"flexDirection": "column"}))
        } else {
            (kind, Value::Object(Map::new()))
        };
        if !elements(self.surface).contains(&kind) {
            return Err(format!(
                "{at} is a {kind}, which the {} surface has no element for",
                self.surface
            ));
        }
        if self.allowed.is_some_and(|a| !a.iter().any(|e| e == kind)) {
            return Err(format!(
                "{at} is a {kind}, which a ui.resolve hook left out here"
            ));
        }
        let (allowed, holds) = table(kind).expect("every surface element has a table");
        let given = node.get("props").and_then(Value::as_object);
        for (key, kind_of) in allowed {
            let Some(value) = given.and_then(|g| g.get(*key)) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            props[*key] = self.prop(kind, key, *kind_of, value)?;
        }
        let children = node
            .get("children")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for (i, child) in children.iter().enumerate() {
            let here = format!("{kind} child {i}");
            match (child, holds) {
                (Value::String(s), Holds::Strings | Holds::TextOrStrings) => {
                    self.count_child()?;
                    self.count_text(s)?;
                    out.push(child.clone());
                }
                (Value::Number(n), Holds::Strings | Holds::TextOrStrings) => {
                    let n = n.to_string();
                    self.count_child()?;
                    self.count_text(&n)?;
                    out.push(Value::String(n));
                }
                (Value::String(_) | Value::Number(_), Holds::Elements) => {
                    return Err(format!(
                        "{here} is text, which a Box holds only inside a Text"
                    ));
                }
                (Value::Object(_), Holds::Elements) => {
                    out.push(self.element(child, depth + 1, &here)?);
                }
                (Value::Object(_), Holds::TextOrStrings)
                    if child.get("type").and_then(Value::as_str) == Some("Text") =>
                {
                    out.push(self.element(child, depth + 1, &here)?);
                }
                (_, Holds::Nothing) => {
                    return Err(format!("{here}: a {kind} holds no children"));
                }
                _ => {
                    return Err(format!("{here} is not something a {kind} holds"));
                }
            }
        }
        if kind == "Button"
            && props.get("label").is_none()
            && !(out.len() == 1 && out[0].is_string())
        {
            return Err(format!("{at}: a Button needs a label or one string child"));
        }
        if kind == "Select" && props.get("options").is_none() {
            return Err(format!("{at}: a Select needs options"));
        }
        if kind == "Link"
            && let Some(href) = props.get("href").and_then(Value::as_str)
            && !LINK_SCHEMES
                .iter()
                .any(|scheme| href.to_ascii_lowercase().starts_with(scheme))
        {
            return Err(format!(
                "{at}: a Link opens https, http or mailto addresses only, not {}",
                href.chars().take(40).collect::<String>()
            ));
        }
        Ok(json!({"type": kind, "props": props, "children": out}))
    }

    /// A string or number child: one more toward the element cap, so a
    /// tree of empty strings meets it too.
    fn count_child(&mut self) -> Result<(), String> {
        self.count += 1;
        if self.count > MAX_ELEMENTS {
            return Err(format!("the tree holds more than {MAX_ELEMENTS} elements"));
        }
        Ok(())
    }

    /// Adds `s` to the tree's text: every string child, prop and option
    /// counts, and passing the cap refuses the tree (nothing is cut).
    fn count_text(&mut self, s: &str) -> Result<(), String> {
        self.text += s.chars().count();
        if self.text > MAX_TEXT {
            return Err(format!("the tree's text passes {MAX_TEXT} characters"));
        }
        Ok(())
    }

    fn prop(
        &mut self,
        element: &str,
        key: &str,
        kind: Kind,
        value: &Value,
    ) -> Result<Value, String> {
        let wrong = |what: &str| format!("{element}'s {key} is not {what}");
        match kind {
            Kind::Str => {
                let s = value.as_str().ok_or_else(|| wrong("a string"))?;
                self.count_text(s)?;
                Ok(Value::String(s.to_string()))
            }
            Kind::Num => value
                .as_f64()
                .filter(|n| n.is_finite())
                .map(|_| value.clone())
                .ok_or_else(|| wrong("a number")),
            Kind::Bool => value
                .as_bool()
                .map(Value::Bool)
                .ok_or_else(|| wrong("true or false")),
            Kind::NumOrStr => {
                if let Some(s) = value.as_str() {
                    self.count_text(s)?;
                    return Ok(value.clone());
                }
                value
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .map(|_| value.clone())
                    .ok_or_else(|| wrong("a number or a string"))
            }
            Kind::OneOf(words) => value
                .as_str()
                .filter(|s| words.contains(s))
                .map(|s| Value::String(s.to_string()))
                .ok_or_else(|| wrong(&format!("one of {}", words.join(", ")))),
            Kind::Style => {
                let Some(style) = value.as_object() else {
                    return Err(wrong("a style object"));
                };
                let mut out = Map::new();
                for (k, kind) in TEXT {
                    if matches!(kind, Kind::Style) || *k == "key" || *k == "wrap" {
                        continue;
                    }
                    if let Some(v) = style.get(*k) {
                        out.insert(k.to_string(), self.prop(element, k, *kind, v)?);
                    }
                }
                Ok(Value::Object(out))
            }
            Kind::Options => {
                let Some(list) = value.as_array() else {
                    return Err(wrong("a list of {value, label}"));
                };
                let mut out = Vec::new();
                for o in list {
                    match (
                        o.get("value").and_then(Value::as_str),
                        o.get("label").and_then(Value::as_str),
                    ) {
                        (Some(v), Some(l)) => {
                            self.count_text(v)?;
                            self.count_text(l)?;
                            out.push(json!({"value": v, "label": l}));
                        }
                        _ => return Err(wrong("a list of {value, label}")),
                    }
                }
                Ok(Value::Array(out))
            }
            Kind::Handler => match value.get("__handle").and_then(Value::as_u64) {
                Some(handle) => {
                    self.handles.push(handle);
                    Ok(json!({"mod": self.name, "handle": handle}))
                }
                None => Err(wrong("a function")),
            },
        }
    }
}

// ---- the engine's side: drawings, panes, clients, frames ----------------

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use super::Scope;
use super::chain::{Core, Done, Engine, Select};
use super::runtime::Caller;

/// One drawing's place: the surface and the width it is drawn at, the
/// render site and its request id, and for a pane the mod that owns the id
/// (each mod's pane ids are its own).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Inst {
    pub(crate) surface: String,
    /// A terminal's width in columns; `None` on the desktop.
    pub(crate) columns: Option<u64>,
    pub(crate) component: String,
    pub(crate) request: String,
    pub(crate) owner: Option<String>,
}

impl Inst {
    fn new(surface: &str, columns: Option<u64>, component: &str, request: &str) -> Inst {
        Inst {
            surface: surface.to_string(),
            columns,
            component: component.to_string(),
            request: request.to_string(),
            owner: None,
        }
    }
}

/// A client connected to `GET /events` (`Shared::clients`).
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub surface: String,
    /// A terminal's width in columns, when it said.
    pub columns: Option<u64>,
}

/// A pane a mod opened with `$.ui.open`.
#[derive(Debug, Clone)]
pub(crate) struct Pane {
    pub(crate) title: String,
    pub(crate) session: Option<String>,
    /// Opened in answer to the person's own input, this time or before.
    pub(crate) asked: bool,
    /// `focus`, `closeOnEscape` and `holdToasts`, and the rows and columns
    /// asked for: what the clients do with the pane.
    pub(crate) focus: bool,
    pub(crate) close_on_escape: bool,
    pub(crate) hold_toasts: bool,
    pub(crate) rows: Option<u64>,
    pub(crate) columns: Option<u64>,
}

/// What a site was last drawn from and what it drew.
#[derive(Debug, Clone)]
pub(crate) struct Drawing {
    pub(crate) mod_name: Option<String>,
    pub(crate) props: Value,
    pub(crate) width: Option<u64>,
    pub(crate) tree: Option<Value>,
    pub(crate) session: Option<String>,
    /// The handler functions the tree names: `(environment, handle)`.
    pub(crate) handles: Vec<(u64, u64)>,
}

/// The engine's UI state, kept across reloads.
#[derive(Default)]
pub(crate) struct Ui {
    pub(crate) panes: BTreeMap<(String, String), Pane>,
    /// Pane ids the person once opened, by mod: placed from 110 columns.
    pub(crate) person_opened: HashSet<(String, String)>,
    pub(crate) drawings: HashMap<Inst, Drawing>,
    /// `$.state` references read while a site drew, and the sites.
    pub(crate) subs: HashMap<(String, String, Option<String>), HashSet<Inst>>,
    /// Sessions with a turn running.
    pub(crate) working: HashSet<String>,
    /// Sites a turn announced (ToolUse, ToolResult, InfoNotice): their
    /// props and session, drawn on every surface that connects.
    pub(crate) sites: HashMap<(String, String), (Value, Option<String>)>,
    /// Draws in flight, and those asked for again meanwhile.
    pub(crate) pending: HashSet<Inst>,
    pub(crate) again: HashSet<Inst>,
    /// The elements each `(surface, component)` draws with, as the
    /// `ui.resolve` hooks left the table (raised once per pair).
    pub(crate) resolved: HashMap<(String, String), Vec<String>>,
    /// Which mod answered each `ui.render` dispatch with a tree of its own.
    pub(crate) drawn_by: HashMap<u64, (String, u64)>,
    pub(crate) last_drawn: Option<(String, u64)>,
    /// The site the next `ui.render` dispatch draws (`Engine::start` moves
    /// it into the dispatch, `drawing_for` reads it there).
    pub(crate) next_inst: Option<Inst>,
    /// Each mod's toasts in the last second (five at most).
    pub(crate) toasts: HashMap<String, std::collections::VecDeque<Instant>>,
}

/// The panes one mod may hold open.
pub(crate) const PANES_PER_MOD: usize = 8;

/// The toasts one mod may raise a second.
pub(crate) const TOASTS_A_SECOND: usize = 5;

/// Columns a terminal needs to place a pane its mod opened unasked, and
/// for an id the person once opened.
const UNASKED_COLUMNS: u64 = 144;
const REOPENED_COLUMNS: u64 = 110;

/// Whether a terminal `columns` wide places a pane: in answer to the
/// person always, else from 144 columns (110 for an id they once opened).
pub fn placed_on_terminal(columns: Option<u64>, asked: bool, once_opened: bool) -> bool {
    asked
        || columns.unwrap_or(80)
            >= if once_opened {
                REOPENED_COLUMNS
            } else {
                UNASKED_COLUMNS
            }
}

impl Engine {
    /// Sends `event` with `data` to every client (`Config::frames`), to
    /// one surface's alone when `surface` is named.
    pub(crate) fn frame(&self, event: &str, data: Value, surface: Option<&str>) {
        if let Some(sink) = &self.cfg.frames {
            sink(json!({"event": event, "data": data, "surface": surface}));
        }
    }

    /// Sends a frame to client `client` alone.
    fn frame_to(&self, client: u64, frame: &Value) {
        if let Some(sink) = &self.cfg.frames {
            let mut frame = frame.clone();
            frame["client"] = json!(client);
            sink(frame);
        }
    }

    /// The clients connected now.
    fn clients(&self) -> Vec<Client> {
        self.shared
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Each surface and width a client draws at, once: every terminal
    /// width its own, the desktop at none.
    fn surfaces(&self) -> BTreeSet<(String, Option<u64>)> {
        self.clients()
            .into_iter()
            .map(|c| {
                let columns = if c.surface == "terminal" {
                    Some(c.columns.unwrap_or(80))
                } else {
                    None
                };
                (c.surface, columns)
            })
            .collect()
    }

    /// Whether any loaded mod draws (hooks `ui.render`).
    fn draws(&self) -> bool {
        self.shared
            .summaries
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|s| s.live && s.hooks("ui.render"))
    }

    /// The scope a session's draw runs in: its folder when it started here.
    fn scope_of(&self, session: Option<&str>) -> Scope {
        let Some(id) = session else {
            return Scope::default();
        };
        self.shared
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|s| s.session.as_deref() == Some(id))
            .cloned()
            .unwrap_or(Scope {
                session: Some(id.to_string()),
                cwd: None,
            })
    }

    /// Every site `surface` shows now: its panes, every started session's
    /// band and prompt hint, and the sites turns announced.
    fn wanted(&self, surface: &str, columns: Option<u64>) -> Vec<(Inst, Value, Option<String>)> {
        let mut out = Vec::new();
        for ((name, id), pane) in &self.ui.panes {
            let once = self.ui.person_opened.contains(&(name.clone(), id.clone()));
            if surface == "terminal" && !placed_on_terminal(columns, pane.asked, once) {
                continue;
            }
            let mut inst = Inst::new(surface, columns, "Pane", id);
            inst.owner = Some(name.clone());
            out.push((
                inst,
                pane_props(surface, columns, pane),
                pane.session.clone(),
            ));
        }
        let started: Vec<String> = self
            .shared
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|s| s.session.clone())
            .collect();
        for id in started {
            let working = self.ui.working.contains(&id);
            out.push((
                Inst::new(surface, columns, "AbovePrompt", &id),
                json!({
                    "hasSurvey": false,
                    "isWorking": working,
                    "maxRows": 6,
                    "bodyColumns": columns.unwrap_or(100).saturating_sub(4),
                    "scroll": 0,
                }),
                Some(id.clone()),
            ));
            out.push((
                Inst::new(surface, columns, "PromptHint", &id),
                json!({"isDraft": false, "isWorking": working, "hint": ""}),
                Some(id),
            ));
        }
        for ((component, request), (props, session)) in &self.ui.sites {
            out.push((
                Inst::new(surface, columns, component, request),
                props.clone(),
                session.clone(),
            ));
        }
        out
    }

    /// A client connected: its snapshot (`mod.list`, every status, every
    /// drawing of its surface at its width), then every site it shows
    /// drawn if it is not.
    pub(crate) fn ui_connect(&mut self, surface: &str, columns: Option<u64>) -> Vec<Value> {
        let columns = drawn_width(surface, columns);
        let out = self.snapshot(surface, columns);
        self.redraw_surface(surface, columns, false);
        out
    }

    /// What a client of `surface` at `columns` starts from.
    pub(crate) fn snapshot(&self, surface: &str, columns: Option<u64>) -> Vec<Value> {
        let columns = drawn_width(surface, columns);
        // `mod.reset` first: the client drops every drawing, status and
        // toast it holds, so a site closed while it lagged or was away
        // does not stay on its screen.
        let mut out = vec![
            json!({"event": "mod.reset", "data": {}}),
            json!({"event": "mod.list", "data": {"mods": self.infos()}}),
        ];
        for (name, (text, session)) in &self.state.status {
            out.push(json!({"event": "mod.status", "data": {"mod": name, "session": session, "text": text}}));
        }
        for (inst, d) in &self.ui.drawings {
            if inst.surface == surface
                && inst.columns == columns
                && let Some(tree) = &d.tree
            {
                out.push(json!({"event": "mod.ui", "data": ui_data(inst, d, Some(tree))}));
            }
        }
        out
    }

    /// Client `client` (on `surface`) is `columns` wide now: what it shows
    /// is drawn at that width, and sent to it alone.
    pub(crate) fn ui_resized(&mut self, client: u64, surface: &str, columns: Option<u64>) {
        let columns = drawn_width(surface, columns);
        self.prune_widths();
        self.redraw_surface(surface, columns, false);
        for frame in self.snapshot(surface, columns) {
            self.frame_to(client, &frame);
        }
    }

    /// Drops the drawings at a width no client draws at any more.
    pub(crate) fn prune_widths(&mut self) {
        let live = self.surfaces();
        let gone: Vec<Inst> = self
            .ui
            .drawings
            .keys()
            .filter(|i| !live.contains(&(i.surface.clone(), i.columns)))
            .cloned()
            .collect();
        for inst in gone {
            if let Some(old) = self.ui.drawings.remove(&inst) {
                self.forget_handles(&old.handles);
            }
            for readers in self.ui.subs.values_mut() {
                readers.remove(&inst);
            }
        }
    }

    /// Mod `name` is unloading (turned off, reloading, refused): its panes
    /// and drawings go from every client, their handles are let go, and
    /// its status line is cleared.
    pub(crate) fn drop_mod_ui(&mut self, name: &str) {
        self.ui.panes.retain(|(m, _), _| m != name);
        let gone: Vec<Inst> = self
            .ui
            .drawings
            .iter()
            .filter(|(i, d)| {
                d.mod_name.as_deref() == Some(name) || i.owner.as_deref() == Some(name)
            })
            .map(|(i, _)| i.clone())
            .collect();
        for inst in gone {
            if let Some(old) = self.ui.drawings.remove(&inst) {
                self.forget_handles(&old.handles);
                self.closed(&inst, Some(&old), old.session.as_deref());
            }
            for readers in self.ui.subs.values_mut() {
                readers.remove(&inst);
            }
        }
        if let Some((_, session)) = self.state.status.remove(name) {
            self.frame(
                "mod.status",
                json!({"mod": name, "session": session, "text": null}),
                None,
            );
        }
    }

    /// Draws every site `surface` shows; `force` draws one already drawn
    /// with the same props again.
    pub(crate) fn redraw_surface(&mut self, surface: &str, columns: Option<u64>, force: bool) {
        if !self.draws() {
            return;
        }
        for (inst, props, session) in self.wanted(surface, columns) {
            self.render(inst, props, columns, session, force);
        }
    }

    /// Draws every site on every connected surface.
    pub(crate) fn redraw_all(&mut self, force: bool) {
        self.prune_widths();
        for (surface, columns) in self.surfaces() {
            self.redraw_surface(&surface, columns, force);
        }
    }

    /// A turn announced a site (`ToolUse`, `ToolResult`, `InfoNotice`):
    /// drawn now on every connected surface and on any that connects.
    pub(crate) fn render_site(
        &mut self,
        component: &str,
        request: &str,
        props: Value,
        session: Option<String>,
    ) {
        if !self.draws() {
            return;
        }
        self.ui.sites.insert(
            (component.to_string(), request.to_string()),
            (props.clone(), session.clone()),
        );
        // A long session's sites: the oldest beyond 500 go.
        if self.ui.sites.len() > 500 {
            let first = self.ui.sites.keys().next().cloned();
            if let Some(k) = first {
                self.ui.sites.remove(&k);
            }
        }
        for (surface, columns) in self.surfaces() {
            let inst = Inst::new(&surface, columns, component, request);
            self.render(inst, props.clone(), columns, session.clone(), false);
        }
    }

    /// A session's turn began or ended: its band and hint draw again.
    pub(crate) fn set_working(&mut self, session: &str, working: bool) {
        if working {
            self.ui.working.insert(session.to_string());
        } else {
            self.ui.working.remove(session);
        }
        self.redraw_all(false);
    }

    /// Raises `ui.render` for `inst` unless it is drawn from these props at
    /// this width already (or `force`); a draw in flight is asked again.
    pub(crate) fn render(
        &mut self,
        inst: Inst,
        props: Value,
        width: Option<u64>,
        session: Option<String>,
        force: bool,
    ) {
        if !force
            && self
                .ui
                .drawings
                .get(&inst)
                .is_some_and(|d| d.props == props && d.width == width)
        {
            return;
        }
        if self.ui.pending.contains(&inst) {
            self.ui.again.insert(inst);
            return;
        }
        // A pane draws by its owner alone, while it is loaded.
        let select = match &inst.owner {
            Some(owner) => match self
                .mods
                .iter()
                .find(|m| &m.name == owner)
                .and_then(|m| m.env_id())
            {
                Some(env) => Select::Only(env),
                None => return,
            },
            None => Select::All,
        };
        // The element table for this surface and site, once: `ui.resolve`
        // hooks may narrow it, then the draw goes on.
        let pair = (inst.surface.clone(), inst.component.clone());
        if !self.ui.resolved.contains_key(&pair) {
            let table: Vec<String> = elements(&pair.0).iter().map(|e| e.to_string()).collect();
            self.ui.resolved.insert(pair.clone(), table.clone());
            self.ui.pending.insert(inst.clone());
            let scope = self.scope_of(session.as_deref());
            self.start(
                "ui.resolve",
                json!({"surface": pair.0, "component": pair.1, "elements": table}),
                scope,
                None,
                json!({"plugin": "engine", "tier": "core"}),
                Core::Fixed(json!({"elements": table})),
                Done::Then(Box::new(move |engine, result| {
                    if let Ok(answer) = result
                        && let Some(list) = answer["elements"].as_array()
                    {
                        let kept: Vec<String> = table
                            .iter()
                            .filter(|e| list.iter().any(|l| l == e.as_str()))
                            .cloned()
                            .collect();
                        engine.ui.resolved.insert(pair, kept);
                    }
                    engine.ui.pending.remove(&inst);
                    engine.render(inst, props, width, session, true);
                })),
                Select::All,
            );
            return;
        }
        self.ui.pending.insert(inst.clone());
        for readers in self.ui.subs.values_mut() {
            readers.remove(&inst);
        }
        // The viewport only where it was measured: a terminal's width (its
        // rows are not known here); the desktop sends none.
        let mut e = json!({
            "component": inst.component,
            "requestId": inst.request,
            "surface": inst.surface,
            "props": props,
        });
        if let Some(columns) = width {
            e["viewport"] = json!({"columns": columns, "isFullscreen": inst.surface == "terminal"});
        }
        let scope = self.scope_of(session.as_deref());
        self.ui.next_inst = Some(inst.clone());
        self.start(
            "ui.render",
            e,
            scope,
            None,
            json!({"plugin": "engine", "tier": "core"}),
            Core::Fixed(json!({"type": "engine", "ref": inst.request})),
            Done::Then(Box::new(move |engine, result| {
                engine.drawn(inst, props, width, session, result);
            })),
            select,
        );
        self.ui.next_inst = None;
    }

    /// A `ui.render` dispatch ended: a mod's tree is checked and sent, a
    /// refused one reported and the engine's own drawing kept.
    fn drawn(
        &mut self,
        inst: Inst,
        props: Value,
        width: Option<u64>,
        session: Option<String>,
        result: Result<Value, String>,
    ) {
        self.ui.pending.remove(&inst);
        let by = self.ui.last_drawn.take();
        let old = self.ui.drawings.remove(&inst);
        if let Some(old) = &old {
            self.forget_handles(&old.handles);
        }
        let (surface, component, request) = (
            inst.surface.clone(),
            inst.component.clone(),
            inst.request.clone(),
        );
        let mut drawing = Drawing {
            mod_name: None,
            props: props.clone(),
            width,
            tree: None,
            session: session.clone(),
            handles: Vec::new(),
        };
        let tree = result
            .ok()
            .filter(|t| t["type"].as_str().is_some_and(|k| k != "engine"));
        // Every function the tree carried has a handle in the mod; those
        // the checked tree does not keep (a refused tree, an unknown prop)
        // are let go now.
        let made: Vec<u64> = tree.as_ref().map(handles_in).unwrap_or_default();
        let by_env = by.as_ref().map(|(_, env)| *env);
        match (tree, by) {
            (Some(tree), Some((name, env))) => match check_within(
                &tree,
                &surface,
                &name,
                self.ui
                    .resolved
                    .get(&(surface.clone(), component.clone()))
                    .map(Vec::as_slice),
            ) {
                Ok(checked) => {
                    drawing.mod_name = Some(name.clone());
                    drawing.handles = checked.handles.iter().map(|h| (env, *h)).collect();
                    drawing.tree = Some(checked.tree.clone());
                    let unused: Vec<(u64, u64)> = made
                        .iter()
                        .filter(|h| !checked.handles.contains(h))
                        .map(|h| (env, *h))
                        .collect();
                    self.forget_handles(&unused);
                    self.frame(
                        "mod.ui",
                        ui_data(&inst, &drawing, Some(&checked.tree)),
                        Some(&surface),
                    );
                }
                Err(reason) => {
                    let unused: Vec<(u64, u64)> = made.iter().map(|h| (env, *h)).collect();
                    self.forget_handles(&unused);
                    let ends = match component.as_str() {
                        "AbovePrompt" => "nothing was drawn",
                        "Pane" => "the pane was closed",
                        _ => "the engine drew its own",
                    };
                    self.notice(
                        &name,
                        session.as_deref(),
                        format!("{name}: ui.render ({component}) refused: {reason}; {ends}"),
                    );
                    self.start(
                        "ui.fault",
                        json!({"plugin": name, "component": component, "requestId": request, "surface": surface, "reason": reason}),
                        self.scope_of(session.as_deref()),
                        None,
                        json!({"plugin": "engine", "tier": "core"}),
                        Core::Fixed(json!({})),
                        Done::Then(Box::new(|_, _| {})),
                        Select::All,
                    );
                    self.closed(&inst, old.as_ref(), session.as_deref());
                }
            },
            _ => {
                if let Some(env) = by_env {
                    let unused: Vec<(u64, u64)> = made.iter().map(|h| (env, *h)).collect();
                    self.forget_handles(&unused);
                }
                self.closed(&inst, old.as_ref(), session.as_deref());
            }
        }
        self.ui.drawings.insert(inst.clone(), drawing);
        if self.ui.again.remove(&inst) {
            let (props, width, session) = self
                .ui
                .drawings
                .get(&inst)
                .map(|d| (d.props.clone(), d.width, d.session.clone()))
                .unwrap_or((Value::Null, None, None));
            self.render(inst, props, width, session, true);
        }
    }

    /// Tells the clients a site holds no tree of a mod's any more.
    fn closed(&self, inst: &Inst, old: Option<&Drawing>, session: Option<&str>) {
        let Some(old) = old.filter(|o| o.tree.is_some()) else {
            return;
        };
        let mut data = ui_data(inst, old, None);
        data["session"] = json!(session);
        data["closed"] = json!(true);
        self.frame("mod.ui", data, Some(&inst.surface));
    }

    /// Lets go of the handler functions a replaced drawing named.
    fn forget_handles(&mut self, handles: &[(u64, u64)]) {
        for (env, handle) in handles {
            let Some(m) = self.mods.iter().find(|m| m.env_id() == Some(*env)) else {
                continue;
            };
            if let Some(e) = m.env.as_ref() {
                let deadline = Instant::now() + e.budget();
                let _ = e.enter(Caller::Env(*env), deadline, |_ctx, internal| {
                    let forget: rquickjs::Function = internal.get("forget")?;
                    forget.call::<_, ()>(("handle", *handle as f64))
                });
            }
        }
    }

    /// `$.state` value `key` was written: every site that read it while
    /// drawing draws again.
    pub(crate) fn state_written(&mut self, key: &(String, String, Option<String>)) {
        let Some(readers) = self.ui.subs.remove(key) else {
            return;
        };
        for inst in readers {
            if let Some(d) = self.ui.drawings.get(&inst) {
                let (props, width, session) = (d.props.clone(), d.width, d.session.clone());
                self.render(inst, props, width, session, true);
            }
        }
    }

    /// Whether the invocation behind `owner` runs in answer to the
    /// person's own input (a command they ran, a press).
    pub(crate) fn asked(&self, owner: Caller) -> bool {
        let Caller::Inv(inv) = owner else {
            return false;
        };
        self.invs
            .get(&inv)
            .and_then(|i| self.disps.get(&i.did))
            .is_some_and(|d| d.asked)
    }

    /// The site the invocation behind `owner` draws, while it is a
    /// `ui.render` hook.
    pub(crate) fn drawing_for(&self, owner: Caller) -> Option<Inst> {
        let Caller::Inv(inv) = owner else {
            return None;
        };
        let this = self.invs.get(&inv)?;
        if this.event != "ui.render" {
            return None;
        }
        self.disps.get(&this.did).and_then(|d| d.inst.clone())
    }

    /// `$.ui.open({id, title})` for mod `name`: the pane drawn where it is
    /// placed; `{isPlaced}` or `{isPlaced: false, reason}`.
    pub(crate) fn ui_open(
        &mut self,
        name: &str,
        e: &Value,
        owner: Caller,
        session: Option<String>,
    ) -> Result<Value, String> {
        let id = e["id"].as_str().ok_or("$.ui.open needs an id")?;
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "$.ui.open: {id:?} is not 1 to 64 letters, digits, `_` or `-`"
            ));
        }
        let open = self.ui.panes.keys().filter(|(m, _)| m == name).count();
        if open >= PANES_PER_MOD
            && !self
                .ui
                .panes
                .contains_key(&(name.to_string(), id.to_string()))
        {
            return Err(format!(
                "$.ui.open: a mod opens {PANES_PER_MOD} panes at most; close one first"
            ));
        }
        let asked = self.asked(owner);
        let key = (name.to_string(), id.to_string());
        if asked {
            self.ui.person_opened.insert(key.clone());
        }
        let once = self.ui.person_opened.contains(&key);
        let title = e["title"]
            .as_str()
            .unwrap_or(id)
            .chars()
            .take(200)
            .collect::<String>();
        let size = |k: &str| e[k].as_u64().filter(|n| *n > 0).map(|n| n.min(500));
        let pane = self.ui.panes.entry(key).or_insert(Pane {
            title: title.clone(),
            session: session.clone(),
            asked,
            focus: false,
            close_on_escape: false,
            hold_toasts: false,
            rows: None,
            columns: None,
        });
        pane.title = title;
        pane.asked |= asked;
        pane.focus = e["focus"] == true;
        pane.close_on_escape = e["closeOnEscape"] == true;
        pane.hold_toasts = e["holdToasts"] == true;
        pane.rows = size("rows");
        pane.columns = size("columns");
        let surfaces = self.surfaces();
        let mut placed = surfaces.is_empty();
        let mut narrowest: Option<u64> = None;
        for (surface, columns) in &surfaces {
            if surface == "terminal" && !placed_on_terminal(*columns, asked, once) {
                narrowest =
                    Some(narrowest.map_or(columns.unwrap_or(80), |n| n.min(columns.unwrap_or(80))));
                continue;
            }
            placed = true;
        }
        self.redraw_all(false);
        Ok(if placed {
            json!({"isPlaced": true})
        } else {
            let need = if once {
                REOPENED_COLUMNS
            } else {
                UNASKED_COLUMNS
            };
            json!({"isPlaced": false, "reason": format!(
                "the terminal is {} columns wide, and a pane opened unasked needs {need}",
                narrowest.unwrap_or(80)
            )})
        })
    }

    /// `$.ui.close({id})` for mod `name`: the pane goes from every client.
    pub(crate) fn ui_close(&mut self, name: &str, e: &Value) -> Result<Value, String> {
        let id = e["id"].as_str().ok_or("$.ui.close needs an id")?;
        self.close_pane(name, id);
        Ok(Value::Null)
    }

    /// Pane `id` of mod `name` goes from every client; whether it was open.
    pub(crate) fn close_pane(&mut self, name: &str, id: &str) -> bool {
        let open = self
            .ui
            .panes
            .remove(&(name.to_string(), id.to_string()))
            .is_some();
        let gone: Vec<Inst> = self
            .ui
            .drawings
            .keys()
            .filter(|i| {
                i.component == "Pane" && i.request == id && i.owner.as_deref() == Some(name)
            })
            .cloned()
            .collect();
        for inst in gone {
            if let Some(old) = self.ui.drawings.remove(&inst) {
                self.forget_handles(&old.handles);
                let mut data = ui_data(&inst, &old, None);
                data["mod"] = json!(name);
                data["closed"] = json!(true);
                self.frame("mod.ui", data, Some(&inst.surface));
            }
        }
        open
    }

    /// The person closes pane `id` of mod `name` (a client's close mark,
    /// Esc on a `closeOnEscape` pane): `ui.close` with `origin: person`,
    /// which a hook may refuse with `{deny}`; else the pane goes. 404 when
    /// the mod has no such pane.
    pub(crate) fn ui_person_close(
        &mut self,
        name: &str,
        body: &Value,
        done: Done,
    ) -> Result<(), (u16, String)> {
        let id = body["id"]
            .as_str()
            .ok_or((400, "id is required".to_string()))?
            .to_string();
        let key = (name.to_string(), id.clone());
        let Some(pane) = self.ui.panes.get(&key) else {
            return Err((404, format!("{name} has no pane {id}")));
        };
        let scope = self.scope_of(pane.session.as_deref());
        let name = name.to_string();
        self.start(
            "ui.close",
            json!({"plugin": name, "id": id, "origin": {"kind": "person"}}),
            scope,
            None,
            json!({"plugin": "engine", "tier": "core"}),
            Core::Fixed(json!({"value": null})),
            Done::Then(Box::new(move |engine, result| {
                let refused = result
                    .as_ref()
                    .is_ok_and(|v| v.get("deny").and_then(Value::as_str).is_some());
                if !refused {
                    engine.close_pane(&name, &id);
                }
                match done {
                    Done::Then(then) => then(engine, result),
                    Done::Caller(tx) => drop(tx),
                }
            })),
            Select::All,
        );
        Ok(())
    }

    /// `$.ui.panes()` for mod `name`.
    pub(crate) fn ui_panes(&self, name: &str) -> Value {
        let surfaces = self.surfaces();
        let rows: Vec<Value> = self
            .ui
            .panes
            .iter()
            .filter(|((m, _), _)| m == name)
            .map(|((_, id), pane)| {
                let shown = self.ui.drawings.iter().any(|(i, d)| {
                    i.component == "Pane"
                        && &i.request == id
                        && i.owner.as_deref() == Some(name)
                        && d.tree.is_some()
                });
                let once = self.ui.person_opened.contains(&(name.to_string(), id.clone()));
                let placed = surfaces.is_empty()
                    || surfaces.iter().any(|(s, c)| s != "terminal" || placed_on_terminal(*c, pane.asked, once));
                json!({"id": id, "title": pane.title, "isShown": shown, "isFocused": false, "isPlaced": placed})
            })
            .collect();
        json!(rows)
    }

    /// The panes `GET /mods` lists for mod `name`.
    pub(crate) fn pane_rows(&self, name: &str) -> Vec<Value> {
        self.ui_panes(name)
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|p| json!({"id": p["id"], "title": p["title"], "isShown": p["isShown"]}))
            .collect()
    }

    /// `POST /mods/{name}/ui/{kind}`: `element` a handle of mod `name`'s
    /// drawing for `request`; raises `ui.<kind>` (origin the person), whose
    /// core runs the function. `Err((status, reason))` when nothing holds
    /// it.
    pub(crate) fn ui_event(
        &mut self,
        name: &str,
        kind: &str,
        body: &Value,
        done: Done,
    ) -> Result<(), (u16, String)> {
        let request = body["requestId"]
            .as_str()
            .ok_or((400, "requestId is required".to_string()))?;
        let element = body["element"]
            .as_u64()
            .or_else(|| body["element"].as_str().and_then(|s| s.parse().ok()))
            .ok_or((
                400,
                "element is required (a handle the tree named)".to_string(),
            ))?;
        let surface = body["surface"].as_str();
        let live = |env: u64| self.mods.iter().any(|m| m.env_id() == Some(env));
        let found = self.ui.drawings.iter().find(|(i, d)| {
            i.request == request
                && surface.is_none_or(|want| want == i.surface)
                && d.mod_name.as_deref() == Some(name)
                && d.handles.iter().any(|(env, h)| *h == element && live(*env))
        });
        let Some((inst, d)) = found else {
            return Err((
                404,
                format!("no drawing of {name} for {request} holds element {element}"),
            ));
        };
        let env = d
            .handles
            .iter()
            .find(|(_, h)| *h == element)
            .map(|(e, _)| *e)
            .expect("found above");
        let (s, component, session) = (
            inst.surface.clone(),
            inst.component.clone(),
            d.session.clone(),
        );
        if kind == "input" && !matches!(body["kind"].as_str(), Some("change" | "submit")) {
            return Err((400, "an input's kind is change or submit".to_string()));
        }
        // The event runs only the kind of function its prop holds: a press
        // an `onPress` or `onLinkPress`, an input's change an `onInput` and
        // its submit an `onSubmit`, a select an `onSelect`; an input's and
        // a select's value is a string.
        let prop = d.tree.as_ref().and_then(|t| handle_prop(t, element));
        if !prop.is_some_and(|p| props_for(kind, body["kind"].as_str()).contains(&p)) {
            return Err((
                400,
                format!(
                    "element {element} is {}, which a {kind} does not run",
                    prop.unwrap_or("no function prop")
                ),
            ));
        }
        if matches!(kind, "input" | "select") && !body["value"].is_string() {
            return Err((400, format!("a {kind}'s value is a string")));
        }
        // A press's `value` is a link's address: one the element holds (a
        // Link's `href`, a link in a Markdown's `source`), within bounds.
        if kind == "press" && !body["value"].is_null() {
            let href = body["value"].as_str().unwrap_or_default();
            let holder = d.tree.as_ref().and_then(|t| holding(t, element));
            let held = holder.is_some_and(|n| {
                n["props"]["href"].as_str() == Some(href)
                    || markdown_source(n)
                        .is_some_and(|src| markdown_links(&src).iter().any(|l| l == href))
            });
            if !body["value"].is_string()
                || href.chars().count() > MAX_HREF
                || !LINK_SCHEMES
                    .iter()
                    .any(|sch| href.to_ascii_lowercase().starts_with(sch))
                || !held
            {
                return Err((
                    400,
                    format!(
                        "a press's value is a link address element {element} holds, at most {MAX_HREF} characters"
                    ),
                ));
            }
        }
        let mut e = json!({
            "plugin": name, "element": element, "component": component,
            "requestId": request, "surface": s, "origin": {"kind": "person"},
        });
        let arg = match kind {
            // A Link's press carries its address.
            "press" if !body["value"].is_null() => {
                e["value"] = body["value"].clone();
                Some(json!({"value": body["value"]}).to_string())
            }
            "press" => None,
            "input" => {
                e["kind"] = json!(body["kind"].as_str().unwrap_or("change"));
                e["value"] = body["value"].clone();
                Some(json!({"value": body["value"]}).to_string())
            }
            _ => {
                e["value"] = body["value"].clone();
                Some(json!({"value": body["value"]}).to_string())
            }
        };
        let scope = self.scope_of(session.as_deref());
        self.start(
            &format!("ui.{kind}"),
            e,
            scope,
            None,
            json!({"plugin": "engine", "tier": "core"}),
            Core::Run {
                env,
                kind: "handle",
                id: element,
                arg,
            },
            done,
            Select::All,
        );
        Ok(())
    }

    /// The surface a new session starts on: the terminal when only
    /// terminals are connected, else the desktop.
    pub(crate) fn client_surface(shared: &super::Shared) -> &'static str {
        let clients = shared.clients.lock().unwrap_or_else(|p| p.into_inner());
        if !clients.is_empty() && clients.values().all(|c| c.surface == "terminal") {
            "terminal"
        } else {
            "desktop"
        }
    }
}

/// The width a client of `surface` is drawn at: a terminal's columns (80
/// when it said none), the desktop at none.
fn drawn_width(surface: &str, columns: Option<u64>) -> Option<u64> {
    (surface == "terminal").then(|| columns.unwrap_or(80))
}

/// The terminal's docked pane width at `columns` (the terminal client's
/// twin is `tui::mods::dock_width`, which draws what this lays out): the
/// pane's own request
/// when it made one (20 at least, half the terminal at most), else a third
/// and 40 at least.
pub fn dock_columns(columns: u64, asked: Option<u64>) -> u64 {
    match asked {
        Some(want) => want.clamp(20, (columns / 2).max(20)),
        None => (columns / 3).max(40),
    }
}

/// A pane's props on `surface`: where it sits, its body's columns, and
/// what it asked for (`focus`, `closeOnEscape`, `holdToasts`, `rows`,
/// `columns`).
fn pane_props(surface: &str, columns: Option<u64>, pane: &Pane) -> Value {
    let (placement, body) = match (surface, columns) {
        ("terminal", Some(c)) if c >= REOPENED_COLUMNS => {
            ("dock", dock_columns(c, pane.columns).saturating_sub(2))
        }
        ("terminal", c) => ("inline", c.unwrap_or(80).saturating_sub(4)),
        _ => ("dock", pane.columns.unwrap_or(48)),
    };
    json!({
        "title": pane.title, "bodyColumns": body, "placement": placement, "scroll": 0,
        "focus": pane.focus, "closeOnEscape": pane.close_on_escape,
        "holdToasts": pane.hold_toasts, "rows": pane.rows, "columns": pane.columns,
    })
}

/// A `mod.ui` frame's data for `inst` drawn as `d`, its tree `tree`.
fn ui_data(inst: &Inst, d: &Drawing, tree: Option<&Value>) -> Value {
    json!({
        "mod": d.mod_name.as_deref().or(inst.owner.as_deref()), "component": inst.component,
        "requestId": inst.request, "surface": inst.surface, "columns": inst.columns,
        "session": d.session, "props": d.props, "tree": tree,
    })
}

/// Every handle (`{__handle}`) a mod's answer carries, anywhere in it.
fn handles_in(tree: &Value) -> Vec<u64> {
    let mut out = Vec::new();
    let mut stack = vec![tree];
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(map) => {
                if let Some(h) = map.get("__handle").and_then(Value::as_u64) {
                    out.push(h);
                }
                stack.extend(map.values());
            }
            Value::Array(list) => stack.extend(list.iter()),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(kind: &str, props: Value, children: Vec<Value>) -> Value {
        json!({"type": kind, "props": props, "children": children})
    }

    #[test]
    fn a_valid_tree_keeps_its_props_drops_unknown_ones_and_carries_handles() {
        let tree = el(
            "Box",
            json!({"flexDirection": "column", "onClick": "x", "gap": 1}),
            vec![
                el(
                    "Text",
                    json!({"dimColor": true}),
                    vec![json!("Last turn: "), json!(3), json!("s")],
                ),
                el(
                    "Button",
                    json!({"key": "hide", "label": "Hide", "onPress": {"__handle": 7}}),
                    vec![],
                ),
            ],
        );
        let checked = check(&tree, "terminal", "band").unwrap();
        assert_eq!(checked.handles, vec![7]);
        assert_eq!(
            checked.tree["props"],
            json!({"flexDirection": "column", "gap": 1})
        );
        assert_eq!(
            checked.tree["children"][0]["children"],
            json!(["Last turn: ", "3", "s"])
        );
        assert_eq!(
            checked.tree["children"][1]["props"]["onPress"],
            json!({"mod": "band", "handle": 7})
        );
    }

    #[test]
    fn what_the_surface_lacks_or_a_misplaced_child_refuses_the_tree() {
        let input = el("Input", json!({"key": "q"}), vec![]);
        assert!(check(&input, "desktop", "m").is_ok());
        let err = check(&input, "mobile", "m").unwrap_err();
        assert!(err.contains("has no element for"), "{err}");
        let svg = el("Svg", json!({}), vec![]);
        assert!(check(&svg, "desktop", "m").unwrap_err().contains("Svg"));
        let bare = el("Box", json!({}), vec![json!("loose text")]);
        assert!(
            check(&bare, "desktop", "m")
                .unwrap_err()
                .contains("inside a Text")
        );
        let leaf = el(
            "Button",
            json!({"label": "x"}),
            vec![el("Text", json!({}), vec![])],
        );
        assert!(check(&leaf, "desktop", "m").is_err());
        let wrong = el("Box", json!({"flexDirection": "sideways"}), vec![]);
        assert!(
            check(&wrong, "desktop", "m")
                .unwrap_err()
                .contains("flexDirection")
        );
        let handler = el(
            "Button",
            json!({"label": "x", "onPress": "not a function"}),
            vec![],
        );
        assert!(
            check(&handler, "desktop", "m")
                .unwrap_err()
                .contains("a function")
        );
    }

    #[test]
    fn depth_elements_and_text_are_capped_and_every_string_counts() {
        // 32 levels below the root draw; 33 refuse.
        let mut deep = el("Text", json!({}), vec![json!("x")]);
        for _ in 0..32 {
            deep = el("Box", json!({}), vec![deep]);
        }
        assert!(check(&deep, "desktop", "m").is_err());
        let mut fits = el("Text", json!({}), vec![json!("x")]);
        for _ in 0..31 {
            fits = el("Box", json!({}), vec![fits]);
        }
        assert!(check(&fits, "desktop", "m").is_ok());
        // 10,000 elements draw; one more refuses.
        let many = |n: usize| {
            el(
                "Box",
                json!({}),
                (0..n - 1).map(|_| el("Box", json!({}), vec![])).collect(),
            )
        };
        assert!(check(&many(10_000), "desktop", "m").is_ok());
        let err = check(&many(10_001), "desktop", "m").unwrap_err();
        assert!(err.contains("10000 elements"), "{err}");
        // 100,000 characters in all: a prop, an option and a child count
        // alike, and nothing is cut.
        let big = "y".repeat(100_000);
        let code = el("Code", json!({"source": big}), vec![]);
        let checked = check(&code, "desktop", "m").unwrap();
        assert_eq!(
            checked.tree["props"]["source"].as_str().unwrap().len(),
            100_000
        );
        let over = el(
            "Box",
            json!({}),
            vec![
                el("Code", json!({"source": big}), vec![]),
                el("Text", json!({}), vec![json!("z")]),
            ],
        );
        assert!(
            check(&over, "desktop", "m")
                .unwrap_err()
                .contains("100000 characters")
        );
        let options = el(
            "Select",
            json!({"options": [{"value": "a", "label": "y".repeat(100_000)}]}),
            vec![],
        );
        assert!(check(&options, "desktop", "m").is_err());
        let label = el("Button", json!({"label": "y".repeat(100_001)}), vec![]);
        assert!(check(&label, "desktop", "m").is_err());
    }

    #[test]
    fn empty_and_number_children_count_toward_the_caps() {
        let empties = el("Text", json!({}), vec![json!(""); 10_000]);
        let err = check(&empties, "desktop", "m").unwrap_err();
        assert!(err.contains("10000 elements"), "{err}");
        let numbers = el("Text", json!({}), vec![json!(123_456_789_012u64); 9_500]);
        let err = check(&numbers, "desktop", "m").unwrap_err();
        assert!(err.contains("100000 characters"), "{err}");
    }

    #[test]
    fn a_markdown_sources_links_are_read_as_the_renderers_read_them() {
        let src = "See [docs](https://a.test/d) and [b](<https://b.test/x>) and [c](https://c.test \"Title\").\nNot `[x](https://code.test)` here.\n```sh\n[f](https://fenced.test)\n```\n[e](https://e.test)\n[`npm`](https://npm.test/x) [u](https://u.test/_draft_/) [c](https://c.test/`y`)";
        assert_eq!(
            markdown_links(src),
            vec![
                "https://a.test/d",
                "https://b.test/x",
                "https://c.test",
                "https://e.test",
                "https://npm.test/x",
                "https://u.test/_draft_/"
            ]
        );
        // A Markdown with no `source` is read from its string children.
        let node = el(
            "Markdown",
            json!({}),
            vec![json!("[k](https://"), json!("kid.test)")],
        );
        assert_eq!(
            markdown_source(&node).as_deref(),
            Some("[k](https://kid.test)")
        );
    }

    #[test]
    fn a_link_opens_the_web_or_mail_only_and_names_its_label() {
        let link = |href: &str| el("Link", json!({"href": href, "label": "here"}), vec![]);
        let checked = check(&link("https://example.test/a"), "desktop", "m").unwrap();
        assert_eq!(checked.tree["props"]["label"], "here");
        assert!(check(&link("mailto:a@example.test"), "desktop", "m").is_ok());
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "C:/x", "/etc"] {
            let err = check(&link(bad), "desktop", "m").unwrap_err();
            assert!(err.contains("https, http or mailto"), "{bad}: {err}");
        }
        // `url` is no Link prop: dropped.
        let tree = el("Link", json!({"url": "https://x.test"}), vec![json!("x")]);
        assert!(
            check(&tree, "desktop", "m").unwrap().tree["props"]
                .get("url")
                .is_none()
        );
    }

    #[test]
    fn every_handle_a_tree_carries_is_found_for_letting_go() {
        let tree = json!({"type": "Box", "props": {"onClick": {"__handle": 3}}, "children": [
            {"type": "Button", "props": {"label": "x", "onPress": {"__handle": 4}}, "children": []}]});
        let mut found = handles_in(&tree);
        found.sort();
        assert_eq!(found, vec![3, 4]);
        // The checked tree keeps 4 alone: 3 is the one to let go.
        assert_eq!(check(&tree, "desktop", "m").unwrap().handles, vec![4]);
    }

    #[test]
    fn a_fragment_is_a_column_box() {
        let tree = el(
            "Fragment",
            json!({}),
            vec![el("Text", json!({}), vec![json!("a")])],
        );
        let checked = check(&tree, "desktop", "m").unwrap();
        assert_eq!(checked.tree["type"], "Box");
        assert_eq!(checked.tree["props"]["flexDirection"], "column");
    }
}

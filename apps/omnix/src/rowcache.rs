//! What a session's row reads from its log, folded one
//! item at a time and kept per session with the log's length and mtime it
//! was built from, so `GET /sessions`, the firehose's `session.list` and
//! every `notify` read only what was appended since, never the whole log
//! again. The cache is written to `<home>/runs/index.jsonl` whenever it
//! changed, so a restarted server lists every session without opening a
//! log whose length and mtime still match.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use omnix::log;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// How many characters of the first message a row's title shows.
const TITLE_CHARS: usize = 60;

/// The persisted cache, one line per session, beside the run folders.
pub const INDEX_FILE: &str = "index.jsonl";

/// Everything a row derives from the log, kept as running sums and the
/// positions of the items it compares, so one more item updates it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Fold {
    /// Lines folded, the header included; positions below count them.
    lines: usize,
    capability: Option<String>,
    started_at: Option<String>,
    /// The last `route` item's data.
    route: Option<Value>,
    /// The sums over `usage` items after the last `fork` item.
    own_cost: Option<f64>,
    own_tokens: u64,
    own_cache_read: u64,
    /// The last `usage` item's input and cache read,
    /// the size of the transcript its turn sent.
    #[serde(default)]
    last_input: u64,
    #[serde(default)]
    last_cache: u64,
    turns: usize,
    tool_calls: usize,
    user_seen: bool,
    /// The first `user` item's first line, cut to what the title uses
    /// (`session.rs`'s `session_title`: 60 characters, and whether more
    /// follow).
    first_user: Option<String>,
    /// The first `session` item's data.
    session: Option<Value>,
    asked: Option<usize>,
    settled: Option<usize>,
    rate_limits: Map<String, Value>,
    /// Whether the last item that can end a turn's state is a `turn.done`
    /// that ended in an error or a refusal.
    failed: bool,
    /// The last `turn.done` or `fork` item.
    boundary: Option<usize>,
    /// The first `user` item after `boundary`.
    turn_user: Option<usize>,
    last_user: Option<usize>,
    last_call: Option<(usize, Option<String>)>,
    last_done_ts: Option<String>,
    /// The `seq` of the last `turn.done` or
    /// `approval.needed`, what a client must have read for the row to
    /// read as read.
    attention: Option<u64>,
    /// The last `turn.waiting`'s `until`, cleared by the
    /// `turn.resumed` or `turn.done` after it.
    waiting: Option<i64>,
}

impl Fold {
    /// A fold over `items` from the start, the header first.
    #[cfg(test)]
    pub fn of(items: &[Value]) -> Fold {
        let mut fold = Fold::default();
        for item in items {
            fold.apply(item);
        }
        fold
    }

    pub fn apply(&mut self, item: &Value) {
        let at = self.lines;
        self.lines += 1;
        if at == 0 {
            self.capability = item["capability"].as_str().map(String::from);
            self.started_at = item["started_at"].as_str().map(String::from);
        }
        let kind = item["item"].as_str().unwrap_or_default();
        let data = &item["data"];
        match kind {
            "route" => self.route = Some(data.clone()),
            "fork" => {
                self.own_cost = None;
                self.own_tokens = 0;
                self.own_cache_read = 0;
            }
            "usage" => {
                if let Some(cost) = data["cost_usd"].as_f64() {
                    self.own_cost = Some(self.own_cost.unwrap_or(0.0) + cost);
                }
                self.own_tokens += crate::session::usage_tokens(data);
                self.own_cache_read += data["cache_read"].as_u64().unwrap_or(0);
                // A goal judge's or a handoff's usage is not the turn's.
                if data["kind"].is_null() {
                    self.last_input = data["input"].as_u64().unwrap_or(0);
                    self.last_cache = data["cache_read"].as_u64().unwrap_or(0);
                }
            }
            "turn.done" => {
                self.turns += 1;
                self.last_done_ts = data["ts"].as_str().map(String::from);
            }
            "tool.call" => {
                self.tool_calls += 1;
                self.last_call = Some((at, data["name"].as_str().map(String::from)));
            }
            "user" => {
                if !self.user_seen {
                    self.user_seen = true;
                    self.first_user = data["text"].as_str().map(|text| {
                        let line = text.lines().next().unwrap_or("").trim();
                        line.chars().take(TITLE_CHARS + 1).collect()
                    });
                }
                self.last_user = Some(at);
                self.turn_user.get_or_insert(at);
            }
            "session" if self.session.is_none() => self.session = Some(data.clone()),
            "rate_limit" => {
                if let Some(provider) = data["provider"].as_str() {
                    self.rate_limits.insert(provider.to_string(), data.clone());
                }
            }
            "approval.needed" => self.asked = Some(at),
            "turn.waiting" => self.waiting = data["until"].as_i64(),
            _ => {}
        }
        if matches!(kind, "turn.done" | "approval.needed") {
            self.attention = item["seq"].as_u64().or(self.attention);
        }
        if matches!(kind, "turn.resumed" | "turn.done" | "fork") {
            self.waiting = None;
        }
        if matches!(kind, "decision" | "turn.done" | "fork")
            || (kind == "error" && data["hook"] != true && data["notice"] != true)
        {
            self.settled = Some(at);
        }
        if matches!(kind, "turn.done" | "fork") {
            self.boundary = Some(at);
            self.turn_user = None;
        }
        if omnix::plugin::kind_owner(kind).is_none()
            && !matches!(
                kind,
                "checkpoint"
                    | "checkpoint.files"
                    | "undo"
                    | "redo"
                    | "session.tools"
                    | "session.agent"
                    | "shell"
                    | "best_of"
                    | "best_of.result"
            )
        {
            self.failed = kind == "turn.done"
                && matches!(data["stop"]["reason"].as_str(), Some("error" | "refusal"));
        }
    }

    /// `session_awaiting` over the folded items.
    pub fn awaiting(&self) -> bool {
        self.asked
            .is_some_and(|asked| self.settled.is_none_or(|settled| settled < asked))
    }

    /// `session_state` over the folded items; `waiting`
    /// while a running turn waits out a usage limit.
    pub fn state(&self, running: bool, awaiting: bool) -> &'static str {
        if running && self.waiting.is_some() {
            "waiting"
        } else if running {
            "running"
        } else if awaiting {
            "awaiting"
        } else if self.failed {
            "error"
        } else if self.turns > 0 {
            "done"
        } else {
            "idle"
        }
    }

    /// A row's `activity` (`docs/omnix.md` 4.16): the last `tool.call` name
    /// since the current turn's own `user` item (`session.rs`'s
    /// `turn_start`) while running, `"thinking"` while running with no call
    /// yet, `"waiting on you"` while awaiting, `None` otherwise.
    pub fn activity(&self, running: bool, awaiting: bool) -> Option<String> {
        if awaiting {
            return Some("waiting on you".to_string());
        }
        if !running {
            return None;
        }
        if self.waiting.is_some() {
            return Some("waiting for the usage limit".to_string());
        }
        let start = self.turn_user.or(self.last_user).unwrap_or(0);
        match &self.last_call {
            Some((at, name)) if *at >= start => name.clone(),
            _ => Some("thinking".to_string()),
        }
    }

    pub fn has_header(&self) -> bool {
        self.lines > 0
    }

    pub fn session(&self) -> Option<&Value> {
        self.session.as_ref()
    }

    pub fn route(&self) -> Option<&Value> {
        self.route.as_ref()
    }

    pub fn first_user(&self) -> Option<&str> {
        self.first_user.as_deref()
    }

    /// The row's fields that come from the log alone.
    pub fn fields(&self) -> Value {
        let route = |key: &str| self.route.as_ref().and_then(|r| r[key].as_str());
        json!({
            "capability": self.capability.as_deref().unwrap_or("?"),
            "started_at": self.started_at.as_deref().unwrap_or("?"),
            "model": route("model"),
            "provider": route("provider"),
            "effort": route("effort"),
            "tokens": self.own_tokens,
            "cache_read": self.own_cache_read,
            "tool_calls": self.tool_calls,
            "turns": self.turns,
            "cost_usd": self.own_cost,
            "rate_limits": self.rate_limits,
        })
    }

    /// The last turn usage item's `input` and `cache_read`.
    pub fn last_usage(&self) -> (u64, u64) {
        (self.last_input, self.last_cache)
    }

    pub fn last_done_ts(&self) -> Option<&str> {
        self.last_done_ts.as_deref()
    }

    /// The header's `started_at`, unix seconds as written.
    pub fn started_at(&self) -> Option<&str> {
        self.started_at.as_deref()
    }

    /// The `seq` a client must have read for the row to read as read.
    pub fn attention(&self) -> Option<u64> {
        self.attention
    }

    /// When the turn's usage limit wait ends, while it waits.
    pub fn waiting(&self) -> Option<i64> {
        self.waiting
    }
}

/// One session's cached fold, with the log's length and mtime it matches
/// and the byte offset just past the last whole line folded.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub len: u64,
    pub mtime: u128,
    pub offset: u64,
    pub fold: Fold,
    /// The title file's text when the entry was last brought up to date.
    pub title: Option<String>,
    /// Each item's `seq` and the byte offset its line starts at, complete
    /// only when `indexed`: an entry read back from the index file starts
    /// without one and gets it the first time a reader asks for an offset.
    #[serde(skip)]
    pub index: Vec<(u64, u64)>,
    #[serde(skip)]
    pub indexed: bool,
}

impl Entry {
    /// Where the first item above `after` starts, or the end of the last
    /// whole line when there is none; `None` without a complete index.
    pub fn offset_after(&self, after: u64) -> Option<u64> {
        if !self.indexed {
            return None;
        }
        let at = self.index.partition_point(|(seq, _)| *seq <= after);
        Some(
            self.index
                .get(at)
                .map_or(self.offset, |(_, offset)| *offset),
        )
    }
}

/// A log's length and mtime in nanoseconds, `None` when it cannot be read.
pub fn stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), mtime))
}

/// `entry` brought up to `dir`'s log as it is now: unchanged when the
/// length and mtime match, extended from its offset when the log only
/// grew, rebuilt otherwise. `None` when the log cannot be read, has no
/// header, or holds a whole line that does not parse (the row is then
/// absent, as `log::read`'s error made it before the cache). `title` reads
/// the title file, called only when the log changed.
pub fn refresh(
    entry: Option<Entry>,
    dir: &Path,
    title: impl FnOnce() -> Option<String>,
) -> Option<Entry> {
    let (len, mtime) = stamp(&dir.join(log::FILE_NAME))?;
    let mut entry = match entry {
        Some(e) if e.len == len && e.mtime == mtime => return Some(e),
        Some(e) if len > e.len && e.offset <= e.len => e,
        _ => Entry {
            indexed: true,
            ..Entry::default()
        },
    };
    let (items, offset, skipped) = log::read_from_at(dir, entry.offset).ok()?;
    if skipped > 0 {
        return None;
    }
    for (at, item) in &items {
        entry.fold.apply(item);
        if let Some(seq) = item["item"]
            .is_string()
            .then(|| item["seq"].as_u64())
            .flatten()
        {
            entry.index.push((seq, *at));
        }
    }
    entry.offset = offset;
    entry.len = len;
    entry.mtime = mtime;
    entry.title = title();
    entry.fold.has_header().then_some(entry)
}

/// The persisted entries, keyed by session id: empty when the file is
/// missing; a line that does not parse, or names a session whose folder is
/// gone, is left out. Each kept entry is checked against its log's length
/// and mtime the first time its row is read (`refresh`).
pub fn load(runs: &Path) -> HashMap<String, Entry> {
    let Ok(text) = std::fs::read_to_string(runs.join(INDEX_FILE)) else {
        return HashMap::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<(String, Entry)>(line).ok())
        .filter(|(id, _)| runs.join(id).is_dir())
        .collect()
}

/// Writes every entry to the index, whole, through a temporary file
/// renamed over it, so a reader never sees half of one.
pub fn save(runs: &Path, entries: &HashMap<String, Entry>) -> std::io::Result<()> {
    if !runs.is_dir() {
        return Ok(());
    }
    let mut text = String::new();
    for (id, entry) in entries {
        if let Ok(line) = serde_json::to_string(&(id, entry)) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let tmp: PathBuf = runs.join(format!("{INDEX_FILE}.{}.tmp", crate::ids::new_run_id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, runs.join(INDEX_FILE)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_goal_or_handoff_usage_after_the_turn_keeps_the_turns_size() {
        let fold = Fold::of(&[
            json!({"item": "usage", "data": {"input": 10, "cache_read": 80_000}}),
            json!({"item": "usage", "data": {"input": 3, "cache_read": 0, "kind": "goal"}}),
            json!({"item": "usage", "data": {"input": 2, "cache_read": 0, "kind": "handoff"}}),
        ]);
        assert_eq!(fold.last_usage(), (10, 80_000));
    }
}

//! Full text search over every session's log with no model
//! call (`GET /search`, the own loop's `session_search` tool), the idea of
//! Hermes's `tools/session_search_tool.py:619` (an FTS index searched with
//! no LLM) adapted to Omnix's own store: no database, one word index per
//! session beside the run folders, `<home>/runs/index/<id>.idx`.
//!
//! An index maps each word to the byte offsets of the log lines holding it
//! (read the way the row cache reads a log, `log::read_from_at`), and keeps
//! each indexed item's `seq`, kind and time. It is built on a session's
//! first search, extended from its last offset while the log only grows,
//! and rebuilt when the log's length or mtime says it shrank or was
//! rewritten. A search reads only the lines its words point at, to count
//! the hits and cut the snippet. Each index stays under [`CAP_BYTES`]: past
//! it the oldest items' words go first.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use omnix::log;
use omnix::model::{ToolHandler, ToolOutcome, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rowcache;
use crate::session::Sessions;

/// The folder under `<home>/runs` the indexes live in; no run id has its
/// name, since ids are hex (`ids::is_run_id`).
pub const INDEX_DIR: &str = "index";

/// The largest an index may grow, in bytes of its file.
pub const CAP_BYTES: usize = 2 * 1024 * 1024;

/// Hits a search returns when it names no limit.
pub const DEFAULT_LIMIT: usize = 50;

/// The most hits a search returns.
pub const MAX_LIMIT: usize = 200;

/// The longest query a search takes, in characters.
pub const MAX_QUERY: usize = 200;

/// The `session_search` tool's default and largest limits.
const TOOL_LIMIT: usize = 10;
const TOOL_MAX: usize = 50;

/// A snippet's length in characters.
const SNIPPET_CHARS: usize = 160;

/// A word's length in characters: shorter ones are left out of the index,
/// longer ones (a hash, a minified line) too.
const MIN_WORD: usize = 2;
const MAX_WORD: usize = 64;

/// How deep `flatten` walks a tool's input or result.
const FLATTEN_DEPTH: usize = 32;

/// The format a stored index carries; another one is rebuilt.
const VERSION: u32 = 2;

/// How many indexes a server holds in memory, the least recently searched
/// going first past it.
pub const CACHED: usize = 64;

/// The item kinds a search reads.
const SEARCHED: [&str; 4] = ["user", "assistant", "tool.call", "tool.result"];

/// One indexed item: its `seq`, kind and time (unix milliseconds, `None`
/// until its turn's `turn.done` says).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Meta {
    seq: u64,
    kind: String,
    at: Option<u64>,
}

/// One session's word index, as kept on disk and in memory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Index {
    v: u32,
    /// The log's length and mtime this index matches.
    len: u64,
    mtime: u128,
    /// Just past the last whole line indexed.
    offset: u64,
    /// Each word and the line offsets holding it, ascending.
    words: BTreeMap<String, Vec<u64>>,
    /// Each indexed item by its line offset.
    items: BTreeMap<u64, Meta>,
    /// Items waiting for their turn's end to know their time.
    pending: Vec<u64>,
    /// The latest time any item of the log carried, for an item whose
    /// turn never ended.
    last_at: Option<u64>,
    /// The first `seq` still indexed once the cap dropped older items,
    /// `None` while nothing was dropped.
    #[serde(default)]
    oldest: Option<u64>,
    /// [`Index::size`], kept as items are added so the cap holds while a
    /// log is read, not only once it is built.
    #[serde(skip)]
    bytes: usize,
}

impl Index {
    /// This index brought up to `dir`'s log: unchanged when it matches,
    /// extended when the log only grew, rebuilt otherwise. `None` when the
    /// log cannot be read.
    fn refreshed(self, dir: &Path) -> Option<Index> {
        let (len, mtime) = rowcache::stamp(&dir.join(log::FILE_NAME))?;
        let mut index = match self {
            i if i.v == VERSION && i.len == len && i.mtime == mtime => return Some(i),
            i if i.v == VERSION && len > i.len && i.offset <= i.len => i,
            _ => Index {
                v: VERSION,
                ..Index::default()
            },
        };
        index.bytes = index.size();
        let (items, offset, _) = log::read_from_at(dir, index.offset).ok()?;
        for (at, item) in &items {
            index.add(*at, item);
            if index.bytes > CAP_BYTES {
                index.cap();
            }
        }
        index.offset = offset;
        index.len = len;
        index.mtime = mtime;
        Some(index)
    }

    fn add(&mut self, offset: u64, item: &Value) {
        let kind = item["item"].as_str().unwrap_or_default();
        let data = &item["data"];
        let ts = data["ts"].as_u64();
        if let Some(ts) = ts {
            self.last_at = Some(self.last_at.map_or(ts, |l| l.max(ts)));
        }
        if kind == "turn.done" {
            let done = data["ts"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .map(|secs| secs * 1000);
            if let Some(done) = done {
                self.last_at = Some(self.last_at.map_or(done, |l| l.max(done)));
                for at in std::mem::take(&mut self.pending) {
                    if let Some(meta) = self.items.get_mut(&at) {
                        meta.at = Some(done);
                    }
                }
            }
            return;
        }
        if !SEARCHED.contains(&kind) {
            return;
        }
        let Some(text) = text_of(kind, data) else {
            return;
        };
        let unique: BTreeSet<String> = words(&text).into_iter().collect();
        if unique.is_empty() {
            return;
        }
        for word in unique {
            let list = self.words.entry(word).or_insert_with_key(|w| {
                self.bytes += w.len() + 6;
                Vec::new()
            });
            list.push(offset);
            self.bytes += 12;
        }
        self.bytes += 64;
        self.items.insert(
            offset,
            Meta {
                seq: item["seq"].as_u64().unwrap_or(0),
                kind: kind.to_string(),
                at: ts,
            },
        );
        if ts.is_none() {
            self.pending.push(offset);
            self.bytes += 12;
        }
    }

    /// The bytes this index takes on disk, near enough: what each word,
    /// posting and item costs in its JSON form.
    fn size(&self) -> usize {
        let words: usize = self
            .words
            .iter()
            .map(|(w, list)| w.len() + 6 + list.len() * 12)
            .sum();
        words + self.items.len() * 64 + self.pending.len() * 12
    }

    /// Drops the oldest quarter of the items, and their words, until the
    /// index fits [`CAP_BYTES`]; bounded, since each pass drops one item at
    /// least.
    fn cap(&mut self) {
        for _ in 0..64 {
            self.bytes = self.size();
            if self.bytes <= CAP_BYTES || self.items.is_empty() {
                return;
            }
            let drop = (self.items.len() / 4).max(1);
            let cut = self.items.keys().nth(drop).copied().unwrap_or(u64::MAX);
            // The last item dropped: with nothing kept (one item past the
            // cap alone), the next seq marks where indexing starts again,
            // so the session still reads as cut.
            let last = self.items.range(..cut).next_back().map(|(_, m)| m.seq);
            self.items.retain(|at, _| *at >= cut);
            self.pending.retain(|at| *at >= cut);
            self.words.retain(|_, list| {
                list.retain(|at| *at >= cut);
                !list.is_empty()
            });
            self.oldest = self
                .items
                .values()
                .next()
                .map(|m| m.seq)
                .or(last.map(|seq| seq + 1))
                .or(self.oldest);
        }
        self.bytes = self.size();
    }

    /// The offsets of the items holding every word of `query`, each query
    /// word matching any indexed word it starts.
    fn candidates(&self, query: &[String]) -> Vec<u64> {
        let mut found: Option<BTreeSet<u64>> = None;
        for q in query {
            let mut these = BTreeSet::new();
            for (word, list) in self.words.range(q.clone()..) {
                if !word.starts_with(q.as_str()) {
                    break;
                }
                these.extend(list.iter().copied());
            }
            found = Some(match found {
                None => these,
                Some(f) => f.intersection(&these).copied().collect(),
            });
            if found.as_ref().is_some_and(BTreeSet::is_empty) {
                return Vec::new();
            }
        }
        found.unwrap_or_default().into_iter().collect()
    }
}

/// The words of `text`, lower cased: runs of letters, digits and `_`, of
/// [`MIN_WORD`] to [`MAX_WORD`] characters.
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut chars = 0;
    let mut flush = |word: &mut String, chars: &mut usize| {
        if (MIN_WORD..=MAX_WORD).contains(chars) {
            out.push(word.to_lowercase());
        }
        word.clear();
        *chars = 0;
    };
    for c in text.chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            chars += 1;
        } else {
            flush(&mut word, &mut chars);
        }
    }
    flush(&mut word, &mut chars);
    out
}

/// What a search reads of an item: a `user` item's text, an `assistant`
/// item's text blocks, a call's name and its input's keys and strings, a
/// result's text or an object's keys and strings.
fn text_of(kind: &str, data: &Value) -> Option<String> {
    let text = match kind {
        "user" => data["text"].as_str()?.to_string(),
        "assistant" => data["content"]
            .as_array()?
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        "tool.call" => {
            let mut parts = vec![data["name"].as_str().unwrap_or_default().to_string()];
            flatten(&data["input"], 0, &mut parts);
            parts.join(" ")
        }
        "tool.result" => match &data["content"] {
            Value::String(s) => s.clone(),
            other => {
                let mut parts = Vec::new();
                flatten(other, 0, &mut parts);
                parts.join(" ")
            }
        },
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Every key and string of `value`, in order, `FLATTEN_DEPTH` deep.
fn flatten(value: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > FLATTEN_DEPTH {
        return;
    }
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(list) => list.iter().for_each(|v| flatten(v, depth + 1, out)),
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                flatten(v, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// How many of `text`'s words a query word starts, and the character at
/// which the first match of the query's first word begins.
fn count_and_first(text: &str, query: &[String]) -> (usize, Option<usize>) {
    let mut count = 0;
    let mut first: Option<usize> = None;
    let mut start = 0;
    let mut word = String::new();
    let mut check = |word: &mut String, start: usize| {
        let n = word.chars().count();
        if (MIN_WORD..=MAX_WORD).contains(&n) {
            let lower = word.to_lowercase();
            if query.iter().any(|q| lower.starts_with(q.as_str())) {
                count += 1;
                if first.is_none() && lower.starts_with(query[0].as_str()) {
                    first = Some(start);
                }
            }
        }
        word.clear();
    };
    for (i, c) in text.chars().enumerate() {
        if c.is_alphanumeric() || c == '_' {
            if word.is_empty() {
                start = i;
            }
            word.push(c);
        } else {
            check(&mut word, start);
        }
    }
    check(&mut word, start);
    (count, first)
}

/// At most [`SNIPPET_CHARS`] characters of `text` around character
/// `around`, on one line, `…` marking a cut end.
pub fn snippet(text: &str, around: usize) -> String {
    let chars: Vec<char> = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let start = around.saturating_sub(SNIPPET_CHARS / 4);
    let start = start.min(chars.len().saturating_sub(SNIPPET_CHARS));
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let mut out: String = chars[start..end].iter().collect();
    out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        out.insert(0, '…');
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// One hit, as `GET /search` answers it.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub session: String,
    pub title: Option<String>,
    pub seq: u64,
    pub kind: String,
    pub snippet: String,
    pub at: u64,
    pub count: usize,
}

impl Hit {
    pub fn to_json(&self) -> Value {
        json!({
            "session": self.session,
            "title": self.title,
            "seq": self.seq,
            "kind": self.kind,
            "snippet": self.snippet,
            "at": self.at,
        })
    }
}

/// Which sessions a search reads.
pub enum Scope {
    /// Every top level session.
    All,
    /// The top level sessions whose row `cwd` is this.
    Project(String),
    /// These sessions, child agents included (a child's own tree).
    Tree(HashSet<String>),
}

/// A search's options, checked by the caller.
pub struct Query<'a> {
    pub text: &'a str,
    pub limit: usize,
    pub scope: Scope,
}

/// What a search found: the hits, and for each searched session whose
/// index dropped its oldest items, the first `seq` still indexed.
pub struct Found {
    pub hits: Vec<Hit>,
    pub oldest_indexed: BTreeMap<String, u64>,
}

impl Found {
    pub fn to_json(&self) -> Value {
        json!({
            "hits": self.hits.iter().map(Hit::to_json).collect::<Vec<_>>(),
            "oldest_indexed": self.oldest_indexed,
        })
    }
}

/// Where `id`'s index file lives.
fn index_path(runs: &Path, id: &str) -> PathBuf {
    runs.join(INDEX_DIR).join(format!("{id}.idx"))
}

/// Writes `index` through a temporary file renamed over the old one.
fn save(runs: &Path, id: &str, index: &Index) {
    let dir = runs.join(INDEX_DIR);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(text) = serde_json::to_vec(index) else {
        return;
    };
    let tmp = dir.join(format!("{id}.{}.tmp", crate::ids::new_run_id()));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, index_path(runs, id)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// A search's flight, removed from the map when the search ends, a build
/// that panicked included (a count of holders could leave
/// one behind forever). A search still waiting on it then builds nothing,
/// since it finds the index fresh.
struct Landing<'a> {
    cache: &'a Cache,
    id: &'a str,
    flight: Arc<std::sync::Mutex<()>>,
}

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        self.cache.land(self.id, &self.flight);
    }
}

/// Removes `id`'s index, its session deleted.
pub fn forget(runs: &Path, id: &str) {
    let _ = std::fs::remove_file(index_path(runs, id));
}

/// The indexes a server holds in memory, each refreshed from its log at
/// every search and written back when it moved: shared, never copied for a
/// search that finds its log unchanged, and at most [`CACHED`] of them, the
/// least recently searched going first. Each is capped at [`CAP_BYTES`]
/// (counted as [`Index::size`] counts), so what stays resident is at most
/// 64 times 2 MB by that count, plus any copy a search still holds while
/// its session was evicted. One search builds a session's index at a time;
/// another of the same session waits for it and takes its result.
#[derive(Default)]
pub struct Cache(std::sync::Mutex<CacheInner>);

#[derive(Default)]
pub struct CacheInner {
    held: HashMap<String, (Arc<Index>, u64)>,
    tick: u64,
    /// The session whose index a search is building now, its lock held for
    /// the build (two first searches built it twice).
    flights: HashMap<String, Arc<std::sync::Mutex<()>>>,
    /// How many indexes were brought up from a file or a log, for the test
    /// of the single build.
    #[cfg(test)]
    built: usize,
}

impl Cache {
    fn inner(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The held index of `id` when it matches `stamp`, marked as used now.
    fn fresh(&self, id: &str, stamp: (u64, u128)) -> Option<Arc<Index>> {
        let mut cache = self.inner();
        cache.tick += 1;
        let tick = cache.tick;
        let (index, used) = cache.held.get_mut(id)?;
        if index.v != VERSION || (index.len, index.mtime) != stamp {
            return None;
        }
        *used = tick;
        Some(index.clone())
    }

    /// `id`'s index brought up to its log, from memory, else its file,
    /// else built.
    fn index(&self, runs: &Path, id: &str) -> Option<Arc<Index>> {
        let dir = runs.join(id);
        let stamp = rowcache::stamp(&dir.join(log::FILE_NAME))?;
        if let Some(index) = self.fresh(id, stamp) {
            return Some(index);
        }
        let landing = Landing {
            cache: self,
            id,
            flight: self
                .inner()
                .flights
                .entry(id.to_string())
                .or_default()
                .clone(),
        };
        let _building = landing.flight.lock().unwrap_or_else(|p| p.into_inner());
        match self.fresh(id, stamp) {
            Some(index) => Some(index),
            None => self.build(runs, id, &dir),
        }
    }

    /// Removes `id`'s flight `flight` once its build ends, when the map
    /// still holds that same one.
    fn land(&self, id: &str, flight: &Arc<std::sync::Mutex<()>>) {
        let mut cache = self.inner();
        if cache
            .flights
            .get(id)
            .is_some_and(|f| Arc::ptr_eq(f, flight))
        {
            cache.flights.remove(id);
        }
    }

    /// Brings `id`'s index up to its log under its flight's lock, holds it
    /// and writes it back when it moved.
    fn build(&self, runs: &Path, id: &str, dir: &Path) -> Option<Arc<Index>> {
        let held = self.inner().held.remove(id).map(|(index, _)| index);
        #[cfg(test)]
        {
            self.inner().built += 1;
        }
        // Moved on: the held copy is taken over when no search shares it.
        let before = match held {
            Some(index) => Some(Arc::try_unwrap(index).unwrap_or_else(|shared| (*shared).clone())),
            None => std::fs::read(index_path(runs, id))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Index>(&bytes).ok()),
        };
        let was = before.as_ref().map(|i| (i.v, i.len, i.mtime));
        let index = Arc::new(before.unwrap_or_default().refreshed(dir)?);
        if was != Some((index.v, index.len, index.mtime)) {
            save(runs, id, &index);
        }
        let mut cache = self.inner();
        cache.tick += 1;
        let tick = cache.tick;
        cache.held.insert(id.to_string(), (index.clone(), tick));
        while cache.held.len() > CACHED {
            let Some(oldest) = cache
                .held
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.held.remove(&oldest);
        }
        Some(index)
    }

    /// Drops `id`'s index from memory, its session deleted.
    pub fn forget(&self, id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .held
            .remove(id);
    }

    /// How many indexes are held now, for the test that bounds it.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).held.len()
    }
}

/// The hits of the sessions `query.scope` names for `query`, ranked by hit
/// count then time, newest first, at most `query.limit` of them.
pub fn search(sessions: &Sessions, runs: &Path, query: &Query) -> Found {
    let words: Vec<String> = words(query.text);
    let mut found = Found {
        hits: Vec::new(),
        oldest_indexed: BTreeMap::new(),
    };
    if words.is_empty() {
        return found;
    }
    let mut hits = Vec::new();
    for row in sessions.list_rows() {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let top = row["kind"] == "session" && !row["parent"].is_string();
        let wanted = match &query.scope {
            Scope::All => top,
            Scope::Project(cwd) => top && row["cwd"].as_str() == Some(cwd.as_str()),
            Scope::Tree(ids) => ids.contains(id),
        };
        if !wanted {
            continue;
        }
        let Some(index) = sessions.search_cache().index(runs, id) else {
            continue;
        };
        if let Some(seq) = index.oldest {
            found.oldest_indexed.insert(id.to_string(), seq);
        }
        let title = row["title"].as_str().map(str::to_string);
        hits.extend(session_hits(&runs.join(id), id, title, &index, &words));
    }
    hits.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(b.at.cmp(&a.at))
            .then(a.session.cmp(&b.session))
            .then(a.seq.cmp(&b.seq))
    });
    hits.truncate(query.limit);
    found.hits = hits;
    found
}

/// One session's hits: each candidate line read back, its words counted
/// and its snippet cut.
fn session_hits(
    dir: &Path,
    id: &str,
    title: Option<String>,
    index: &Index,
    query: &[String],
) -> Vec<Hit> {
    let offsets = index.candidates(query);
    if offsets.is_empty() {
        return Vec::new();
    }
    let Ok(file) = std::fs::File::open(dir.join(log::FILE_NAME)) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    let mut out = Vec::new();
    for at in offsets {
        let Some(meta) = index.items.get(&at) else {
            continue;
        };
        let mut line = String::new();
        if reader.seek(std::io::SeekFrom::Start(at)).is_err()
            || reader.read_line(&mut line).is_err()
        {
            continue;
        }
        let Ok(item) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(text) = text_of(&meta.kind, &item["data"]) else {
            continue;
        };
        let lower: Vec<String> = words(&text);
        if !query
            .iter()
            .all(|q| lower.iter().any(|w| w.starts_with(q.as_str())))
        {
            continue;
        }
        let (count, first) = count_and_first(&text, query);
        out.push(Hit {
            session: id.to_string(),
            title: title.clone(),
            seq: meta.seq,
            kind: meta.kind.clone(),
            snippet: snippet(&text, first.unwrap_or(0)),
            at: meta.at.or(index.last_at).unwrap_or(0),
            count,
        });
    }
    out
}

/// `GET /search`'s query string read into a [`Query`]'s parts, or the 400's
/// sentence.
pub fn parse(params: &BTreeMap<String, String>) -> Result<(String, usize, Option<String>), String> {
    let text = params.get("q").map(|q| q.trim()).unwrap_or_default();
    if text.is_empty() {
        return Err("q is required: the words to search for".into());
    }
    if text.chars().count() > MAX_QUERY {
        return Err(format!("q is longer than {MAX_QUERY} characters"));
    }
    let limit = match params.get("limit") {
        None => DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(0) | Err(_) => return Err("limit must be a whole number from 1".into()),
            Ok(n) => n.min(MAX_LIMIT),
        },
    };
    let project = params.get("project").filter(|p| !p.is_empty()).cloned();
    Ok((text.to_string(), limit, project))
}

/// `GET /search` past the route's prelude: its query string read, then
/// every top level session searched.
pub fn route(
    sessions: &Sessions,
    runs: &Path,
    params: &BTreeMap<String, String>,
) -> crate::desk::Answer {
    match parse(params) {
        Err(error) => (400, json!({"error": error})),
        Ok((text, limit, project)) => {
            let scope = match project {
                Some(cwd) => Scope::Project(cwd),
                None => Scope::All,
            };
            let found = search(
                sessions,
                runs,
                &Query {
                    text: &text,
                    limit,
                    scope,
                },
            );
            (200, found.to_json())
        }
    }
}

/// The own loop's `session_search {query, limit?}`: a
/// reader over `GET /search`, so the model can find prior work; an op of
/// the brain connector beside `recall`, never a sixth own tool.
pub struct SearchTools {
    pub sessions: Sessions,
    pub runs: PathBuf,
    /// The calling session: its own folder bounds a search with no
    /// `project`, and a child agent's search is its own tree's.
    pub id: String,
}

/// `id` and every child agent under it, at any depth.
fn tree(rows: &[Value], id: &str) -> HashSet<String> {
    let mut ids: HashSet<String> = HashSet::from([id.to_string()]);
    let mut frontier = vec![id.to_string()];
    while let Some(parent) = frontier.pop() {
        for row in rows.iter().filter(|r| r["parent"] == parent.as_str()) {
            if let Some(child) = row["id"].as_str()
                && ids.insert(child.to_string())
            {
                frontier.push(child.to_string());
            }
        }
    }
    ids
}

impl ToolHandler for SearchTools {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "session_search".into(),
            description: "Searches this project's earlier sessions (their messages, tool calls and tool results) for words, with no model call; answers the best hits with the session id, the item's seq and kind, and a snippet. Use it to find prior work before redoing it. `project: \"all\"` searches every project and asks the user first.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "The words to find; each must start a word of the same item."},
                    "limit": {"type": "integer", "description": "At most this many hits, 10 by default, 50 at most."},
                    "project": {"type": "string", "enum": ["all"], "description": "\"all\" to search every project's sessions, which asks first; leave it out for this project's."},
                },
                "required": ["query"],
            }),
            strict: false,
            parallel_safe: true,
        }]
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if name != "session_search" {
            return ToolOutcome::Denied(format!("unknown tool `{name}`"));
        }
        let Some(text) = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return ToolOutcome::Denied("`session_search` needs a `query`".into());
        };
        if text.chars().count() > MAX_QUERY {
            return ToolOutcome::Denied(format!("`query` is longer than {MAX_QUERY} characters"));
        }
        let limit = args["limit"]
            .as_u64()
            .map_or(TOOL_LIMIT, |n| (n as usize).clamp(1, TOOL_MAX));
        // A child agent reads its own tree, whatever it asks; a top level
        // session its own folder, or every one when it asked (and was let);
        // one with no folder only itself, never every other folderless
        // session.
        let rows = self.sessions.list_rows();
        let own = rows.iter().find(|r| r["id"] == self.id.as_str());
        let scope = match own {
            Some(row) if row["parent"].is_string() => Scope::Tree(tree(&rows, &self.id)),
            _ if args["project"] == "all" => Scope::All,
            Some(row) => match row["cwd"].as_str() {
                Some(cwd) => Scope::Project(cwd.to_string()),
                None => Scope::Tree(HashSet::from([self.id.clone()])),
            },
            None => Scope::Tree(HashSet::from([self.id.clone()])),
        };
        let found = search(&self.sessions, &self.runs, &Query { text, limit, scope });
        ToolOutcome::Ok(found.to_json())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: &str, data: Value, seq: u64) -> Value {
        json!({"item": kind, "data": data, "seq": seq})
    }

    #[test]
    fn words_are_lower_cased_runs_of_letters_digits_and_underscores() {
        assert_eq!(
            words("Fix the Rowcache_v2 bug, see #42 a x"),
            ["fix", "the", "rowcache_v2", "bug", "see", "42"]
        );
        assert!(
            words(&"z".repeat(65)).is_empty(),
            "a word past 64 is left out"
        );
        assert_eq!(words("Überprüfung läuft"), ["überprüfung", "läuft"]);
    }

    #[test]
    fn a_call_reads_its_name_and_input_and_a_result_its_text_or_strings() {
        let call = json!({"name": "run_command", "input": {"command": "cargo test", "cwd": "src"}});
        let text = text_of("tool.call", &call).unwrap();
        assert!(
            text.contains("run_command") && text.contains("cargo test") && text.contains("cwd")
        );
        let result = json!({"content": {"entries": ["a.rs", "b.rs"]}});
        assert!(text_of("tool.result", &result).unwrap().contains("b.rs"));
        let reply = json!({"content": [{"type": "text", "text": "done"}, {"type": "tool_use"}]});
        assert_eq!(text_of("assistant", &reply).unwrap(), "done");
        assert_eq!(text_of("usage", &json!({"input": 3})), None);
    }

    #[test]
    fn an_item_takes_its_turns_end_as_its_time() {
        let mut index = Index::default();
        index.add(10, &line("user", json!({"text": "hello world"}), 2));
        index.add(
            40,
            &line(
                "tool.call",
                json!({"name": "list_dir", "input": {}, "ts": 5000}),
                3,
            ),
        );
        assert_eq!(index.items[&10].at, None);
        index.add(80, &line("turn.done", json!({"ts": "7"}), 4));
        assert_eq!(index.items[&10].at, Some(7000));
        assert_eq!(index.items[&40].at, Some(5000));
        assert!(index.pending.is_empty());
        assert_eq!(index.candidates(&["hel".into()]), vec![10]);
        assert_eq!(
            index.candidates(&["hello".into(), "list".into()]),
            Vec::<u64>::new()
        );
    }

    /// An adversarial log of unique words: the index stays under its cap,
    /// keeping the newest items, and the trim ends.
    #[test]
    fn an_index_past_its_cap_drops_its_oldest_items_first() {
        let mut index = Index::default();
        for n in 0..40_000u64 {
            let text = format!("w{n}a w{n}b w{n}c w{n}d");
            index.add(n * 100, &line("user", json!({"text": text}), n + 2));
        }
        index.cap();
        assert!(index.size() <= CAP_BYTES, "{}", index.size());
        assert!(
            index.items.contains_key(&(39_999 * 100)),
            "the newest stays"
        );
        assert!(!index.items.contains_key(&0), "the oldest goes first");
        assert!(index.candidates(&["w0a".into()]).is_empty());
        assert!(
            index.oldest.is_some_and(|seq| seq > 2),
            "{:?}",
            index.oldest
        );
    }

    /// Writes `n` user items of unique words as a session's log under
    /// `runs/<id>`.
    fn big_log(runs: &Path, id: &str, n: u64) {
        let dir = runs.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = json!({"v": 1, "id": id}).to_string();
        text.push('\n');
        for k in 0..n {
            let item = line(
                "user",
                json!({"text": format!("w{k}a w{k}b w{k}c w{k}d")}),
                k + 1,
            );
            text.push_str(&item.to_string());
            text.push('\n');
        }
        std::fs::write(dir.join(log::FILE_NAME), text).unwrap();
    }

    /// A log far past the cap is held under it while it is
    /// read, not only once built, and says which seq it starts from.
    #[test]
    fn a_large_log_is_capped_as_it_is_read_and_names_its_first_kept_seq() {
        let runs = tempfile::tempdir().unwrap();
        big_log(runs.path(), "a1", 60_000);
        let index = Index::default().refreshed(&runs.path().join("a1")).unwrap();
        assert!(index.size() <= CAP_BYTES, "{}", index.size());
        assert_eq!(index.bytes, index.size(), "the running count matches");
        let oldest = index.oldest.expect("items were dropped");
        assert!(oldest > 1);
        assert!(
            index.items.values().any(|m| m.seq == 60_000),
            "the newest stays"
        );
        assert!(index.items.values().all(|m| m.seq >= oldest));
    }

    /// A session's log under `home/runs/<id>`: its `session` item and one
    /// user message.
    fn session_log(home: &Path, id: &str, cwd: &str, parent: Option<&str>, text: &str) {
        let dir = home.join("runs").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let kind = if parent.is_some() { "agent" } else { "session" };
        // An empty `cwd` is a session with none.
        let cwd = (!cwd.is_empty()).then_some(cwd);
        let lines = [
            json!({"v": 1, "id": id, "capability": "default", "provider": "", "model": "", "started_at": "1"}),
            line(
                "session",
                json!({"cwd": cwd, "tools": [], "parent": parent, "kind": kind}),
                1,
            ),
            line("user", json!({"text": text}), 2),
        ];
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
    }

    fn hit_sessions(answer: ToolOutcome) -> BTreeSet<String> {
        let ToolOutcome::Ok(v) = answer else {
            panic!("{answer:?}");
        };
        v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["session"].as_str().unwrap().to_string())
            .collect()
    }

    /// The tool reads its own folder by default, every
    /// project only when asked (and the gate asks first), and a child agent
    /// its own tree, whatever it asks.
    #[test]
    fn the_tool_reads_its_own_folder_every_project_when_asked_and_a_child_its_tree() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        session_log(h, "a1", "/work/a", None, "secret token here");
        session_log(h, "a2", "/work/a", None, "secret token there");
        session_log(h, "b1", "/work/b", None, "secret token elsewhere");
        session_log(h, "c1", "/work/a", Some("a1"), "secret token in the child");
        session_log(
            h,
            "c2",
            "/work/a",
            Some("c1"),
            "secret token in the grandchild",
        );
        let sessions = Sessions::new(h.to_path_buf());
        let tools = |id: &str| SearchTools {
            sessions: sessions.clone(),
            runs: h.join("runs"),
            id: id.to_string(),
        };
        let own = hit_sessions(tools("a1").call("session_search", &json!({"query": "secret"})));
        assert_eq!(own, BTreeSet::from(["a1".to_string(), "a2".to_string()]));
        let all = hit_sessions(tools("a1").call(
            "session_search",
            &json!({"query": "secret", "project": "all"}),
        ));
        assert_eq!(
            all,
            BTreeSet::from(["a1".to_string(), "a2".to_string(), "b1".to_string()])
        );
        let child = hit_sessions(tools("c1").call(
            "session_search",
            &json!({"query": "secret", "project": "all"}),
        ));
        assert_eq!(child, BTreeSet::from(["c1".to_string(), "c2".to_string()]));
    }

    /// A top level session with no folder reads only
    /// itself, not every other session with none.
    #[test]
    fn a_session_with_no_folder_reads_only_itself() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        session_log(h, "n1", "", None, "secret token one");
        session_log(h, "n2", "", None, "secret token two");
        let sessions = Sessions::new(h.to_path_buf());
        let tools = SearchTools {
            sessions: sessions.clone(),
            runs: h.join("runs"),
            id: "n1".into(),
        };
        let own = hit_sessions(tools.call("session_search", &json!({"query": "secret"})));
        assert_eq!(own, BTreeSet::from(["n1".to_string()]));
    }

    /// One item past the cap alone leaves nothing kept, and
    /// the index still says it was cut, at the next seq; an index that was
    /// cut keeps saying so once its log grows and it is extended.
    #[test]
    fn a_cut_index_says_so_when_nothing_is_kept_and_after_it_is_extended() {
        let mut index = Index::default();
        let huge: String = (0..200_000).map(|n| format!("w{n} ")).collect();
        index.add(0, &line("user", json!({"text": huge}), 7));
        index.cap();
        assert!(index.items.is_empty());
        assert_eq!(index.oldest, Some(8));

        let runs = tempfile::tempdir().unwrap();
        big_log(runs.path(), "e1", 60_000);
        let cache = Cache::default();
        let cut = cache.index(runs.path(), "e1").unwrap().oldest;
        assert!(cut.is_some());
        let path = runs.path().join("e1").join(log::FILE_NAME);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&line("user", json!({"text": "fresh words"}), 60_001).to_string());
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        // Extended from memory, and by a server that reads the saved file.
        for cache in [cache, Cache::default()] {
            let extended = cache.index(runs.path(), "e1").unwrap();
            assert!(extended.items.values().any(|m| m.seq == 60_001), "extended");
            assert!(extended.oldest.is_some(), "{:?}", extended.oldest);
        }
    }

    /// Two first searches of one session build its index
    /// once; the second waits and takes the first's.
    #[test]
    fn concurrent_first_searches_of_one_session_build_its_index_once() {
        let runs = tempfile::tempdir().unwrap();
        big_log(runs.path(), "f1", 20_000);
        let cache = Cache::default();
        let found: Vec<Arc<Index>> = std::thread::scope(|s| {
            let searches: Vec<_> = (0..6)
                .map(|_| s.spawn(|| cache.index(runs.path(), "f1").unwrap()))
                .collect();
            searches.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(cache.inner().built, 1);
        assert!(found.windows(2).all(|w| Arc::ptr_eq(&w[0], &w[1])));
        assert!(cache.inner().flights.is_empty(), "no flight is left behind");
    }

    /// A flight goes when its search ends, a panicking
    /// build and two finishers sharing it included, and never takes a
    /// newer flight of the same session with it.
    #[test]
    fn a_flight_leaves_the_map_however_its_search_ends() {
        let cache = Cache::default();
        let take = |cache: &Cache| {
            cache
                .inner()
                .flights
                .entry("p1".into())
                .or_default()
                .clone()
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _landing = Landing {
                cache: &cache,
                id: "p1",
                flight: take(&cache),
            };
            panic!("the build failed");
        }));
        assert!(panicked.is_err());
        assert!(cache.inner().flights.is_empty(), "a panic leaves none");

        let (one, two) = (take(&cache), take(&cache));
        drop(Landing {
            cache: &cache,
            id: "p1",
            flight: one,
        });
        drop(Landing {
            cache: &cache,
            id: "p1",
            flight: two,
        });
        assert!(cache.inner().flights.is_empty(), "two finishers leave none");

        let old = Arc::new(std::sync::Mutex::new(()));
        let newer = take(&cache);
        drop(Landing {
            cache: &cache,
            id: "p1",
            flight: old,
        });
        assert!(
            cache
                .inner()
                .flights
                .get("p1")
                .is_some_and(|f| Arc::ptr_eq(f, &newer)),
            "an older flight never removes a newer one"
        );
    }

    /// The cache holds at most [`CACHED`] indexes, shared
    /// rather than copied, the least recently searched going first.
    #[test]
    fn the_cache_holds_at_most_its_bound_the_least_recent_going_first() {
        let runs = tempfile::tempdir().unwrap();
        for n in 0..(CACHED + 6) {
            big_log(runs.path(), &format!("s{n}"), 3);
        }
        let cache = Cache::default();
        let first = cache.index(runs.path(), "s0").unwrap();
        let again = cache.index(runs.path(), "s0").unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "an unchanged log is shared, not copied"
        );
        for n in 1..(CACHED + 6) {
            cache.index(runs.path(), &format!("s{n}")).unwrap();
        }
        assert_eq!(cache.len(), CACHED);
        let held = &cache.0.lock().unwrap().held;
        assert!(!held.contains_key("s0"), "the least recently searched went");
        assert!(held.contains_key(&format!("s{}", CACHED + 5)));
    }

    #[test]
    fn a_snippet_is_one_line_around_the_match_marking_its_cut_ends() {
        let text = format!("{}needle\n{}", "a ".repeat(200), "b ".repeat(200));
        let around = text.find("needle").unwrap();
        let s = snippet(&text, around);
        assert!(s.contains("needle"), "{s}");
        assert!(s.starts_with('…') && s.ends_with('…'), "{s}");
        assert!(!s.contains('\n'));
        assert!(s.chars().count() <= SNIPPET_CHARS + 2, "{s}");
        assert_eq!(snippet("short text", 0), "short text");
    }

    #[test]
    fn hits_count_every_word_a_query_word_starts() {
        let q = vec!["deploy".to_string()];
        let (count, first) = count_and_first("Deploy, deployed, redeploy, deploy", &q);
        assert_eq!(count, 3);
        assert_eq!(first, Some(0));
    }

    #[test]
    fn the_query_bounds_are_checked() {
        let p = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert!(parse(&p(&[])).is_err());
        assert!(parse(&p(&[("q", "  ")])).is_err());
        assert!(parse(&p(&[("q", &"x".repeat(201))])).is_err());
        assert!(parse(&p(&[("q", "x"), ("limit", "0")])).is_err());
        assert!(parse(&p(&[("q", "x"), ("limit", "-1")])).is_err());
        assert_eq!(parse(&p(&[("q", "x")])).unwrap().1, DEFAULT_LIMIT);
        assert_eq!(
            parse(&p(&[("q", "x"), ("limit", "999")])).unwrap().1,
            MAX_LIMIT
        );
    }
}

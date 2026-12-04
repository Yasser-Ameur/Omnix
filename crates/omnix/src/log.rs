//! The run log: `<dir>/log.jsonl`, a header line then one line per item, so a
//! run replays without the network. The header and every item are plain
//! JSON objects; `read` hands them back in file order with no interpretation,
//! since resume and replay each want a different subset.
//!
//! Every item is written as `{item, data, seq}`, `seq`
//! counting from 1 per log, so a client can resume a stream or page the log
//! from the last item it saw. One writer per log path in this process
//! (`Writer`) hands the numbers out and serialises the appends; it reads the
//! log again whenever the file's length is not what it left, so a new
//! process, or a log another writer touched, continues from the last whole
//! item. That first read is also where a last line a crash cut short is
//! moved aside and logged (`repair`). The writer syncs the file to disk at a
//! `turn.done` and an `approval.needed` (`SYNCED`), and nowhere else.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub const FILE_NAME: &str = "log.jsonl";

/// Where a log's last line, cut short by a crash, is moved on open, beside
/// the log.
pub const TORN_FILE_NAME: &str = "log.jsonl.torn";

/// The item a monitor's lines are logged as (`tools::monitor`): `{monitor, description, lines, ended}`, sent to the
/// model as one user message and never logged as a `user` item.
pub const MONITOR_EVENT: &str = "monitor.event";

/// The item kinds whose write is synced to disk: a turn's end, and a
/// proposal before anyone can answer it.
const SYNCED: [&str; 2] = ["turn.done", "approval.needed"];

/// Writes the header line: `{v:1, id, capability, provider, model,
/// started_at}`. Called once, before the first item; a second call would
/// append a second header, which `read` does not special-case, so callers
/// write it exactly once per run.
pub fn write_header(
    dir: &Path,
    id: &str,
    capability: &str,
    provider: &str,
    model: &str,
    started_at: &str,
) -> Result<()> {
    let line = header(id, capability, provider, model, started_at);
    write(dir, true, Line::Header(line), |_| {}).map(|_| ())
}

/// A log's first line, the one shape `write_header` and a log written whole
/// (a fork's, `apps/omnix`'s `Sessions::fork`) share.
pub fn header(id: &str, capability: &str, provider: &str, model: &str, started_at: &str) -> Value {
    json!({
        "v": 1,
        "id": id,
        "capability": capability,
        "provider": provider,
        "model": model,
        "started_at": started_at,
    })
}

/// Appends one item: `assistant`, `user`, `usage`, `route`, or `end`, plus
/// whatever fields the caller gives it under `"item"`.
pub fn append_item(dir: &Path, kind: &str, payload: Value) -> Result<()> {
    append_seq(dir, kind, payload).map(|_| ())
}

/// `append_item`, answering the `seq` the item was written with.
pub fn append_seq(dir: &Path, kind: &str, payload: Value) -> Result<u64> {
    write(dir, true, Line::Item(kind, payload), |_| {})
}

/// `append_seq`, calling `then` with the item's `seq` once the line is
/// written and while this log's writer lock is still held: a broadcast sent
/// from `then` reaches every receiver in `seq` order, whatever other thread
/// writes the same log. `then` must only hand the item on (a channel send),
/// never take a lock of its own. Not called when the write fails.
pub fn append_then(dir: &Path, kind: &str, payload: Value, then: impl FnOnce(u64)) -> Result<u64> {
    write(dir, true, Line::Item(kind, payload), then)
}

/// Appends `items` to a log that must already exist as one batch, under the
/// log's writer lock, but only if `ok` (run under that same lock, so nothing
/// is written between its answer and the batch) says yes: false and nothing
/// written otherwise. `then` gets each item's kind, payload and `seq` as
/// `append_then`'s does. `ok` may read the log (`read` takes no lock) but
/// must not write it or call `last_seq`.
pub fn append_batch_if(
    dir: &Path,
    items: &[(String, Value)],
    ok: &dyn Fn() -> bool,
    mut then: impl FnMut(&str, &Value, u64),
) -> Result<bool> {
    let path = dir.join(FILE_NAME);
    let writer = writer(&path);
    let mut w = lock(&writer);
    let mut f = OpenOptions::new()
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let open = w.len.is_none();
    catch_up(&mut w, &path, &mut f, open)?;
    if !ok() {
        return Ok(false);
    }
    // One buffer, one write call: the batch lands whole or, on an error,
    // as a torn tail the next open repairs, never as its first lines alone.
    let mut buffer = String::new();
    for (n, (kind, data)) in items.iter().enumerate() {
        let value = json!({"item": kind, "data": data, "seq": w.next + n as u64});
        buffer.push_str(&value.to_string());
        buffer.push('\n');
    }
    f.write_all(buffer.as_bytes())
        .and_then(|()| f.flush())
        .with_context(|| format!("append {}", path.display()))?;
    for (kind, data) in items {
        let seq = w.next;
        w.next += 1;
        then(kind, data, seq);
    }
    if items
        .iter()
        .any(|(kind, _)| SYNCED.contains(&kind.as_str()))
    {
        f.sync_data()
            .with_context(|| format!("sync {}", path.display()))?;
        w.syncs += 1;
    }
    w.len = Some(f.metadata()?.len());
    Ok(true)
}

/// Appends one item to a log that must already exist: an absent file is an
/// error, never recreated, so a writer racing a session's delete cannot
/// bring its folder back.
pub fn append_item_existing(dir: &Path, kind: &str, payload: Value) -> Result<()> {
    append_existing_seq(dir, kind, payload).map(|_| ())
}

/// `append_item_existing`, answering the item's `seq`.
pub fn append_existing_seq(dir: &Path, kind: &str, payload: Value) -> Result<u64> {
    write(dir, false, Line::Item(kind, payload), |_| {})
}

/// `append_then` on a log that must already exist (`append_item_existing`).
pub fn append_existing_then(
    dir: &Path,
    kind: &str,
    payload: Value,
    then: impl FnOnce(u64),
) -> Result<u64> {
    write(dir, false, Line::Item(kind, payload), then)
}

/// The `seq` of the last whole item in `dir`'s log, 0 for a log with none
/// or no log at all. Read under the log's writer lock, so every item at or
/// below it was already handed to `append_then`'s callback and none above
/// it was; it never writes, a torn tail included.
pub fn last_seq(dir: &Path) -> u64 {
    let path = dir.join(FILE_NAME);
    let writer = writer(&path);
    let w = lock(&writer);
    let Ok(len) = std::fs::metadata(&path).map(|m| m.len()) else {
        return 0;
    };
    if w.len == Some(len) {
        return w.next - 1;
    }
    let bytes = std::fs::read(&path).unwrap_or_default();
    let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    last_item_seq(&bytes[..whole])
}

/// Opens `dir`'s log now, as a writer's first append would: a last line a
/// crash cut short (no newline after it) is moved to `TORN_FILE_NAME`
/// beside the log and an `error` item `{message, notice: true}` says so.
/// True when there was one. An absent log is an error.
pub fn repair(dir: &Path) -> Result<bool> {
    let path = dir.join(FILE_NAME);
    let writer = writer(&path);
    let mut w = lock(&writer);
    let mut f = OpenOptions::new()
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    catch_up(&mut w, &path, &mut f, true)
}

/// This process's one writer for a log path.
#[derive(Default)]
struct Writer {
    /// The `seq` the next item takes.
    next: u64,
    /// The file's length after this writer's last write, `None` before the
    /// first: any other length means someone else wrote (another process,
    /// a fork written whole, a test), so the log is read again.
    len: Option<u64>,
    /// How many times the file was synced to disk.
    syncs: u64,
}

fn writers() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<Writer>>>> {
    static WRITERS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<Writer>>>>> = OnceLock::new();
    WRITERS.get_or_init(Default::default)
}

fn writer(path: &Path) -> Arc<Mutex<Writer>> {
    lock(writers())
        .entry(path.to_path_buf())
        .or_default()
        .clone()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Line<'a> {
    Header(Value),
    Item(&'a str, Value),
}

/// Writes one line under the log's writer lock, so two writers on one log
/// (a turn and a plugin task) never interleave bytes inside a line and
/// every item gets its own `seq`, then hands an item's `seq` to `then`
/// under the same lock. Answers the item's `seq`, 0 for a header.
fn write(dir: &Path, create: bool, line: Line, then: impl FnOnce(u64)) -> Result<u64> {
    if create {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let path = dir.join(FILE_NAME);
    let writer = writer(&path);
    let mut w = lock(&writer);
    let mut f = OpenOptions::new()
        .create(create)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let open = w.len.is_none();
    catch_up(&mut w, &path, &mut f, open)?;
    let (value, seq, sync) = match line {
        Line::Header(value) => (value, 0, false),
        Line::Item(kind, data) => (
            json!({"item": kind, "data": data, "seq": w.next}),
            w.next,
            SYNCED.contains(&kind),
        ),
    };
    write_line(&mut f, &value).with_context(|| format!("append {}", path.display()))?;
    if seq > 0 {
        w.next += 1;
        then(seq);
    }
    if sync {
        f.sync_data()
            .with_context(|| format!("sync {}", path.display()))?;
        w.syncs += 1;
    }
    w.len = Some(f.metadata()?.len());
    Ok(seq)
}

/// Writes `line` and its newline in one call on an append-mode handle;
/// `writeln!` would issue one write per formatted piece.
fn write_line(f: &mut File, line: &Value) -> std::io::Result<()> {
    let mut text = line.to_string();
    text.push('\n');
    f.write_all(text.as_bytes())
}

/// Reads the log again when its length is not what this writer left, for
/// the next `seq` from the last whole item. On `open` (this process's
/// first write to the log, or `repair`) a tail after the last newline is
/// repaired too: one that parses is a whole item a crash left without its
/// newline, which gets one; one that does not is moved to `TORN_FILE_NAME`
/// with a notice item written in its place. True when it moved one. A
/// rescan after another writer's append never touches its bytes.
fn catch_up(w: &mut Writer, path: &Path, f: &mut File, open: bool) -> Result<bool> {
    let len = f.metadata()?.len();
    if !open && w.len == Some(len) {
        return Ok(false);
    }
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let tail = &bytes[whole..];
    let parses = serde_json::from_slice::<Value>(tail).is_ok_and(|v| v.is_object());
    let torn = open && !tail.is_empty() && !parses;
    if open && !tail.is_empty() && parses {
        f.write_all(b"\n")
            .with_context(|| format!("append {}", path.display()))?;
        w.next = last_item_seq(&bytes) + 1;
    } else {
        w.next = last_item_seq(&bytes[..whole]) + 1;
    }
    if torn {
        let aside = path.with_file_name(TORN_FILE_NAME);
        let mut moved = tail.to_vec();
        moved.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&aside)
            .and_then(|mut a| a.write_all(&moved))
            .with_context(|| format!("append {}", aside.display()))?;
        // An append handle may not truncate on Windows.
        OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|t| t.set_len(whole as u64))
            .with_context(|| format!("truncate {}", path.display()))?;
        let message = format!(
            "The log's last line was cut short ({} bytes), most likely by a crash; it was moved to {TORN_FILE_NAME}.",
            tail.len()
        );
        let notice =
            json!({"item": "error", "data": {"message": message, "notice": true}, "seq": w.next});
        write_line(f, &notice).with_context(|| format!("append {}", path.display()))?;
        w.next += 1;
    }
    w.len = Some(f.metadata()?.len());
    Ok(torn)
}

/// The last item's `seq` in whole lines of a log, an item written before
/// `seq` existed counting as one more than the item before it; 0 for none.
fn last_item_seq(bytes: &[u8]) -> u64 {
    let mut last = 0;
    for line in bytes.split(|b| *b == b'\n') {
        if let Ok(item) = serde_json::from_slice::<Value>(line)
            && item.get("item").is_some()
        {
            last = item_seq(&item, last);
        }
    }
    last
}

/// An item's own `seq`, or one more than `prev` for an item without one.
fn item_seq(item: &Value, prev: u64) -> u64 {
    item.get("seq").and_then(Value::as_u64).unwrap_or(prev + 1)
}

/// Forgets this process's writer for `dir`'s log, as a restart would.
#[cfg(test)]
fn forget(dir: &Path) {
    lock(writers()).remove(&dir.join(FILE_NAME));
}

/// How many times this process synced `dir`'s log to disk.
#[cfg(test)]
fn syncs(dir: &Path) -> u64 {
    lock(&writer(&dir.join(FILE_NAME))).syncs
}

/// Every line of the log, in file order, as parsed JSON, each item with its
/// `seq` (an item written before `seq` existed is given one more than the
/// item before it). A last line with no newline that does not parse is an
/// append still in progress, read while the writer is mid line: it is left
/// out, never an error, so a reader racing a running turn sees the log as it
/// was a moment before. A crash's torn line is the writer's to repair.
pub fn read(dir: &Path) -> Result<Vec<Value>> {
    let path = dir.join(FILE_NAME);
    let bytes = std::fs::read(&path).with_context(|| format!("open {}", path.display()))?;
    let torn = !bytes.ends_with(b"\n");
    let lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    let last = lines.len() - 1;
    let mut items = Vec::new();
    let mut prev = 0;
    for (n, line) in lines.into_iter().enumerate() {
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(mut item) => {
                if item.get("item").is_some() {
                    prev = item_seq(&item, prev);
                    item["seq"] = json!(prev);
                }
                items.push(item);
            }
            Err(_) if torn && n == last => {}
            Err(e) => {
                return Err(e).with_context(|| format!("parse line in {}", path.display()));
            }
        }
    }
    Ok(items)
}

/// The kinds [`read_coalesced`] merges when they follow one another.
const COALESCED: [&str; 2] = ["text.delta", "reasoning"];

/// Just enough of a line to tell a delta: its kind, `seq` and text, read
/// without building the rest of the line. It parses exactly when the line
/// is an object in [`run_kind`]'s shape: `item` a string, `seq` absent,
/// null or an unsigned integer, `data` absent, null or an object whose
/// `text` is absent, null or a string; a repeated key's last value counts,
/// as in a parsed `Value`. Anything else (an array line included, which a
/// derived struct would take) is read the slow way.
struct Light<'a> {
    item: std::borrow::Cow<'a, str>,
    seq: Option<u64>,
    data: Option<LightData<'a>>,
}

impl<'de: 'a, 'a> serde::Deserialize<'de> for Light<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Fields<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Fields<'a> {
            type Value = Light<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a log item object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Light<'a>, M::Error> {
                let (mut item, mut seq, mut data) = (None, None, None);
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "item" => item = Some(map.next_value::<std::borrow::Cow<'de, str>>()?),
                        "seq" => seq = map.next_value::<Option<u64>>()?,
                        "data" => data = map.next_value::<Option<LightData<'de>>>()?,
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                let item = item.ok_or_else(|| serde::de::Error::missing_field("item"))?;
                Ok(Light { item, seq, data })
            }
        }
        d.deserialize_map(Fields(std::marker::PhantomData))
    }
}

/// An object's `text`, every other field skipped; anything but an object
/// does not parse (a derived struct would also take an array).
struct LightData<'a> {
    text: Option<std::borrow::Cow<'a, str>>,
}

impl<'de: 'a, 'a> serde::Deserialize<'de> for LightData<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Fields<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Fields<'a> {
            type Value = LightData<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<LightData<'a>, M::Error> {
                let mut text = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "text" {
                        text = map.next_value::<Option<std::borrow::Cow<'de, str>>>()?;
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(LightData { text })
            }
        }
        d.deserialize_map(Fields(std::marker::PhantomData))
    }
}

/// The run an item joins: `text.delta` or `reasoning` when it is one of
/// those kinds in the shape [`Light`] reads (`seq` absent, null or an
/// unsigned integer; `data` absent, null or an object whose `text` is
/// absent, null or a string), else `None`. The one rule [`read_coalesced`]
/// and [`merged_ends`] share, so an index in one is an index in the other.
pub fn run_kind(item: &Value) -> Option<&'static str> {
    let kind = item.get("item")?.as_str()?;
    let kind = COALESCED.into_iter().find(|k| *k == kind)?;
    let seq_ok = item.get("seq").is_none_or(|s| s.is_null() || s.is_u64());
    let data_ok = match item.get("data") {
        None | Some(Value::Null) => true,
        Some(Value::Object(data)) => data
            .get("text")
            .is_none_or(|t| t.is_null() || t.is_string()),
        Some(_) => false,
    };
    (seq_ok && data_ok).then_some(kind)
}

/// Where each item [`read_coalesced`] gives back ends in the items [`read`]
/// gives back for the same log: entry `i` is the index, in `items`, of the
/// last row merged into item `i`. A fork's `at_item` and a plugin's wait
/// count in the merged array and cut the log through this.
pub fn merged_ends(items: &[Value]) -> Vec<usize> {
    let mut ends: Vec<usize> = Vec::with_capacity(items.len());
    let mut open: Option<&str> = None;
    for (i, item) in items.iter().enumerate() {
        let merges = run_kind(item);
        match (open, merges) {
            (Some(run), Some(k)) if run == k => {
                if let Some(end) = ends.last_mut() {
                    *end = i;
                }
            }
            _ => ends.push(i),
        }
        open = merges;
    }
    ends
}

/// [`read`], with each run of consecutive `text.delta` items merged into
/// one `text.delta` whose text is theirs in order, and each run of
/// consecutive `reasoning` items into one `reasoning`; a merged item
/// carries the run's last `seq`. Same shape, fewer items: what a whole
/// replay and `GET /sessions/{id}` send, so a log written one row per
/// token opens without building a value per token. A reader resuming from
/// a `seq` reads [`read_from`] instead, every item as written.
pub fn read_coalesced(dir: &Path) -> Result<Vec<Value>> {
    let path = dir.join(FILE_NAME);
    let bytes = std::fs::read(&path).with_context(|| format!("open {}", path.display()))?;
    let torn = !bytes.ends_with(b"\n");
    let lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    let last = lines.len() - 1;
    let mut items = Vec::new();
    let mut prev = 0;
    // The run being merged: its kind, text and last `seq`.
    let mut run: Option<(&'static str, String, u64)> = None;
    let close = |run: &mut Option<(&'static str, String, u64)>, items: &mut Vec<Value>| {
        if let Some((kind, text, seq)) = run.take() {
            let data = if kind == "text.delta" {
                json!({"text": text})
            } else {
                json!({})
            };
            items.push(json!({"item": kind, "data": data, "seq": seq}));
        }
    };
    let join = |run: &mut Option<(&'static str, String, u64)>,
                items: &mut Vec<Value>,
                kind: &'static str,
                text: &str,
                seq: u64| {
        match run {
            Some((k, held, last)) if *k == kind => {
                held.push_str(text);
                *last = seq;
            }
            _ => {
                close(run, items);
                *run = Some((kind, text.to_string(), seq));
            }
        }
    };
    for (n, line) in lines.into_iter().enumerate() {
        if line.trim_ascii().is_empty() {
            continue;
        }
        if let Ok(light) = serde_json::from_slice::<Light>(line)
            && let Some(kind) = COALESCED.into_iter().find(|k| *k == light.item)
        {
            prev = light.seq.unwrap_or(prev + 1);
            let text = light.data.and_then(|d| d.text).unwrap_or_default();
            join(&mut run, &mut items, kind, &text, prev);
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(mut item) => {
                // Numbered as `read` numbers it before the rule is asked,
                // so a delta the light read refused for its `seq` alone (a
                // negative one, say) merges exactly as `merged_ends` over
                // `read`'s items merges it.
                if item.get("item").is_some() {
                    prev = item_seq(&item, prev);
                    item["seq"] = json!(prev);
                }
                if let Some(kind) = run_kind(&item) {
                    let text = item["data"]["text"].as_str().unwrap_or_default();
                    join(&mut run, &mut items, kind, text, prev);
                    continue;
                }
                close(&mut run, &mut items);
                items.push(item);
            }
            Err(_) if torn && n == last => {}
            Err(e) => {
                return Err(e).with_context(|| format!("parse line in {}", path.display()));
            }
        }
    }
    close(&mut run, &mut items);
    Ok(items)
}

/// The items in `dir`'s log from byte `offset` on, the offset just past
/// the last whole line read, and how many whole lines did not parse: a
/// reader that keeps the offset reads only what was appended since. A last
/// line still being written is left for the next read; a whole line that
/// does not parse is skipped and counted, so a reader moves past it rather
/// than read it again forever.
pub fn read_from(dir: &Path, offset: u64) -> Result<(Vec<Value>, u64, usize)> {
    let (items, end, skipped) = read_from_at(dir, offset)?;
    Ok((
        items.into_iter().map(|(_, item)| item).collect(),
        end,
        skipped,
    ))
}

/// An item with the byte offset its line starts at.
pub type Placed = (u64, Value);

/// [`read_from`], each item with the byte offset its line starts at, so a
/// reader can keep a `seq` to offset index and read from any item later.
pub fn read_from_at(dir: &Path, offset: u64) -> Result<(Vec<Placed>, u64, usize)> {
    use std::io::{Read, Seek, SeekFrom};
    let path = dir.join(FILE_NAME);
    let mut file =
        std::fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
    file.seek(SeekFrom::Start(offset))
        .with_context(|| format!("seek {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut items = Vec::new();
    let mut skipped = 0;
    // The `seq` before `offset`, read only when an item here has none (a
    // log from before `seq`), so each gets the number `read` gives it.
    let mut prev: Option<u64> = None;
    let mut at = offset;
    for line in bytes[..whole].split(|b| *b == b'\n') {
        let start = at;
        at += line.len() as u64 + 1;
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(mut item) => {
                if item.get("item").is_some() {
                    let before = match prev {
                        Some(p) => p,
                        None if item.get("seq").is_some() => 0,
                        None => last_seq_before(&path, offset)?,
                    };
                    let seq = item_seq(&item, before);
                    item["seq"] = json!(seq);
                    prev = Some(seq);
                }
                items.push((start, item));
            }
            Err(_) => skipped += 1,
        }
    }
    Ok((items, offset + whole as u64, skipped))
}

/// The last item's `seq` in the whole lines before byte `offset`.
fn last_seq_before(path: &Path, offset: u64) -> Result<u64> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let end = (offset as usize).min(bytes.len());
    Ok(last_item_seq(&bytes[..end]))
}

/// The `session` item's `data` in `dir`'s log, parsing lines only up to
/// it (a server log's second line), so a reader racing a long session's
/// appends never parses the rest. `Ok(None)` for a log with no such item (a
/// top level session from before the item existed). A log that cannot be
/// read, or a line before the item that does not parse, a last one still
/// being written included, is read again twice, 50 ms apart, since a read
/// racing an append can fail on Windows, and is an error after that: a
/// session item that never read whole is never taken for a missing one.
pub fn read_session(dir: &Path) -> Result<Option<Value>> {
    let mut retries = 0;
    loop {
        match session_item(dir) {
            Err(_) if retries < 2 => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            read => return read,
        }
    }
}

fn session_item(dir: &Path) -> Result<Option<Value>> {
    let path = dir.join(FILE_NAME);
    let file = std::fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("read {}", path.display()))?
            == 0
        {
            return Ok(None);
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(item) if item["item"] == "session" => return Ok(Some(item["data"].clone())),
            Ok(_) => {}
            Err(e) => {
                return Err(e).with_context(|| format!("parse line in {}", path.display()));
            }
        }
    }
}

/// The `content` a `tool.result` item logs for an own tool's result: the
/// object itself (`apply_patch`'s `{applied, deleted, replaced}`, a
/// reader's `{content}`, `{entries}` or `{matches}`, `docs/omnix.md` 4.10's
/// `tool.result` row) when `capped`, the text the model got, is that
/// object whole, so a client reads its fields; the capped text otherwise.
pub fn result_content(value: &Value, capped: &str) -> Value {
    if value.is_object() && serde_json::to_string(value).is_ok_and(|text| text == capped) {
        value.clone()
    } else {
        Value::String(capped.to_string())
    }
}

/// A logged `tool.result`'s `content` as a provider takes it back: an
/// object (`result_content`, or `agent_done`'s `{child_id, text}`) as the
/// JSON text the model first read, anything else as logged.
pub fn model_content(content: &Value) -> Value {
    if content.is_object() {
        Value::String(content.to_string())
    } else {
        content.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A batch is written whole, each item with its own
    /// `seq` handed to `then` in order, or, when `ok` says no, not at all.
    #[test]
    fn a_batch_is_written_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "s", "work", "p", "m", "t0").unwrap();
        append_item(dir.path(), "user", json!({"text": "hi"})).unwrap();
        let items = vec![
            ("compaction".to_string(), json!({"content": "gist"})),
            ("reminder".to_string(), json!({"text": "r"})),
        ];
        let mut seen = Vec::new();
        let wrote = append_batch_if(dir.path(), &items, &|| false, |k, _, s| {
            seen.push((k.to_string(), s))
        })
        .unwrap();
        assert!(!wrote && seen.is_empty());
        assert_eq!(read(dir.path()).unwrap().len(), 2, "header and user only");
        let wrote = append_batch_if(dir.path(), &items, &|| true, |k, _, s| {
            seen.push((k.to_string(), s))
        })
        .unwrap();
        assert!(wrote);
        assert_eq!(
            seen,
            vec![("compaction".to_string(), 2), ("reminder".to_string(), 3)]
        );
        let kinds: Vec<String> = read(dir.path())
            .unwrap()
            .iter()
            .filter_map(|i| i["item"].as_str().map(str::to_string))
            .collect();
        assert_eq!(kinds, ["user", "compaction", "reminder"]);
        append_item(dir.path(), "user", json!({"text": "next"})).unwrap();
        assert_eq!(last_seq(dir.path()), 4, "the next item continues the batch");
    }

    /// Runs of deltas read back merged, in order, each
    /// with its run's last `seq`; every other item as `read` gives it.
    #[test]
    fn a_coalesced_read_merges_each_run_of_deltas() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "s", "work", "p", "m", "t0").unwrap();
        for (kind, data) in [
            ("user", json!({"text": "hi"})),
            ("text.delta", json!({"text": "a"})),
            ("text.delta", json!({"text": "b"})),
            ("reasoning", json!({})),
            ("reasoning", json!({})),
            ("text.delta", json!({"text": "c"})),
            ("tool.call", json!({"id": "1"})),
            ("text.delta", json!({"text": "d"})),
        ] {
            append_item(dir.path(), kind, data).unwrap();
        }
        // Deltas whose shape `run_kind` refuses stand alone in both reads.
        for (kind, data) in [
            ("text.delta", json!({"text": 7})),
            ("text.delta", json!(["x"])),
            ("text.delta", json!({"text": "e"})),
        ] {
            append_item(dir.path(), kind, data).unwrap();
        }
        let path = dir.path().join(FILE_NAME);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"item\":\"text.delta\",\"data\":{\"text\":\"f\"},\"seq\":-1}\n")
            .unwrap();
        // An array line has no `item` for `read`: it stands alone in every
        // read and breaks the run, so the delta after it starts its own.
        f.write_all(b"[\"text.delta\",5,{\"text\":\"x\"}]\n")
            .unwrap();
        drop(f);
        append_item(dir.path(), "text.delta", json!({"text": "g"})).unwrap();
        let got = read_coalesced(dir.path()).unwrap();
        let raw = read(dir.path()).unwrap();
        let tail: Vec<Value> = got[got.len() - 5..]
            .iter()
            .map(|i| i["data"].clone())
            .collect();
        assert_eq!(
            tail,
            [
                json!({"text": 7}),
                json!(["x"]),
                json!({"text": "ef"}),
                Value::Null,
                json!({"text": "g"})
            ]
        );
        let ends = merged_ends(&raw);
        assert_eq!(ends.len(), got.len());
        for (merged, end) in got.iter().zip(&ends) {
            assert_eq!(
                merged["seq"], raw[*end]["seq"],
                "each merged item ends at its seq"
            );
        }
        assert!(got[got.len() - 2].is_array(), "the array line as it is");
        let shape: Vec<(String, Value, Value)> = got[1..got.len() - 5]
            .iter()
            .map(|i| {
                (
                    i["item"].as_str().unwrap().to_string(),
                    i["data"].clone(),
                    i["seq"].clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("user".into(), json!({"text": "hi"}), json!(1)),
                ("text.delta".into(), json!({"text": "ab"}), json!(3)),
                ("reasoning".into(), json!({}), json!(5)),
                ("text.delta".into(), json!({"text": "c"}), json!(6)),
                ("tool.call".into(), json!({"id": "1"}), json!(7)),
                ("text.delta".into(), json!({"text": "d"}), json!(8)),
            ]
        );
        assert_eq!(
            got[0],
            read(dir.path()).unwrap()[0],
            "the header as read gives it"
        );
    }
    use serde_json::json;

    #[test]
    fn an_uncut_object_result_is_logged_whole_and_read_back_as_its_text() {
        let value = json!({"applied": ["a.txt"], "deleted": [{"path": "a.txt", "lines": 3}]});
        let logged = result_content(&value, &value.to_string());
        assert_eq!(logged, value);
        assert_eq!(model_content(&logged), Value::String(value.to_string()));
        // A cut result stays the text the model got.
        assert_eq!(result_content(&value, "cut"), json!("cut"));
        assert_eq!(model_content(&json!("cut")), json!("cut"));
    }

    #[test]
    fn a_header_then_items_read_back_in_order() {
        let dir = std::env::temp_dir().join(format!("omnix-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_header(&dir, "run1", "work", "anthropic", "claude-sonnet-5", "t0").unwrap();
        append_item(&dir, "assistant", json!({"text": "hi"})).unwrap();
        append_item(&dir, "usage", json!({"input": 10, "output": 5})).unwrap();
        append_item(&dir, "end", json!({"status": "ok"})).unwrap();

        let lines = read(&dir).unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["id"], "run1");
        assert_eq!(lines[0]["v"], 1);
        assert_eq!(lines[1]["item"], "assistant");
        assert_eq!(lines[1]["data"]["text"], "hi");
        assert_eq!(lines[3]["data"]["status"], "ok");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_assistant_message_with_text_tool_use_and_reasoning_round_trips() {
        use crate::model::{Block, Message, Role};

        let dir = std::env::temp_dir().join(format!("omnix-log-blocks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let message = Message {
            role: Role::Assistant,
            content: vec![
                Block::Text {
                    text: "hi there".into(),
                },
                Block::ToolUse {
                    id: "t1".into(),
                    name: "grep".into(),
                    input: json!({"q": "x"}),
                },
                Block::Reasoning {
                    raw: json!({"type": "thinking", "signature": "abc"}),
                },
            ],
        };
        append_item(&dir, "assistant", serde_json::to_value(&message).unwrap()).unwrap();

        let lines = read(&dir).unwrap();
        let got: Message = serde_json::from_value(lines[0]["data"].clone()).unwrap();
        assert_eq!(got.content.len(), 3);
        match &got.content[0] {
            Block::Text { text } => assert_eq!(text, "hi there"),
            other => panic!("expected text, got {other:?}"),
        }
        match &got.content[1] {
            Block::ToolUse { id, name, input } => {
                assert_eq!(id, "t1");
                assert_eq!(name, "grep");
                assert_eq!(input["q"], "x");
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
        match &got.content[2] {
            Block::Reasoning { raw } => assert_eq!(raw["signature"], "abc"),
            other => panic!("expected reasoning, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_torn_last_line_is_left_out_and_a_broken_middle_line_is_an_error() {
        let dir = std::env::temp_dir().join(format!("omnix-log-torn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        append_item(&dir, "user", json!({"text": "hi"})).unwrap();
        let path = dir.join(FILE_NAME);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{{\"item\":\"text.de").unwrap();
        drop(f);
        let lines = read(&dir).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["item"], "user");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f).unwrap();
        append_item(&dir, "turn.done", json!({})).unwrap();
        drop(f);
        assert!(read(&dir).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A turn and a plugin task append to one log at once: every line
    /// stays whole, so the log still reads.
    #[test]
    fn two_writers_on_one_log_never_tear_a_line() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|who| {
                let dir = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    for n in 0..1000 {
                        let text = format!("{who}{n} {}", "x".repeat(200));
                        append_item(&dir, "text.delta", json!({"text": text, "n": n})).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        assert_eq!(read(dir.path()).unwrap().len(), 2001);
    }

    #[test]
    fn appending_to_an_existing_log_never_recreates_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run1");
        assert!(append_item_existing(&run, "hello.x", json!({})).is_err());
        assert!(!run.exists());
        write_header(&run, "run1", "work", "p", "m", "t0").unwrap();
        append_item_existing(&run, "hello.x", json!({"n": 1})).unwrap();
        assert_eq!(read(&run).unwrap()[1]["data"]["n"], 1);
    }

    /// Reading on from a kept offset sees only what was appended since, and
    /// a line still being written waits for the next read.
    #[test]
    fn read_from_an_offset_reads_only_the_whole_lines_appended_since() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        append_item(dir.path(), "user", json!({"text": "a"})).unwrap();
        let (items, end, _) = read_from(dir.path(), 0).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items, read(dir.path()).unwrap());
        append_item(dir.path(), "user", json!({"text": "b"})).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        write!(f, "{{\"item\":\"te").unwrap();
        drop(f);
        let (items, next, _) = read_from(dir.path(), end).unwrap();
        assert_eq!(
            items,
            vec![json!({"item": "user", "data": {"text": "b"}, "seq": 2})]
        );
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        writeln!(f, "xt.delta\",\"data\":{{}}}}").unwrap();
        drop(f);
        let (items, end, skipped) = read_from(dir.path(), next).unwrap();
        assert_eq!(
            items,
            vec![json!({"item": "text.delta", "data": {}, "seq": 3})]
        );
        assert_eq!(skipped, 0);
        // A whole line that never parses is skipped and counted, never
        // read again from the same offset.
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        writeln!(f, "not json").unwrap();
        drop(f);
        append_item(dir.path(), "user", json!({"text": "c"})).unwrap();
        let (items, _, skipped) = read_from(dir.path(), end).unwrap();
        assert_eq!(
            items,
            vec![json!({"item": "user", "data": {"text": "c"}, "seq": 4})]
        );
        assert_eq!(skipped, 1);
    }

    /// The session item is found past a half-written last line, a log
    /// without one reads as `None`, and a log that is gone is an error once
    /// its retries ran out.
    #[test]
    fn read_session_stops_at_the_session_item_and_skips_a_half_written_tail() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run1");
        write_header(&run, "run1", "work", "p", "m", "t0").unwrap();
        assert_eq!(read_session(&run).unwrap(), None);
        let mut f = OpenOptions::new()
            .append(true)
            .open(run.join(FILE_NAME))
            .unwrap();
        write!(f, "{{\"item\":\"sess").unwrap();
        drop(f);
        assert!(
            read_session(&run).is_err(),
            "a torn session line is no top level session"
        );

        let other = dir.path().join("run2");
        write_header(&other, "run2", "work", "p", "m", "t0").unwrap();
        append_item(&other, "session", json!({"parent": "run1"})).unwrap();
        append_item(&other, "user", json!({"text": "hi"})).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(other.join(FILE_NAME))
            .unwrap();
        write!(f, "{{\"item\":\"text.de").unwrap();
        drop(f);
        assert_eq!(
            read_session(&other).unwrap(),
            Some(json!({"parent": "run1"}))
        );
        assert!(read(&other).is_ok(), "`read` agrees the tail is torn");

        let started = std::time::Instant::now();
        assert!(read_session(&dir.path().join("gone")).is_err());
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "a missing log is read three times"
        );
    }

    fn seqs(dir: &Path) -> Vec<Value> {
        read(dir).unwrap()[1..]
            .iter()
            .map(|i| i["seq"].clone())
            .collect()
    }

    /// Each item is written with the next `seq`, the
    /// header with none, and a writer that starts over on the same log (a
    /// new process after a crash) goes on from the last one.
    #[test]
    fn every_item_carries_the_next_seq_and_a_reopened_writer_continues() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        assert_eq!(
            append_seq(dir.path(), "user", json!({"text": "a"})).unwrap(),
            1
        );
        append_item(dir.path(), "text.delta", json!({"text": "b"})).unwrap();
        forget(dir.path());
        assert_eq!(append_seq(dir.path(), "turn.done", json!({})).unwrap(), 3);
        assert_eq!(read(dir.path()).unwrap()[0].get("seq"), None);
        assert_eq!(seqs(dir.path()), [json!(1), json!(2), json!(3)]);
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(text.matches("\"seq\":").count(), 3, "written, not inferred");
        assert_eq!(last_seq(dir.path()), 3);
    }

    /// A log written before `seq` existed reads as if each item carried its
    /// position, and the next item continues from there.
    #[test]
    fn a_log_from_before_seq_reads_with_positions_and_continues_from_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            "{\"v\":1}\n{\"item\":\"user\",\"data\":{}}\n{\"item\":\"turn.done\",\"data\":{}}\n",
        )
        .unwrap();
        assert_eq!(seqs(dir.path()), [json!(1), json!(2)]);
        assert_eq!(append_seq(dir.path(), "user", json!({})).unwrap(), 3);
    }

    /// A last line a crash cut short is moved to `log.jsonl.torn` on open
    /// and logged as a notice, never left for the next append to run into,
    /// whether the open is an explicit `repair` or a writer's first append.
    #[test]
    fn a_torn_tail_is_moved_aside_and_logged_as_a_notice_on_open() {
        for explicit in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
            append_item(dir.path(), "user", json!({"text": "hi"})).unwrap();
            let path = dir.path().join(FILE_NAME);
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            write!(f, "{{\"item\":\"text.de").unwrap();
            drop(f);
            forget(dir.path());
            if explicit {
                assert!(repair(dir.path()).unwrap(), "a torn tail was repaired");
                assert!(!repair(dir.path()).unwrap(), "and only once");
            } else {
                append_item(dir.path(), "turn.done", json!({})).unwrap();
            }
            let torn = std::fs::read_to_string(dir.path().join(TORN_FILE_NAME)).unwrap();
            assert_eq!(torn, "{\"item\":\"text.de\n");
            let items = read(dir.path()).unwrap();
            assert_eq!(items[2]["item"], "error", "{items:?}");
            assert_eq!(items[2]["data"]["notice"], true);
            assert_eq!(items[2]["seq"], 2);
            assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
            if !explicit {
                assert_eq!(items[3]["item"], "turn.done");
                assert_eq!(items[3]["seq"], 3);
            }
        }
    }

    /// A last item a crash left whole but without its newline parses: it is
    /// kept and given its newline on open, never moved aside.
    #[test]
    fn a_whole_last_item_without_its_newline_is_kept_on_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            "{\"v\":1}\n{\"item\":\"user\",\"data\":{},\"seq\":1}",
        )
        .unwrap();
        assert!(!repair(dir.path()).unwrap());
        assert!(!dir.path().join(TORN_FILE_NAME).exists());
        assert_eq!(append_seq(dir.path(), "turn.done", json!({})).unwrap(), 2);
        assert_eq!(seqs(dir.path()), [json!(1), json!(2)]);
    }

    /// The lag path's `last_seq` only reads: a torn tail is left for the
    /// open to repair, and the number counts whole items only.
    #[test]
    fn last_seq_never_repairs_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        append_item(dir.path(), "user", json!({})).unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{{\"item\":\"te").unwrap();
        drop(f);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(last_seq(dir.path()), 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!dir.path().join(TORN_FILE_NAME).exists());
    }

    /// `read_from` numbers a log from before `seq` as `read` does, from
    /// any offset.
    #[test]
    fn read_from_fills_seq_for_a_log_from_before_seq() {
        let dir = tempfile::tempdir().unwrap();
        let head = "{\"v\":1}\n{\"item\":\"user\",\"data\":{}}\n";
        std::fs::write(
            dir.path().join(FILE_NAME),
            format!("{head}{{\"item\":\"usage\",\"data\":{{}}}}\n"),
        )
        .unwrap();
        let (items, _, _) = read_from(dir.path(), 0).unwrap();
        assert_eq!(items[1]["seq"], 1);
        assert_eq!(items[2]["seq"], 2);
        let (items, _, _) = read_from(dir.path(), head.len() as u64).unwrap();
        assert_eq!(items, vec![json!({"item": "usage", "data": {}, "seq": 2})]);
    }

    /// `append_then` hands each item on under the writer
    /// lock, so two threads writing one log at once hand them on in `seq`
    /// order.
    #[test]
    fn two_writers_hand_items_on_in_seq_order() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let (dir, tx) = (dir.path().to_path_buf(), tx.clone());
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        append_then(&dir, "text.delta", json!({}), |seq| tx.send(seq).unwrap())
                            .unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        drop(tx);
        let got: Vec<u64> = rx.iter().collect();
        assert_eq!(got, (1..=1000).collect::<Vec<_>>());
    }

    /// The writer syncs the file to disk at every
    /// `turn.done` and before a proposal (`approval.needed`) can be
    /// answered, and on no other item.
    #[test]
    fn the_writer_syncs_at_turn_done_and_approval_needed_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        write_header(dir.path(), "run1", "work", "p", "m", "t0").unwrap();
        for kind in ["user", "text.delta", "tool.call", "usage"] {
            append_item(dir.path(), kind, json!({})).unwrap();
        }
        assert_eq!(syncs(dir.path()), 0);
        append_item(dir.path(), "approval.needed", json!({})).unwrap();
        assert_eq!(syncs(dir.path()), 1);
        append_item(dir.path(), "decision", json!({})).unwrap();
        append_item_existing(dir.path(), "turn.done", json!({})).unwrap();
        assert_eq!(syncs(dir.path()), 2);
    }

    #[test]
    fn reading_a_run_that_never_started_is_an_error_not_an_empty_log() {
        let dir = std::env::temp_dir().join("omnix-log-test-missing-xyz");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read(&dir).is_err());
    }
}

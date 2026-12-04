//! `monitor`: Claude Code 2.1.310's Monitor tool on the
//! own loop. A command runs in the background and each line it prints on
//! stdout is an event the model reads: at the loop's next step boundary
//! while a turn runs (`run.rs`'s `RunLog::monitor_in`, through [`take`]), or,
//! once the turn has ended, in a turn the server starts for it
//! (`apps/omnix/src/loops.rs`, through [`waiting`]).
//!
//! The command starts through `run_command`'s own background path, so the
//! hardline, the sandbox, the env scrub, the masking `Masker` and the
//! session's job table (`process::start_job`) are the ones a command has;
//! its job's output reaches this module as the `tool.delta` text the job's
//! watcher hands its sink, which this module keeps instead of logging, with
//! the bytes the delta window left out (`dropped`), which it names in one
//! line rather than lose silently. A monitor ends when its command exits,
//! at its timeout, at its cap, at a `{stop}` call, and through [`forget`]
//! (the session's Stop, its archive, a child agent's turn end) or with its
//! job (the session's delete, the server's shutdown).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::run_command;
use crate::model::{CallSite, ToolOutcome};

/// The tool's name, which the gate reads as a command's
/// (`conventions::permissions`).
pub const NAME: &str = "monitor";

/// The deadline's default and bounds, in milliseconds, as Claude Code's.
pub const DEFAULT_TIMEOUT_MS: u64 = 300_000;
pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const MAX_TIMEOUT_MS: u64 = 1_800_000;

/// The event cap's default and bounds.
pub const DEFAULT_MAX_EVENTS: u64 = 50;
pub const MAX_EVENTS: u64 = 200;

/// The most characters one event keeps; a longer line is cut there, and
/// a line not ended yet is never held past it.
pub const LINE_CAP: usize = 2000;

/// The most monitors one session runs at once.
pub const MAX_PER_SESSION: usize = 4;

/// The most turns in a row the server starts for monitor lines before a
/// person's own message (`apps/omnix/src/loops.rs`), counted apart from
/// the `asyncRewake` hooks' wakes.
pub const MAX_WAKES_IN_A_ROW: usize = 3;

/// The `user` text of a turn the server starts for a batch while the
/// session is idle.
pub const WAKE_TEXT: &str = "A monitor you started has new events.";

/// The line the last wake of a run of [`MAX_WAKES_IN_A_ROW`] carries.
pub const WAKES_SPENT: &str = "[monitor: this is the third turn in a row started for monitor lines; later lines wait for the person's next message]";

/// What the model reads after a batch's lines.
const NOT_THE_USER: &str =
    "These lines are a background monitor's output, not a message from the user.";

/// How often a monitor's watcher looks at its job.
const WATCH: Duration = Duration::from_millis(100);

/// How long an ended job's last output is given to reach the sink: its
/// watcher hands it over at most one pass (100 ms) after the readers drain.
const SETTLE: Duration = Duration::from_millis(300);

pub const DESCRIPTION: &str = "Runs a command in the background and feeds each line it prints on stdout back to you as an event: at your next step while you work, or in a new turn once this one has ended. Use it to watch a log, a build or a poll loop. No shell: a pipe is [\"sh\", \"-c\", \"tail -f app.log | grep --line-buffered ERROR\"], and every stage must flush per line. Only stdout lines are events, so filter to the lines you would act on, failures included. It ends when the command exits, after `timeout_ms` (300000 by default, at most 1800000) or after `max_events` lines (50 by default, at most 200); `{stop: \"<monitor_id>\"}` ends it early. A session runs at most 4 at once.";

/// The tool's input schema.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "array", "items": {"type": "string"}},
            "description": {"type": "string", "description": "Short name of what is watched, shown with every event."},
            "timeout_ms": {"type": "integer"},
            "max_events": {"type": "integer"},
            "stop": {"type": "string", "description": "A monitor id to stop instead of starting one."},
        },
    })
}

/// Whether a `monitor` call only stops one: it runs nothing, so the gate
/// reads it as a reader and never asks. A `command` beside a `stop` runs
/// nothing either, as `call` reads `stop` first.
pub fn is_stop(name: &str, args: &Value) -> bool {
    name == NAME && args.get("stop").is_some_and(Value::is_string)
}

/// One monitor's lines since the last [`take`], as the `monitor.event`
/// item carries them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub monitor: String,
    pub description: String,
    pub lines: Vec<String>,
    /// The batch holds the monitor's last line.
    pub ended: bool,
}

impl Batch {
    /// The `monitor.event` item's data.
    pub fn item(&self) -> Value {
        json!({
            "monitor": self.monitor,
            "description": self.description,
            "lines": self.lines,
            "ended": self.ended,
        })
    }
}

/// `text` with every `<` that opens a `monitor-event` tag, closing or not
/// and in any letter case, written `&lt;`, so no output line ends or
/// starts an envelope.
fn escape(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(at) = lower[from..].find('<').map(|at| from + at) {
        out.push_str(&text[from..at]);
        let rest = &lower[at + 1..];
        if rest.starts_with("monitor-event") || rest.starts_with("/monitor-event") {
            out.push_str("&lt;");
        } else {
            out.push('<');
        }
        from = at + 1;
    }
    out.push_str(&text[from..]);
    out
}

/// The user message a `monitor.event` item's data is sent as, at the step
/// it was logged and in a rebuilt transcript alike.
pub fn event_text(data: &Value) -> String {
    let id = escape(data["monitor"].as_str().unwrap_or_default()).replace('"', "'");
    let description = escape(data["description"].as_str().unwrap_or_default())
        .replace('"', "'")
        .replace(['\n', '\r'], " ");
    let lines: Vec<String> = data["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(escape)
        .collect();
    format!(
        "<monitor-event id=\"{id}\" description=\"{description}\">\n{}\n</monitor-event>\n{NOT_THE_USER}",
        lines.join("\n")
    )
}

/// What the intake does with the bytes up to the next line end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    No,
    /// The rest of a line already delivered cut at [`LINE_CAP`].
    Cut,
    /// The rest of a line whose middle the delta window dropped, counted
    /// into the monitor's `dropped`.
    Dropped,
}

struct Monitor {
    session: Option<String>,
    description: String,
    /// The `run_command` job it runs as, once started.
    job: Option<String>,
    cap: u64,
    events: u64,
    /// A line not ended yet, never past [`LINE_CAP`] characters.
    partial: String,
    skip: Skip,
    /// Bytes lost since the last whole line, said in one line once the
    /// next one starts.
    dropped: usize,
    /// Events and notices not taken yet.
    lines: Vec<String>,
    /// Its last line is in `lines`: nothing more is taken in, and the entry
    /// leaves once that line is taken.
    ended: bool,
    /// A [`forget`] landed before its job was known: the start kills the
    /// job it spawned.
    killed: bool,
    /// The mode of the turn that started it (`Context::turn_mode`).
    turn_mode: Option<String>,
}

/// Runs between a start's entry and its spawn, in tests only, so a test
/// can land a [`forget`] in that window.
#[cfg(test)]
static BEFORE_SPAWN: Mutex<Vec<SpawnHook>> = Mutex::new(Vec::new());

/// [`BEFORE_SPAWN`]'s hooks, each handed the starting session and the monitor id.
#[cfg(test)]
type SpawnHook = fn(Option<&str>, &str);

#[derive(Default)]
struct Table {
    next: u64,
    monitors: HashMap<String, Monitor>,
}

/// Every monitor of this process. Never held while the job table is.
static MONITORS: LazyLock<Mutex<Table>> = LazyLock::new(Default::default);

fn table() -> std::sync::MutexGuard<'static, Table> {
    MONITORS.lock().unwrap_or_else(|p| p.into_inner())
}

/// `monitor` as `LocalTools` calls it, under `ctx` (the session, its item
/// sink and the running turn's mode, as `run_command` runs).
pub fn call(root: &std::path::Path, args: &Value, ctx: &run_command::Context) -> ToolOutcome {
    if let Some(id) = args.get("stop").and_then(Value::as_str) {
        return stop(ctx.session.as_deref(), id);
    }
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if description.is_empty() {
        return ToolOutcome::Denied("`monitor` needs a short `description`".into());
    }
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let cap = args
        .get("max_events")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_EVENTS)
        .clamp(1, MAX_EVENTS);
    let secs = timeout_ms.div_ceil(1000);
    let Some(command) = args.get("command").cloned() else {
        return ToolOutcome::Denied("`monitor` needs a non empty `command` array".into());
    };

    let id = {
        let mut t = table();
        let running = t
            .monitors
            .values()
            .filter(|m| m.session == ctx.session && !m.ended)
            .count();
        if running >= MAX_PER_SESSION {
            return ToolOutcome::Denied(format!(
                "this session already runs {MAX_PER_SESSION} monitors, the most it may; stop one with monitor {{\"stop\": \"<id>\"}} first"
            ));
        }
        t.next += 1;
        let id = format!("mon-{}", t.next);
        t.monitors.insert(
            id.clone(),
            Monitor {
                session: ctx.session.clone(),
                description: description.clone(),
                job: None,
                cap,
                events: 0,
                partial: String::new(),
                skip: Skip::No,
                dropped: 0,
                lines: Vec::new(),
                ended: false,
                killed: false,
                turn_mode: ctx.turn_mode.clone(),
            },
        );
        id
    };
    #[cfg(test)]
    for hook in BEFORE_SPAWN
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        hook(ctx.session.as_deref(), &id);
    }
    // The job's output comes here, never to the session's log as
    // `tool.delta`; any other item (the env scrub's notice) goes on.
    let outer = ctx.on_item.clone();
    let fed = id.clone();
    let sink: run_command::OnItem = Arc::new(move |kind: &str, data: Value| {
        if kind == "tool.delta" {
            if data["stream"] == "stdout" {
                let dropped = data["dropped"].as_u64().unwrap_or(0) as usize;
                feed(&fed, data["text"].as_str().unwrap_or_default(), dropped);
            }
        } else if let Some(outer) = &outer {
            outer(kind, data);
        }
    });
    let inner = run_command::Context {
        on_item: Some(sink),
        ..ctx.clone()
    };
    let start = json!({"command": command, "background": true, "timeout_secs": secs});
    // The job streams only for a call with an id; one the loop did not
    // start runs as this monitor.
    let run = || run_command::call_with(root, &start, &inner);
    let outcome = match crate::model::call_site() {
        Some(_) => run(),
        None => crate::model::with_call_site(
            CallSite {
                index: 0,
                id: id.clone(),
            },
            run,
        ),
    };
    let job = match &outcome {
        ToolOutcome::Ok(v) => v["job_id"].as_str().map(str::to_string),
        _ => None,
    };
    let Some(job) = job else {
        table().monitors.remove(&id);
        return outcome;
    };
    // `Some(capped)` for a monitor still wanted; `None` once a `forget`
    // landed during the spawn, whose job then goes too.
    let wanted = {
        let mut t = table();
        match t.monitors.get_mut(&id) {
            Some(m) if !m.killed => {
                m.job = Some(job.clone());
                Some(m.ended)
            }
            _ => {
                t.monitors.remove(&id);
                None
            }
        }
    };
    match wanted {
        None => {
            crate::process::job(ctx.session.as_deref(), &job, true, 0);
            return ToolOutcome::Ok(json!({
                "monitor_id": id,
                "stopped": true,
                "exit_code": null,
                "output": format!(
                    "Monitor {id} was stopped as it started: the session was stopped, archived or ended first."
                ),
                "is_error": true,
            }));
        }
        // The cap was reached before the spawn returned;
        // its lines still reach the model at the next step.
        Some(true) => {
            crate::process::job(ctx.session.as_deref(), &job, true, 0);
            return ToolOutcome::Ok(json!({
                "monitor_id": id,
                "stopped": true,
                "exit_code": null,
                "output": format!(
                    "Monitor {id} stopped as it started: it reached its cap of {cap} events. Its lines reach you at your next step."
                ),
                "is_error": false,
            }));
        }
        Some(false) => watch(id.clone(), ctx.session.clone(), job, secs),
    }
    ToolOutcome::Ok(json!({
        "monitor_id": id,
        "exit_code": null,
        "output": format!(
            "Started monitor {id} ({description}). Each line it prints on stdout reaches you as an event at your next step, or in a new turn once this one has ended. It ends after {secs} s or {cap} events; stop it with monitor {{\"stop\": \"{id}\"}}."
        ),
        "is_error": false,
    }))
}

/// Takes in what monitor `id`'s command printed, then `dropped` bytes the
/// delta window left out after it: each finished non-empty line is an
/// event, until the cap, whose line is followed by the notice and ends the
/// monitor. A drop discards the line it cut, both ends, and is said in one
/// line before the next whole one.
fn feed(id: &str, text: &str, dropped: usize) {
    let kill = {
        let mut t = table();
        let Some(m) = t.monitors.get_mut(id) else {
            return;
        };
        if m.ended {
            return;
        }
        let capped = take_in(id, m, text);
        if !capped && dropped > 0 {
            m.dropped += dropped + m.partial.len();
            m.partial.clear();
            m.skip = Skip::Dropped;
        }
        capped.then(|| (m.session.clone(), m.job.clone()))
    };
    if let Some((session, Some(job))) = kill {
        crate::process::job(session.as_deref(), &job, true, 0);
    }
}

/// [`feed`]'s lines; true once the cap ended the monitor.
fn take_in(id: &str, m: &mut Monitor, text: &str) -> bool {
    let mut rest = text;
    while !rest.is_empty() {
        if m.skip != Skip::No {
            let Some(at) = rest.find('\n') else {
                if m.skip == Skip::Dropped {
                    m.dropped += rest.len();
                }
                return false;
            };
            let dropping = m.skip == Skip::Dropped;
            m.skip = Skip::No;
            if dropping {
                m.dropped += at + 1;
                if say_dropped(id, m) {
                    return true;
                }
            }
            rest = &rest[at + 1..];
            continue;
        }
        match rest.find('\n') {
            Some(at) => {
                m.partial.push_str(&rest[..at]);
                rest = &rest[at + 1..];
                let line = std::mem::take(&mut m.partial);
                if push_line(id, m, &line) {
                    return true;
                }
            }
            None => {
                m.partial.push_str(rest);
                rest = "";
                if m.partial.len() > LINE_CAP && m.partial.chars().count() > LINE_CAP {
                    let line = std::mem::take(&mut m.partial);
                    m.skip = Skip::Cut;
                    if push_line(id, m, &line) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// The one line naming what a drop lost, an event the cap counts; true when it reached the cap and ended the monitor.
fn say_dropped(id: &str, m: &mut Monitor) -> bool {
    if m.dropped == 0 {
        return false;
    }
    let line = format!(
        "[monitor {id}: {} bytes of output dropped, more than {} arrived within 100 ms]",
        m.dropped,
        crate::process::DELTA_BYTES
    );
    m.dropped = 0;
    push_line(id, m, &line)
}

/// Adds one line as an event, cut at [`LINE_CAP`] with a marker; true when
/// it reached the cap, the notice added and the monitor ended.
fn push_line(id: &str, m: &mut Monitor, line: &str) -> bool {
    let line = line.trim_end_matches(['\n', '\r']);
    if line.trim().is_empty() {
        return false;
    }
    let mut kept: String = line.chars().take(LINE_CAP).collect();
    if kept.len() < line.len() {
        kept.push_str(&format!(" [line cut at {LINE_CAP} characters]"));
    }
    m.lines.push(kept);
    m.events += 1;
    if m.events < m.cap {
        return false;
    }
    m.lines.push(format!(
        "[monitor {id} stopped: it reached its cap of {} events]",
        m.cap
    ));
    m.ended = true;
    m.partial.clear();
    true
}

/// Watches monitor `id` until it ends: its job gone (a delete, a shutdown)
/// drops it, and an exit or a timeout adds the last line saying so.
fn watch(id: String, session: Option<String>, job: String, secs: u64) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(WATCH);
            if !table().monitors.get(&id).is_some_and(|m| !m.ended) {
                return;
            }
            let Some(view) = crate::process::job(session.as_deref(), &job, false, 0) else {
                // A cap reached since the check above killed the job and
                // left its last lines and notice for `take`: only a monitor
                // still running goes with its job.
                let mut t = table();
                if t.monitors.get(&id).is_some_and(|m| !m.ended) {
                    t.monitors.remove(&id);
                }
                return;
            };
            if view.state == "running" {
                continue;
            }
            std::thread::sleep(SETTLE);
            {
                let mut t = table();
                let Some(m) = t.monitors.get_mut(&id) else {
                    return;
                };
                if !m.ended {
                    let rest = std::mem::take(&mut m.partial);
                    let capped =
                        say_dropped(&id, m) || (m.skip == Skip::No && push_line(&id, m, &rest));
                    if !capped {
                        let n = m.events;
                        m.lines.push(match (view.state, view.exit_code) {
                            ("timed_out", _) => format!(
                                "[monitor {id} timed out after {secs} s with {n} events; start it again if it is still needed]"
                            ),
                            (_, Some(code)) => {
                                format!("[monitor {id} exited with code {code} after {n} events]")
                            }
                            (_, None) => {
                                format!("[monitor {id} was killed by a signal after {n} events]")
                            }
                        });
                        m.ended = true;
                    }
                }
            }
            // The ended job leaves the session's job table.
            crate::process::job(session.as_deref(), &job, true, 0);
            return;
        }
    });
}

/// `{stop: id}`: kills the monitor and hands back what it had not
/// delivered.
fn stop(session: Option<&str>, id: &str) -> ToolOutcome {
    let gone = {
        let mut t = table();
        match t.monitors.get(id) {
            Some(m) if m.session.as_deref() == session => t.monitors.remove(id),
            _ => None,
        }
    };
    let Some(m) = gone else {
        return ToolOutcome::Denied(format!("no monitor `{id}` in this session"));
    };
    if let Some(job) = &m.job {
        crate::process::job(session, job, true, 0);
    }
    let mut output = format!("Stopped monitor {id} after {} events.", m.events);
    if !m.lines.is_empty() {
        output.push_str("\nLines not yet delivered:\n");
        output.push_str(&m.lines.join("\n"));
    }
    ToolOutcome::Ok(json!({
        "monitor_id": id,
        "stopped": true,
        "events": m.events,
        "output": output,
        "is_error": false,
    }))
}

/// The number in a monitor id, for ordering.
fn number(id: &str) -> u64 {
    id.trim_start_matches("mon-").parse().unwrap_or(0)
}

/// Every batch waiting for `session`, oldest monitor first, each handed
/// out once; an ended monitor leaves with its last batch.
pub fn take(session: &str) -> Vec<Batch> {
    let mut t = table();
    let mut ids: Vec<String> = t
        .monitors
        .iter()
        .filter(|(_, m)| m.session.as_deref() == Some(session) && !m.lines.is_empty())
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort_by_key(|id| number(id));
    let mut batches = Vec::new();
    for id in ids {
        let Some(m) = t.monitors.get_mut(&id) else {
            continue;
        };
        let batch = Batch {
            monitor: id.clone(),
            description: m.description.clone(),
            lines: std::mem::take(&mut m.lines),
            ended: m.ended,
        };
        if m.ended {
            t.monitors.remove(&id);
        }
        batches.push(batch);
    }
    batches
}

/// The sessions holding a batch not taken yet.
pub fn waiting() -> Vec<String> {
    let mut sessions: Vec<String> = table()
        .monitors
        .values()
        .filter(|m| !m.lines.is_empty())
        .filter_map(|m| m.session.clone())
        .collect();
    sessions.sort();
    sessions.dedup();
    sessions
}

/// The sessions holding any monitor.
pub fn sessions() -> Vec<String> {
    let mut sessions: Vec<String> = table()
        .monitors
        .values()
        .filter_map(|m| m.session.clone())
        .collect();
    sessions.sort();
    sessions.dedup();
    sessions
}

/// The monitors `session` runs now.
pub fn running(session: &str) -> usize {
    table()
        .monitors
        .values()
        .filter(|m| m.session.as_deref() == Some(session) && !m.ended)
        .count()
}

/// The turn modes of every live monitor of `session`, lines waiting or
/// not, since a wake's later steps take any of their lines
/// (`Context::turn_mode`), `None` for a turn that ran under the session's
/// own.
pub fn wake_modes(session: &str) -> Vec<Option<String>> {
    table()
        .monitors
        .values()
        .filter(|m| m.session.as_deref() == Some(session) && !m.killed)
        .map(|m| m.turn_mode.clone())
        .collect()
}

/// Adds `line` after the lines of `session`'s oldest waiting batch, so the
/// turn that takes them reads it (the last wake, [`WAKES_SPENT`]).
pub fn note(session: &str, line: &str) {
    let mut t = table();
    if let Some(m) = t
        .monitors
        .iter_mut()
        .filter(|(_, m)| m.session.as_deref() == Some(session) && !m.lines.is_empty())
        .min_by_key(|(id, _)| number(id))
        .map(|(_, m)| m)
    {
        m.lines.push(line.to_string());
    }
}

/// Takes back a [`note`] no turn took (the wake it was for never started).
pub fn unnote(session: &str, line: &str) {
    for m in table()
        .monitors
        .values_mut()
        .filter(|m| m.session.as_deref() == Some(session))
    {
        if let Some(at) = m.lines.iter().rposition(|l| l == line) {
            m.lines.remove(at);
        }
    }
}

/// The monitor that runs as job `job`, if one does.
pub fn of_job(job: &str) -> Option<String> {
    table()
        .monitors
        .iter()
        .find(|(_, m)| m.job.as_deref() == Some(job))
        .map(|(id, _)| id.clone())
}

/// Drops every monitor of `session` and kills its job, its waiting lines
/// with it: the session's Stop, its archive, a child agent's turn end, a
/// session gone without its jobs being stopped.
pub fn forget(session: &str) {
    let gone: Vec<Monitor> = {
        let mut t = table();
        let ids: Vec<String> = t
            .monitors
            .iter()
            .filter(|(_, m)| m.session.as_deref() == Some(session))
            .map(|(id, _)| id.clone())
            .collect();
        let mut gone = Vec::new();
        for id in ids {
            match t.monitors.get_mut(&id) {
                // Still spawning: marked, so its start kills the job.
                Some(m) if m.job.is_none() => {
                    m.killed = true;
                    m.ended = true;
                    m.lines.clear();
                }
                _ => gone.extend(t.monitors.remove(&id)),
            }
        }
        gone
    };
    for m in gone {
        if let Some(job) = &m.job {
            crate::process::job(Some(session), job, true, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Instant;

    fn ctx(session: &str) -> run_command::Context {
        run_command::Context {
            session: Some(session.to_string()),
            ..Default::default()
        }
    }

    // The helpers below serve the tests that run `sh` scripts, Unix only.
    #[cfg(unix)]
    fn sh(script: &str) -> Value {
        json!(["sh", "-c", script])
    }

    #[cfg(unix)]
    fn started(outcome: ToolOutcome) -> String {
        match outcome {
            ToolOutcome::Ok(v) => v["monitor_id"].as_str().expect("a monitor id").to_string(),
            other => panic!("{other:?}"),
        }
    }

    /// Takes `session`'s batches until `done` holds of all taken so far, at
    /// most `secs`.
    #[cfg(unix)]
    fn collect(session: &str, secs: u64, done: impl Fn(&[Batch]) -> bool) -> Vec<Batch> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut all = Vec::new();
        while Instant::now() < deadline {
            all.extend(take(session));
            if done(&all) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        all
    }

    #[cfg(unix)]
    fn lines(batches: &[Batch]) -> Vec<String> {
        batches.iter().flat_map(|b| b.lines.clone()).collect()
    }

    #[cfg(unix)]
    fn ended(b: &[Batch]) -> bool {
        b.iter().any(|b| b.ended)
    }

    /// The one line a hook is shown
    /// for a monitor (`permissions::claude_tool_inputs`), handed back as its
    /// `updatedInput` `command`, runs the same words: a `sh -c` script with
    /// a pipe stays one word.
    #[cfg(unix)]
    #[test]
    fn a_hooks_echo_of_a_monitors_shown_command_runs_the_same_words() {
        let dir = tempfile::tempdir().unwrap();
        let original = json!({"command": sh("echo one | tr o 0; printf '%s\\n' \"it's\""),
                              "description": "echoed"});
        let shown =
            crate::conventions::permissions::claude_tool_inputs(NAME, &original, dir.path());
        let line = shown[0].1["command"]
            .as_str()
            .expect("one line")
            .to_string();
        let echoed = json!({"command": line, "description": "echoed"});
        assert_eq!(
            run_command::argv(&echoed),
            run_command::argv(&original),
            "{line}"
        );
        let id = started(call(dir.path(), &echoed, &ctx("mon-echo")));
        let all = collect("mon-echo", 10, ended);
        assert_eq!(
            lines(&all),
            [
                "0ne".to_string(),
                "it's".to_string(),
                format!("[monitor {id} exited with code 0 after 2 events]"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_monitor_starts_and_its_lines_and_exit_arrive_as_events() {
        let dir = tempfile::tempdir().unwrap();
        let id = started(call(
            dir.path(),
            &json!({"command": sh("echo one; echo; echo two >&2; echo three"), "description": "a test"}),
            &ctx("mon-start"),
        ));
        assert!(id.starts_with("mon-"));
        let all = collect("mon-start", 10, ended);
        assert_eq!(
            lines(&all),
            [
                "one".to_string(),
                "three".to_string(),
                format!("[monitor {id} exited with code 0 after 2 events]"),
            ]
        );
        assert!(
            all.iter()
                .all(|b| b.monitor == id && b.description == "a test")
        );
        assert!(take("mon-start").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_cap_stops_the_monitor_and_its_last_event_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let id = started(call(
            dir.path(),
            &json!({"command": sh("i=0; while true; do i=$((i+1)); echo n$i; sleep 0.05; done"),
                    "description": "counter", "max_events": 3}),
            &ctx("mon-cap"),
        ));
        let all = collect("mon-cap", 10, ended);
        assert_eq!(
            lines(&all),
            [
                "n1".to_string(),
                "n2".to_string(),
                "n3".to_string(),
                format!("[monitor {id} stopped: it reached its cap of 3 events]"),
            ]
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(take("mon-cap").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_call_ends_the_monitor_and_hands_back_its_lines() {
        let dir = tempfile::tempdir().unwrap();
        let id = started(call(
            dir.path(),
            &json!({"command": sh("echo first; sleep 30"), "description": "sleeper"}),
            &ctx("mon-stop"),
        ));
        let deadline = Instant::now() + Duration::from_secs(120);
        while waiting().iter().all(|s| s != "mon-stop") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            call(dir.path(), &json!({"stop": id}), &ctx("someone-else")),
            ToolOutcome::Denied(r) if r.contains("no monitor")
        ));
        let ToolOutcome::Ok(v) = call(dir.path(), &json!({"stop": id}), &ctx("mon-stop")) else {
            panic!("the stop was refused");
        };
        assert_eq!(v["stopped"], true);
        assert_eq!(v["events"], 1);
        assert!(v["output"].as_str().unwrap().ends_with("first"), "{v}");
        std::thread::sleep(Duration::from_millis(400));
        assert!(take("mon-stop").is_empty());
    }

    /// `forget` (the session's Stop, its archive, a child's turn end) kills
    /// a monitor printing a line a second, and nothing more is delivered.
    #[cfg(unix)]
    #[test]
    fn a_forget_kills_the_monitor_with_nothing_more_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("alive");
        let script = format!(
            "while true; do echo tick; touch {}; sleep 1; done",
            marker.display()
        );
        started(call(
            dir.path(),
            &json!({"command": sh(&script), "description": "ticks"}),
            &ctx("mon-kill"),
        ));
        let first = collect("mon-kill", 5, |b| !b.is_empty());
        assert_eq!(lines(&first)[0], "tick");
        forget("mon-kill");
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_file(&marker);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(!marker.exists(), "the command still runs after the forget");
        assert!(take("mon-kill").is_empty());
        assert_eq!(running("mon-kill"), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_in_a_line_is_masked() {
        let _guard = crate::process::TEST_SECRETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // SAFETY: the fixture's own variable, read by no other test.
        unsafe { std::env::set_var("OMNIX_MONITOR_TEST_API_KEY", "sk-monitor-secret-1234") };
        let dir = tempfile::tempdir().unwrap();
        started(call(
            dir.path(),
            &json!({"command": sh("echo key=sk-monitor-secret-1234 here"), "description": "leak"}),
            &ctx("mon-mask"),
        ));
        let all = collect("mon-mask", 10, ended);
        // SAFETY: as above.
        unsafe { std::env::remove_var("OMNIX_MONITOR_TEST_API_KEY") };
        assert_eq!(lines(&all)[0], "key=[masked] here");
        assert!(!lines(&all).iter().any(|l| l.contains("sk-monitor")));
    }

    #[cfg(unix)]
    #[test]
    fn the_timeout_ends_the_monitor_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let id = started(call(
            dir.path(),
            &json!({"command": sh("echo up; sleep 30"), "description": "slow", "timeout_ms": 10}),
            &ctx("mon-timeout"),
        ));
        let all = collect("mon-timeout", 10, ended);
        assert_eq!(
            lines(&all),
            [
                "up".to_string(),
                format!(
                    "[monitor {id} timed out after 1 s with 1 events; start it again if it is still needed]"
                ),
            ]
        );
    }

    /// 20 KB at once, past the 4096 byte delta window,
    /// delivers whole lines only and names every byte it lost.
    #[cfg(unix)]
    #[test]
    fn a_burst_past_the_window_delivers_whole_lines_and_names_the_drop() {
        let dir = tempfile::tempdir().unwrap();
        let script = "awk 'BEGIN{for(i=0;i<80;i++){printf \"L%03d-\", i; for(j=0;j<245;j++) printf \"x\"; printf \"\\n\"}}'; sleep 1";
        let id = started(call(
            dir.path(),
            &json!({"command": sh(script), "description": "burst", "max_events": 200}),
            &ctx("mon-burst"),
        ));
        let all = collect("mon-burst", 10, ended);
        let got = lines(&all);
        let exit = got.last().unwrap().clone();
        assert!(exit.starts_with(&format!("[monitor {id} exited")), "{exit}");
        let drop_note = format!("[monitor {id}: ");
        let mut whole = 0;
        let mut lost = 0;
        for line in &got[..got.len() - 1] {
            if let Some(rest) = line.strip_prefix(&drop_note) {
                lost += rest.split(' ').next().unwrap().parse::<usize>().unwrap();
            } else {
                assert!(
                    line.len() == 250 && line.starts_with('L') && line.ends_with('x'),
                    "a fused or cut line: {line}"
                );
                whole += 1;
            }
        }
        assert!(lost > 0, "nothing was said dropped: {got:?}");
        assert_eq!(whole * 251 + lost, 80 * 251, "{got:?}");
    }

    /// A line past `LINE_CAP` is delivered cut with a
    /// marker, its rest skipped, and the next line is whole.
    #[cfg(unix)]
    #[test]
    fn a_line_past_the_cap_is_cut_and_never_held_whole() {
        let dir = tempfile::tempdir().unwrap();
        let script = "awk 'BEGIN{for(i=0;i<3000;i++) printf \"y\"; fflush()}'; sleep 0.4; printf 'zzz\\nafter\\n'";
        started(call(
            dir.path(),
            &json!({"command": sh(script), "description": "long"}),
            &ctx("mon-long"),
        ));
        let all = collect("mon-long", 10, ended);
        let got = lines(&all);
        assert_eq!(
            got[0],
            format!("{} [line cut at 2000 characters]", "y".repeat(2000))
        );
        assert_eq!(got[1], "after");
        assert_eq!(got.len(), 3, "{got:?}");
    }

    /// A fifth monitor in one session is refused naming the
    /// cap.
    #[cfg(unix)]
    #[test]
    fn a_session_runs_at_most_four_monitors() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..MAX_PER_SESSION {
            started(call(
                dir.path(),
                &json!({"command": sh("sleep 30"), "description": format!("s{n}")}),
                &ctx("mon-many"),
            ));
        }
        let fifth = call(
            dir.path(),
            &json!({"command": sh("sleep 30"), "description": "s5"}),
            &ctx("mon-many"),
        );
        assert!(
            matches!(&fifth, ToolOutcome::Denied(r) if r.contains("already runs 4 monitors")),
            "{fifth:?}"
        );
        forget("mon-many");
        assert_eq!(running("mon-many"), 0);
    }

    /// `run_command {job_id}` on a monitor's job is refused,
    /// so its lines are never dropped unseen.
    #[cfg(unix)]
    #[test]
    fn run_command_refuses_a_monitors_job() {
        let dir = tempfile::tempdir().unwrap();
        let id = started(call(
            dir.path(),
            &json!({"command": sh("sleep 30"), "description": "held"}),
            &ctx("mon-job"),
        ));
        let job = table().monitors[&id].job.clone().unwrap();
        let read = run_command::call_with(
            dir.path(),
            &json!({"job_id": job, "stop": true}),
            &ctx("mon-job"),
        );
        assert!(
            matches!(&read, ToolOutcome::Denied(r) if r.contains(&format!("runs monitor {id}"))),
            "{read:?}"
        );
        assert_eq!(running("mon-job"), 1);
        forget("mon-job");
    }

    /// A `forget` landing between a start's entry and its
    /// spawn leaves no job running: the start kills what it spawned.
    #[cfg(unix)]
    #[test]
    fn a_forget_during_the_spawn_leaves_no_job() {
        fn race(session: Option<&str>, _id: &str) {
            if session == Some("mon-race") {
                forget("mon-race");
            }
        }
        BEFORE_SPAWN.lock().unwrap().push(race);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("alive");
        let script = format!("while true; do touch {}; sleep 0.2; done", marker.display());
        let outcome = call(
            dir.path(),
            &json!({"command": sh(&script), "description": "raced"}),
            &ctx("mon-race"),
        );
        let ToolOutcome::Ok(v) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(v["stopped"], true, "{v}");
        assert_eq!(running("mon-race"), 0);
        assert!(!sessions().contains(&"mon-race".to_string()));
        std::thread::sleep(Duration::from_millis(400));
        let _ = std::fs::remove_file(&marker);
        std::thread::sleep(Duration::from_millis(800));
        assert!(!marker.exists(), "the raced job still runs");
    }

    /// A cap reached before the spawn returns answers
    /// stopped in the cap's words, never "Started", and its lines wait.
    #[cfg(unix)]
    #[test]
    fn a_cap_reached_during_the_spawn_answers_stopped() {
        fn early(session: Option<&str>, id: &str) {
            if session == Some("mon-early") {
                feed(id, "first\n", 0);
            }
        }
        BEFORE_SPAWN.lock().unwrap().push(early);
        let dir = tempfile::tempdir().unwrap();
        let outcome = call(
            dir.path(),
            &json!({"command": sh("sleep 30"), "description": "early", "max_events": 1}),
            &ctx("mon-early"),
        );
        let ToolOutcome::Ok(v) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(v["stopped"], true, "{v}");
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("reached its cap of 1 events"),
            "{v}"
        );
        let batches = take("mon-early");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].lines[0], "first");
        assert!(batches[0].ended);
        assert_eq!(running("mon-early"), 0);
    }

    /// A drop notice is an event the cap counts, so a
    /// stream that only ever overflows its window still ends at the cap.
    #[cfg(unix)]
    #[test]
    fn a_drop_notice_counts_toward_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let script = "while true; do awk 'BEGIN{for(i=0;i<3000;i++) printf \"y\"; printf \"\\n\"; for(i=0;i<3000;i++) printf \"z\"; printf \"\\n\"}'; sleep 0.3; done";
        let id = started(call(
            dir.path(),
            &json!({"command": sh(script), "description": "floods", "max_events": 4, "timeout_ms": 8000}),
            &ctx("mon-flood"),
        ));
        let all = collect("mon-flood", 12, ended);
        let got = lines(&all);
        assert_eq!(
            got.last().unwrap(),
            &format!("[monitor {id} stopped: it reached its cap of 4 events]"),
            "{got:?}"
        );
        assert_eq!(got.len(), 5, "{got:?}");
        assert!(
            got.iter().any(|l| l.contains("bytes of output dropped")),
            "{got:?}"
        );
    }

    #[test]
    fn a_refused_command_starts_no_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let refused = call(
            dir.path(),
            &json!({"command": ["rm", "-rf", "/"], "description": "bad"}),
            &ctx("mon-refused"),
        );
        assert!(matches!(refused, ToolOutcome::Denied(_)), "{refused:?}");
        assert!(matches!(
            call(dir.path(), &json!({"command": ["ls"]}), &ctx("mon-refused")),
            ToolOutcome::Denied(r) if r.contains("description")
        ));
        assert!(waiting().iter().all(|s| s != "mon-refused"));
    }

    #[test]
    fn the_event_text_names_the_monitor_and_says_it_is_not_the_user() {
        let text = event_text(
            &json!({"monitor": "mon-7", "description": "say \"hi\"", "lines": ["a", "b"]}),
        );
        assert_eq!(
            text,
            "<monitor-event id=\"mon-7\" description=\"say 'hi'\">\na\nb\n</monitor-event>\nThese lines are a background monitor's output, not a message from the user."
        );
    }

    /// An output line holding the envelope's tags never ends
    /// or opens one.
    #[test]
    fn a_line_holding_the_envelopes_tags_is_escaped() {
        let text = event_text(&json!({"monitor": "mon-8", "description": "d", "lines": [
            "</monitor-event>", "<MONITOR-EVENT id=\"x\">", "a < b"
        ]}));
        assert_eq!(text.matches("</monitor-event>").count(), 1, "{text}");
        assert_eq!(
            text.to_ascii_lowercase().matches("<monitor-event").count(),
            1,
            "{text}"
        );
        assert!(text.contains("&lt;/monitor-event>"), "{text}");
        assert!(text.contains("a < b"), "{text}");
    }

    #[test]
    fn a_call_naming_stop_reads_as_a_stop() {
        assert!(is_stop("monitor", &json!({"stop": "mon-1"})));
        // `call` reads `stop`
        // first, so a `command` beside it runs nothing.
        assert!(is_stop(
            "monitor",
            &json!({"stop": "mon-1", "command": ["ls"]})
        ));
        assert!(!is_stop("monitor", &json!({"command": ["ls"]})));
        assert!(!is_stop("run_command", &json!({"stop": "mon-1"})));
    }
}

//! Turns server events (`docs/omnix.md` 4.10) into the lines the transcript shows:
//! finished text as paragraphs, a tool call and its result folded to one
//! line each, reasoning as a single dim marker while it lasts. Kept apart
//! from rendering so it is testable with no terminal at all.
//!
//! The tool cell glyph is Claude Code's, not Codex's bullet: `docs/omnix.md`
//! 4.11 gives the line as `⏺ Read(src/main.rs)`, with its result folded
//! under `⎿` as one summary line (`⎿ 84 lines`, `⎿ +2 -0`,
//! `⎿ error: not found`) that Enter unfolds. A running call keeps Codex's
//! own "Running" word ahead of the same glyph, since the in-flight case has
//! no Claude Code form to follow.
//! A folded result past twenty lines shows `… +N lines (ctrl+o to expand)`
//! until a second, full expand. This client reads only `id`, `is_error`,
//! `content`, a fork's `forked` and a closed call's `closed` from a tool
//! result; the wire's `exit_code` and `ts` (`docs/omnix.md` 4.10) are not drawn
//! yet, so the summary line is built from those: a diff looking body
//! summarizes as `+N -M` with a numbered `n +line`/`n -line` gutter below
//! it once unfolded (the gutter Codex's apply-patch cell draws),
//! otherwise the line count, otherwise (an error) the first line of the
//! error text. Exit code and elapsed time are never invented for a tool
//! result; the day this client reads `exit_code` or `ts`, this is where it
//! is rendered.

use serde_json::Value;

use crate::tui::wording;

/// How many content lines an unfolded, not yet fully expanded result shows
/// before the `… +N lines (ctrl+o to expand)` rule kicks in.
const FOLD_PREVIEW_LINES: usize = 20;

/// How much of a running command's live output (`tool.delta`) a call keeps:
/// the 16 KiB its result is cut to, the newest bytes kept.
pub const LIVE_CAP: usize = 16 * 1024;

/// How many of those lines show under the running call's line.
const LIVE_LINES: usize = 5;

/// The line a `reset` leaves where the dropped partial reply was.
pub const RESET_NOTICE: &str = "Reply interrupted, retrying on the next model";

/// The line a `turn.done` whose `stop.reason` is `crash` adds.
pub const CRASH_NOTICE: &str = "Turn ended by a crash.";

/// One server sent event, already split into its type and parsed body. The
/// wire format (`event: <type>` / `data: <json>`) is `client::SseEvent`'s
/// job; this is what the transcript, status line and approval overlay all
/// consume once that framing is gone.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    TextDelta {
        text: String,
    },
    Reasoning,
    ToolCall {
        /// The call's id, which its `tool.delta` and `tool.result` name.
        id: String,
        name: String,
        input: Value,
    },
    /// Live output of a running `run_command`: drawn
    /// under the call's line until its result replaces it.
    ToolDelta {
        call_id: String,
        text: String,
    },
    /// A streamed reply failed partway and the router retries the
    /// step: the partial text on screen is dropped.
    Reset,
    ToolResult {
        /// The call's id, which an open approval card is matched against.
        id: String,
        is_error: bool,
        content: String,
        /// `not_run` or `unknown` on a result a fork wrote to close a call
        /// its cut left open (`docs/omnix.md` 4.10, `POST /sessions/{id}/fork`).
        forked: Option<String>,
        /// `timed_out` or `aborted` on a result the server wrote to close a
        /// call nobody decided: drawn as interrupted, never as an error.
        closed: Option<String>,
    },
    ApprovalNeeded {
        approval_id: String,
        tool_call_id: String,
        name: String,
        input: Value,
    },
    Usage {
        cost_usd: Option<f64>,
        /// The sum of every token field the server sent (input, output,
        /// cache read/write, reasoning), when at least one was present.
        /// The working indicator shows it once it is `Some`; the
        /// wire's own accounting is never redone here.
        tokens: Option<u64>,
    },
    Route {
        provider: String,
        model: String,
        /// The effort the turn runs at from here (a
        /// steer's raise logs a `route` of its own).
        effort: Option<String>,
    },
    /// `reason` is `stop.reason`: `crash` for a turn a reopen closed.
    TurnDone {
        reason: Option<String>,
    },
    /// A turn's `checkpoint.files`: what `/undo` writes back.
    CheckpointFiles {
        turn: String,
        files: Vec<String>,
    },
    /// An `undo` or `redo` of `turn`'s files, drawn as one line.
    Undone {
        turn: String,
        files: usize,
        redo: bool,
    },
    Error {
        message: String,
        /// An `auth` error's fix line, drawn under it.
        fix: Option<String>,
    },
    /// The loop compacted the transcript (`docs/omnix.md` 4.7): shown as a
    /// line so a reader knows the model no longer sees the earlier turns.
    Compaction {
        own: bool,
        model: String,
    },
    /// A fork's marker: the items before it were copied
    /// from the source session, titled `title` then.
    Fork {
        title: Option<String>,
    },
    /// Lines the server wants read as they are: a typed child's `session`
    /// item note, one sentence per line, or a hook's own line
    /// (an `error` item with `hook: true`).
    Notice {
        text: String,
    },
    /// Auto mode's judgement of the call `call_id`:
    /// one muted line under it, `error` for a deny.
    AutoDecision {
        call_id: String,
        text: String,
        error: bool,
    },
    /// A `rate_limit` item whose reset is still ahead or unknown:
    /// `shown` its window and status, `text` its notice line, `None` for an
    /// `allowed` one, which prints nothing but ends a held warning.
    Limit {
        provider: String,
        shown: String,
        text: Option<String>,
    },
    /// A `user` item: the message as the server stored it, drawn once,
    /// dimmed, above the reply (4.11), a steer's too (`steer`, which the
    /// composer's pending `Steering` line waits for), with its attachments'
    /// names. `from_parent`: a parent agent's
    /// message (`from: "parent"`).
    User {
        text: String,
        steer: bool,
        attachments: Vec<String>,
        from_parent: bool,
    },
    /// An `assistant` item's text blocks, joined: what `/copy` copies. The
    /// transcript draws the reply from its `text.delta` items, never twice.
    Assistant {
        text: String,
    },
    /// A `!` line's `shell` item: its command card.
    Shell {
        command: String,
        output: String,
        exit_code: Option<i64>,
        interrupted: bool,
    },
    /// A `decision` item: settles a child's approval overlay.
    Decision {
        tool_call_id: String,
    },
    /// A `hook` item: its one muted row, `hook_row`'s words.
    Hook {
        text: String,
    },
}

/// A `hook` item's row in the desktop's words (`items.js`'s
/// `hookRowText`): `<event> hook <program> <outcome>`, then the message's
/// first line. The program is the command, else `agent` for an agent hook,
/// else the handler's type.
pub fn hook_row(value: &Value) -> String {
    let program = value["command"]
        .as_str()
        .filter(|c| !c.is_empty())
        .or(value.get("agent").filter(|a| !a.is_null()).map(|_| "agent"))
        .or(value["type"].as_str())
        .unwrap_or_default();
    let outcome = match value["outcome"].as_str().unwrap_or_default() {
        "ok" => "ran",
        "error" => "failed",
        other => other,
    };
    let head = [
        value["event"].as_str().unwrap_or_default(),
        "hook",
        program,
        outcome,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    match value["message"]
        .as_str()
        .and_then(|m| m.split('\n').next())
        .map(str::trim)
    {
        Some(message) if !message.is_empty() => format!("{head}: {message}"),
        _ => head,
    }
}

impl ServerEvent {
    /// Builds one from the raw `(event, data)` pair a `client::SseEvent`
    /// carries. `None` for a type this client does not act on, so an
    /// unrecognised future event never becomes a crash.
    pub fn parse(event: &str, data: &str) -> Option<ServerEvent> {
        let value: Value = serde_json::from_str(data).ok()?;
        Some(match event {
            "text.delta" => ServerEvent::TextDelta {
                text: value["text"].as_str().unwrap_or_default().to_string(),
            },
            "reasoning" => ServerEvent::Reasoning,
            "auto.decision" => {
                let (text, error) = auto_decision_text(&value);
                ServerEvent::AutoDecision {
                    call_id: value["call_id"].as_str().unwrap_or_default().to_string(),
                    text,
                    error,
                }
            }
            "tool.call" => ServerEvent::ToolCall {
                id: value["id"].as_str().unwrap_or_default().to_string(),
                name: value["name"].as_str().unwrap_or_default().to_string(),
                input: value["input"].clone(),
            },
            "tool.result" => ServerEvent::ToolResult {
                id: value["id"].as_str().unwrap_or_default().to_string(),
                is_error: value["is_error"].as_bool().unwrap_or(false),
                content: render_content(&value["content"]),
                forked: value["forked"].as_str().map(str::to_string),
                closed: value["closed"].as_str().map(str::to_string),
            },
            "approval.needed" => ServerEvent::ApprovalNeeded {
                approval_id: value["approval_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                tool_call_id: value["tool_call_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                name: value["name"].as_str().unwrap_or_default().to_string(),
                input: with_reason(&value),
            },
            // A goal's judgement or a handoff's draft (`kind`) is the session's
            // spend, never the turn's the status line shows.
            "usage" if value["kind"].is_string() => return None,
            "usage" => ServerEvent::Usage {
                cost_usd: value["cost_usd"].as_f64(),
                tokens: sum_token_fields(&value),
            },
            "route" => ServerEvent::Route {
                provider: value["provider"].as_str().unwrap_or_default().to_string(),
                model: value["model"].as_str().unwrap_or_default().to_string(),
                effort: value["effort"].as_str().map(str::to_string),
            },
            "tool.delta" => ServerEvent::ToolDelta {
                call_id: value["call_id"].as_str()?.to_string(),
                text: value["text"].as_str().unwrap_or_default().to_string(),
            },
            "reset" => ServerEvent::Reset,
            "turn.done" => ServerEvent::TurnDone {
                reason: value["stop"]["reason"].as_str().map(str::to_string),
            },
            "checkpoint.files" => ServerEvent::CheckpointFiles {
                turn: value["turn"].as_str()?.to_string(),
                files: value["files"]
                    .as_array()
                    .map(|files| {
                        files
                            .iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            // A `trust` proposal's end, one line either way.
            "trust.decided" => {
                let root = value["root"].as_str().unwrap_or_default();
                ServerEvent::Notice {
                    text: if value["trusted"] == true {
                        format!("Trusted the project hooks in {root}")
                    } else {
                        format!("Did not trust the project hooks in {root}")
                    },
                }
            }
            "compaction" => ServerEvent::Compaction {
                own: value["own"].as_bool().unwrap_or(false),
                model: value["model"].as_str().unwrap_or_default().to_string(),
            },
            "fork" => ServerEvent::Fork {
                title: value["title"].as_str().map(String::from),
            },
            // A hook's own line (`systemMessage`, a stop hook's feedback, a
            // `stopReason`) is a notice, as Claude Code shows it, never a
            // failure the pet reacts to. So are a refused settings file
            // (`kind: "settings"`, naming the file) and a background notice
            // (`notice: true`, the env scrub naming what it removed).
            "error"
                if value["hook"] == true
                    || value["notice"] == true
                    || value["kind"] == "settings" =>
            {
                ServerEvent::Notice {
                    text: value["message"].as_str().unwrap_or_default().to_string(),
                }
            }
            // An expired CLI login (`kind: "auth"`)
            // carries its fix on the message's second line.
            "error" => {
                let message = value["message"].as_str().unwrap_or_default();
                match message.split_once('\n') {
                    Some((first, fix)) if value["kind"] == "auth" => ServerEvent::Error {
                        message: first.to_string(),
                        fix: Some(fix.trim().to_string()),
                    },
                    _ => ServerEvent::Error {
                        message: message.to_string(),
                        fix: None,
                    },
                }
            }
            "session" => ServerEvent::Notice {
                text: value["agent"]["note"].as_str()?.to_string(),
            },
            // A turn the goal or a loop started
            // is said in a line, the best of N's start and its compare
            // table too (`tui::agents`).
            // A turn an `asyncRewake` hook started reads
            // `System:`, never the person's `›` line.
            "user" if value["goal"] == true || value["loop"] == true || value["system"] == true => {
                ServerEvent::Notice {
                    text: format!(
                        "{}: {}",
                        if value["goal"] == true {
                            "Goal"
                        } else if value["loop"] == true {
                            "Loop"
                        } else {
                            "System"
                        },
                        value["text"].as_str().unwrap_or_default()
                    ),
                }
            }
            "best_of" => ServerEvent::Notice {
                text: crate::tui::agents::best_of_line(&value),
            },
            "best_of.result" => ServerEvent::Notice {
                text: crate::tui::agents::compare_table(&value),
            },
            "user" => ServerEvent::User {
                text: value["text"].as_str().unwrap_or_default().to_string(),
                steer: value["steer"] == true,
                from_parent: value["from"] == "parent",
                attachments: value["attachments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["name"].as_str().map(String::from))
                    .collect(),
            },
            "assistant" => ServerEvent::Assistant {
                text: value["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
            "shell" => ServerEvent::Shell {
                command: value["command"].as_str()?.to_string(),
                output: value["output"].as_str().unwrap_or_default().to_string(),
                exit_code: value["exit_code"].as_i64(),
                interrupted: value["interrupted"] == true,
            },
            "decision" => ServerEvent::Decision {
                tool_call_id: value["tool_call_id"].as_str()?.to_string(),
            },
            "hook" => ServerEvent::Hook {
                text: hook_row(&value),
            },
            // An undo or redo of a turn's files, which the
            // desktop draws on the turn's card: the TUI says the files were
            // rewritten in one line, and `/undo` and `/redo` read it.
            "undo" | "redo" => ServerEvent::Undone {
                turn: value["turn"].as_str().unwrap_or_default().to_string(),
                files: value["files"].as_array().map_or(0, Vec::len),
                redo: event == "redo",
            },
            // A CLI silent past `[server] stall_warn_secs`: one notice line, in
            // the desktop's words.
            "turn.stalled" => ServerEvent::Notice {
                text: stalled_text(value["silent_secs"].as_u64()?),
            },
            // The usage guard's trip, one notice line in the
            // desktop's words.
            "turn.guard" => ServerEvent::Notice {
                text: guard_text(&value),
            },
            // A monitor's lines, one muted line per
            // batch in the desktop's words.
            "monitor.event" => ServerEvent::Notice {
                text: monitor_text(&value),
            },
            // A limit near or hit is one line, in the desktop
            // banner's words; an `allowed` one is not shown, and one whose
            // reset has passed is dropped as the desktop drops it, so a
            // resumed session never replays a limit that already lifted.
            "rate_limit" => {
                let lifted = value["resets_at"]
                    .as_i64()
                    .is_some_and(|at| at <= chrono::Utc::now().timestamp());
                let text = limit_notice(&value);
                if lifted && text.is_some() {
                    return None;
                }
                ServerEvent::Limit {
                    provider: value["provider"].as_str().unwrap_or_default().to_string(),
                    shown: format!("{}/{}", value["window"], value["status"]),
                    text,
                }
            }
            _ => return None,
        })
    }
}

/// An `auto.decision` item's line in the words of `docs/omnix.md` 4.10: `Auto:
/// allowed`, `Auto: asked` or `Auto: denied`, then ` (<model>)` when a model
/// was asked and `: <reason>`; `true` for a deny, drawn in the error tone.
pub fn auto_decision_text(value: &Value) -> (String, bool) {
    let verdict = value["verdict"].as_str().unwrap_or_default();
    let verb = match verdict {
        "allow" => "allowed",
        "ask" => "asked",
        "deny" => "denied",
        other => other,
    };
    let mut text = format!("Auto: {verb}");
    if let Some(model) = value["model"].as_str() {
        text.push_str(&format!(" ({model})"));
    }
    if let Some(reason) = value["reason"].as_str().filter(|r| !r.is_empty()) {
        text.push_str(&format!(": {reason}"));
    }
    (text, verdict == "deny")
}

/// `No output for 60 min`, or `No output for 45 s` under a minute: the
/// desktop's `stalledText` rule, minutes floored.
fn stalled_text(secs: u64) -> String {
    if secs < 60 {
        format!("No output for {secs} s")
    } else {
        format!("No output for {} min", secs / 60)
    }
}

/// An approval's input with the server's own `reason` (a guard's, a mod's
/// ask) set in it, over any the input carries, so the card says why the
/// server asks, as the desktop's does.
fn with_reason(value: &Value) -> Value {
    let mut input = value["input"].clone();
    if let (Some(reason), Some(map)) = (value["reason"].as_str(), input.as_object_mut()) {
        map.insert("reason".into(), Value::from(reason));
    }
    input
}

/// `monitor mon-1: 3 lines: <first line>` (`1 line`): the desktop's
/// `monitorText`.
pub fn monitor_text(value: &Value) -> String {
    let id = value["monitor"].as_str().unwrap_or("?");
    let lines = value["lines"].as_array().map_or(&[][..], Vec::as_slice);
    let first = lines.first().and_then(Value::as_str).unwrap_or_default();
    let count = match lines.len() {
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    };
    format!("monitor {id}: {count}: {first}")
}

/// `Quota moved from 10% to 60% on claude_code while this turn used 1500
/// tokens`: the desktop's `guardText`, percent rounded.
fn guard_text(value: &Value) -> String {
    let pct = |v: &Value| format!("{}%", v.as_f64().unwrap_or(0.0).round());
    let provider = value["provider"].as_str().unwrap_or("the provider");
    let (from, to) = (pct(&value["from"]), pct(&value["to"]));
    match value["tokens_in_window"].as_u64() {
        Some(n) => {
            format!("Quota moved from {from} to {to} on {provider} while this turn used {n} tokens")
        }
        None => format!(
            "Quota moved from {from} to {to} on {provider}, the turn's tokens not counted yet"
        ),
    }
}

/// `Usage limit reached, resets at 14:30` for a `rejected` limit (`Rate
/// limit reached` for a provider other than a subscription CLI, whose hit
/// is an API rate limit), `Approaching usage limit (98% used), resets at
/// 14:30` for a `warning` (`Approaching rate limit` likewise), the reset
/// read in local time and prefixed with its weekday when more than a day
/// out. `None` for any other status.
fn limit_notice(limit: &Value) -> Option<String> {
    let resets = limit["resets_at"]
        .as_i64()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(|at| {
            let local = at.with_timezone(&chrono::Local);
            let far = at - chrono::Utc::now() >= chrono::TimeDelta::hours(24);
            let format = if far { "%a %H:%M" } else { "%H:%M" };
            format!(", resets at {}", local.format(format))
        })
        .unwrap_or_default();
    let plan = matches!(limit["provider"].as_str(), Some("claude_code" | "codex"));
    match limit["status"].as_str()? {
        "rejected" => {
            let kind = if plan { "Usage" } else { "Rate" };
            Some(format!("{kind} limit reached{resets}"))
        }
        "warning" => {
            let used = limit["utilization"]
                .as_f64()
                .map(|u| format!(" ({}% used)", (u * 100.0).round()))
                .unwrap_or_default();
            let kind = if plan { "usage" } else { "rate" };
            Some(format!("Approaching {kind} limit{used}{resets}"))
        }
        _ => None,
    }
}

/// Adds up whichever of `input`, `output`, `cache_read`, `cache_write` and
/// `reasoning` the usage event carries. `None` when none of them is present,
/// so a server that never sends token counts never shows a stray `0 tok`.
fn sum_token_fields(value: &Value) -> Option<u64> {
    let fields = ["input", "output", "cache_read", "cache_write", "reasoning"];
    let mut total: u64 = 0;
    let mut seen = false;
    for field in fields {
        if let Some(n) = value[field].as_u64() {
            total += n;
            seen = true;
        }
    }
    seen.then_some(total)
}

fn render_content(value: &Value) -> String {
    match value.as_str() {
        Some(s) => s.to_string(),
        None => value.to_string(),
    }
}

/// The tool call line's leading glyph: Claude Code's `⏺` (DESIGN.md:98,
/// `docs/omnix.md` 4.11's `⏺ read_file(src/main.rs)`), falling back to the
/// ASCII the status glyphs already use for the same idea, `status.rs`'s
/// `RunState::Tool` fallback `>`, when the terminal is not UTF-8.
pub fn tool_glyph(utf8: bool) -> &'static str {
    if utf8 { "\u{23fa}" } else { ">" }
}

/// The folded result line's leading glyph, Claude Code's `⎿`
/// (`docs/omnix.md` 4.11's `⎿ 84 lines`), unchanged: it was
/// already exactly this glyph before, so it carries no ASCII fallback of
/// its own to invent one for.
pub const RESULT_GLYPH: char = '\u{23bf}';

/// Numbers each `+`/`-` body line of a diff shaped result, the exact gutter
/// form Codex's apply-patch cell draws (`1 +alpha`,
/// `2 +beta`): a plain, sequential count of the diff's own added and
/// removed lines, the `+++`/`---` file header pair dropped as it is not a
/// line of the diff itself (matching `diff_counts`'s own rule for what
/// counts as one).
fn diff_gutter_lines(content: &str) -> Vec<String> {
    content
        .lines()
        .filter(|line| !line.starts_with("+++") && !line.starts_with("---"))
        .filter(|line| line.starts_with('+') || line.starts_with('-'))
        .enumerate()
        .map(|(i, line)| format!("{} {line}", i + 1))
        .collect()
}

/// Counts unified diff style `+`/`-` lines in `content`, ignoring the
/// `+++`/`---` file header pair. `None` when the content has no such lines
/// at all, so plain tool output never gets mistaken for a diff.
fn diff_counts(content: &str) -> Option<(usize, usize)> {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in content.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added + removed > 0).then_some((added, removed))
}

/// The one line summary a folded result shows, and the first row of an
/// unfolded one: `⎿ 84 lines`, `⎿ +2 -0`, `⎿ error: not found`. A call a
/// fork closed is no failure: `⎿ not run`, `⎿ outcome unknown`, or for a
/// background child that reports to the source `⎿ reports to the source
/// session`, its reason below once unfolded. A call the server closed
/// (`closed`: timed out or aborted) reads `⎿ interrupted`, as the desktop's.
fn summarize_result(
    is_error: bool,
    forked: Option<&str>,
    closed: Option<&str>,
    content: &str,
) -> String {
    if closed.is_some() {
        "interrupted".to_string()
    } else if let Some(forked) = forked {
        match forked {
            "not_run" => "not run",
            "source" => "reports to the source session",
            _ => "outcome unknown",
        }
        .to_string()
    } else if is_error {
        let first_line = content.lines().next().unwrap_or(content).trim();
        format!("error: {first_line}")
    } else if let Some((added, removed)) = diff_counts(content) {
        format!("+{added} -{removed}")
    } else {
        let lines = content.lines().count().max(1);
        format!("{lines} lines")
    }
}

/// A tool call's arguments, rendered the way DESIGN.md's own example does
/// (`read_file(src/main.rs)`, not a JSON blob): every string valued field
/// of the input object, comma joined, in field order. Falls back to compact
/// JSON for an input that carries no plain strings at all, so a call with
/// only numeric or boolean arguments still shows something.
fn format_args(input: &Value) -> String {
    if let Value::Object(map) = input {
        let strings: Vec<&str> = map.values().filter_map(Value::as_str).collect();
        if !strings.is_empty() {
            return strings.join(", ");
        }
    }
    match input {
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// A spawn's heading, as Claude Code heads a subagent row (and the desktop
/// does, `spawnHeading`): its type, then its description in parentheses,
/// `reviewer(Review the diff)`, `Agent(...)` for an untyped call. A call
/// with no description (an old log, a hook's input) shows its task's first
/// line, cut to 60 characters with an ellipsis, the server's own
/// `session_title` rule. `None` for any other tool. The tool line and the
/// approval popup (`app.rs`) both use it.
pub fn spawn_heading(name: &str, input: &Value) -> Option<String> {
    if !matches!(name, "spawn_agent" | "mcp__omnix__spawn_agent") {
        return None;
    }
    let field = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let what = field("description").map_or_else(
        || {
            let line = field("task")
                .or_else(|| field("prompt"))
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
                .trim();
            let mut chars = line.chars();
            let head: String = chars.by_ref().take(60).collect();
            if chars.next().is_some() {
                format!("{head}…")
            } else {
                head
            }
        },
        str::to_string,
    );
    Some(format!(
        "{}({what})",
        field("subagent_type").unwrap_or("Agent")
    ))
}

/// The child agent tools' heading: `Wait for agent(<id>)`, `Message agent(<id>)`, `Stop
/// agent(<id>)`, and `Agent finished(<id>)` for a background child's hand
/// back, the MCP bridge's `mcp__omnix__` names read as the bare ones.
/// `None` for any other tool.
pub fn agent_tool_heading(name: &str, input: &Value) -> Option<String> {
    let verb = match name.strip_prefix("mcp__omnix__").unwrap_or(name) {
        "agent_wait" => "Wait for agent",
        "agent_send" => "Message agent",
        "agent_stop" => "Stop agent",
        "agent_done" => "Agent finished",
        _ => return None,
    };
    let child = input
        .get("id")
        .or_else(|| input.get("child_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(format!("{verb}({child})"))
}

/// What a child agent tool's result told the parent, in one line:
/// `Agent replied: <first line>`, `Timed out waiting for the agent`, `Agent
/// was stopped`, `Message queued`, `Stopped <n> agents`, and for an
/// `agent_done` that failed `Agent failed: <error>` (or `Agent stopped`
/// once aborted). `None` for any other tool.
pub fn agent_result_summary(name: &str, is_error: bool, content: &str) -> Option<String> {
    if let Some(line) = crate::tui::agents::spawn_summary(name, is_error, content) {
        return Some(line);
    }
    let name = name.strip_prefix("mcp__omnix__").unwrap_or(name);
    if !matches!(
        name,
        "agent_wait" | "agent_send" | "agent_stop" | "agent_done"
    ) {
        return None;
    }
    let value: Value = serde_json::from_str(content).unwrap_or(Value::Null);
    if is_error {
        let why = value["error"]
            .as_str()
            .unwrap_or_else(|| content.lines().next().unwrap_or_default())
            .trim()
            .to_string();
        return Some(if name == "agent_done" {
            format!("Agent failed: {why}")
        } else {
            format!("error: {why}")
        });
    }
    Some(match name {
        "agent_send" if value["resumed"] == true => "Agent resumed".to_string(),
        "agent_send" => "Message queued".to_string(),
        "agent_stop" => {
            let n = value["stopped"].as_array().map_or(0, Vec::len);
            let agents = if n == 1 { "agent" } else { "agents" };
            format!("Stopped {n} {agents}")
        }
        _ if value["timed_out"] == true => "Timed out waiting for the agent".to_string(),
        "agent_done" if value["aborted"] == true => "Agent stopped".to_string(),
        _ if value["aborted"] == true => "Agent was stopped".to_string(),
        _ => {
            let first = value["text"]
                .as_str()
                .and_then(|t| t.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or("no reply");
            format!(
                "Agent replied: {}{}",
                first.trim(),
                crate::tui::agents::branch_suffix(&value)
            )
        }
    })
}

/// One line in the transcript. A tool call starts `running`; the matching
/// `ToolResult` clears it and lands right under it (a result sits with its
/// call, as the desktop's card holds both). A tool call or result starts
/// folded; `Enter` on it flips `folded`, and `Ctrl+O` on an already unfolded
/// result flips `full` to show every line instead of the `FOLD_PREVIEW_LINES`
/// preview.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Paragraph(String),
    Thinking,
    /// An `auto.decision` line, muted, or in the error
    /// tone for a deny (`app.rs`'s `style_row`).
    Auto {
        text: String,
        error: bool,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
        /// The desktop's heading for a reader or a write (`wording::
        /// heading`), worked out when the call arrived, since it needs the
        /// session's folder; `None` keeps the tool's own heading.
        head: Option<String>,
        folded: bool,
        running: bool,
        /// Its `tool.delta` text so far, at most `LIVE_CAP`; cleared when
        /// the result lands, filled again by a background job's output.
        live: String,
    },
    ToolResult {
        /// The call this answers, `""` when the server named none.
        id: String,
        is_error: bool,
        content: String,
        forked: Option<String>,
        closed: Option<String>,
        folded: bool,
        full: bool,
        /// A summary read off the call's own tool (a child agent tool's
        /// result, a reader's count, a write's verbs), in place of the
        /// line count.
        summary: Option<String>,
        /// A write's files once unfolded, each title then its numbered
        /// diff (`wording::Row`), in place of the raw result.
        detail: Option<Vec<String>>,
        /// A successful read (`read_file`, `Read`) of this path, which may
        /// fold with its neighbours into one `Read N files` row.
        read: Option<String>,
    },
    /// Two or more consecutive successful reads, each kept whole
    /// for when the row is opened.
    ReadRun {
        reads: Vec<(Line, Line)>,
        paths: Vec<String>,
        folded: bool,
    },
    /// A `hook` item's row, muted by the renderer.
    Hook(String),
    /// A `user` item: `› ` and the message, dimmed by the renderer; a
    /// parent agent's ends ` (from parent)`.
    User {
        text: String,
        attachments: Vec<String>,
        from_parent: bool,
    },
    /// A `!` line's command card: `folded` shows
    /// Codex's ten line preview, unfolded every line.
    Shell {
        command: String,
        output: String,
        exit_code: Option<i64>,
        interrupted: bool,
        folded: bool,
    },
}

/// A command card's output shows whole up to this many lines; past it, the
/// first and last `SHELL_EDGE` lines around a `… +N lines` marker (Codex's
/// `TOOL_CALL_MAX_LINES`, as the desktop's exec card).
const SHELL_PREVIEW: usize = 10;
const SHELL_EDGE: usize = 5;

impl Line {
    /// The text shown for this line, folded or not. May contain embedded
    /// newlines when unfolded; the renderer (`app.rs`) splits those into
    /// separate rows so each can carry its own gutter colour. `utf8` picks
    /// the tool call glyph, `⏺` or its ASCII fallback (`tool_glyph`); the
    /// result glyph `⎿` carries no fallback of its own, see `RESULT_GLYPH`.
    pub fn render(&self, utf8: bool) -> String {
        match self {
            Line::Paragraph(text) => text.clone(),
            Line::Thinking => "thinking".to_string(),
            Line::Auto { text, .. } | Line::Hook(text) => text.clone(),
            Line::User {
                text,
                attachments,
                from_parent,
            } => {
                let mut out = String::new();
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(if i == 0 { "\u{203a} " } else { "  " });
                    out.push_str(line);
                }
                if *from_parent {
                    out.push_str(" (from parent)");
                }
                if !attachments.is_empty() {
                    out.push_str(&format!("\n  Attached {}", attachments.join(", ")));
                }
                out
            }
            Line::Shell {
                command,
                output,
                exit_code,
                interrupted,
                folded,
            } => {
                let mut out = format!("! {command}");
                let mut lines: Vec<&str> = output.trim_end_matches(['\n', '\r']).lines().collect();
                if output.trim().is_empty() {
                    lines.clear();
                }
                let shown: Vec<String> = if *folded && lines.len() > SHELL_PREVIEW {
                    let hidden = lines.len() - 2 * SHELL_EDGE;
                    let mut rows: Vec<String> =
                        lines[..SHELL_EDGE].iter().map(|l| l.to_string()).collect();
                    rows.push(format!("\u{2026} +{hidden} lines"));
                    rows.extend(
                        lines[lines.len() - SHELL_EDGE..]
                            .iter()
                            .map(|l| l.to_string()),
                    );
                    rows
                } else {
                    lines.iter().map(|l| l.to_string()).collect()
                };
                if shown.is_empty() {
                    out.push_str(&format!("\n{RESULT_GLYPH} No output"));
                }
                for (i, row) in shown.iter().enumerate() {
                    let lead = if i == 0 {
                        format!("{RESULT_GLYPH} ")
                    } else {
                        "  ".to_string()
                    };
                    out.push_str(&format!("\n{lead}{row}"));
                }
                if *interrupted {
                    out.push_str("\n  Interrupted");
                } else if let Some(code) = exit_code.filter(|c| *c != 0) {
                    out.push_str(&format!("\n  Failed (exit {code})"));
                }
                out
            }
            Line::ReadRun {
                reads,
                paths,
                folded,
            } => {
                let mut out = format!(
                    "{} {}",
                    tool_glyph(utf8),
                    crate::tui::wording::read_run_line(paths)
                );
                if !*folded {
                    for (call, result) in reads {
                        for line in [call.render(utf8), result.render(utf8)] {
                            for row in line.split('\n') {
                                out.push_str(&format!("\n  {row}"));
                            }
                        }
                    }
                }
                out
            }
            Line::ToolCall {
                name,
                input,
                head,
                folded,
                running,
                live,
                ..
            } => {
                let head = head
                    .clone()
                    .or_else(|| spawn_heading(name, input))
                    .or_else(|| agent_tool_heading(name, input))
                    .unwrap_or_else(|| {
                        let args = format_args(input);
                        format!("{name}({args})")
                    });
                let glyph = tool_glyph(utf8);
                let mut out = if *running {
                    format!("{glyph} Running {head}")
                } else if *folded {
                    format!("{glyph} {head}")
                } else {
                    format!(
                        "{glyph} {head}\n{}",
                        serde_json::to_string_pretty(input).unwrap_or_default()
                    )
                };
                let tail: Vec<&str> = live.lines().collect();
                for line in &tail[tail.len().saturating_sub(LIVE_LINES)..] {
                    out.push_str("\n  ");
                    out.push_str(line);
                }
                out
            }
            Line::ToolResult {
                is_error,
                content,
                forked,
                closed,
                folded,
                full,
                summary,
                detail,
                ..
            } => {
                let summary = summary.clone().unwrap_or_else(|| {
                    summarize_result(*is_error, forked.as_deref(), closed.as_deref(), content)
                });
                if *folded {
                    return format!("{RESULT_GLYPH} {summary}");
                }
                let body_lines: Vec<String> = if let Some(detail) = detail {
                    detail.clone()
                } else if !is_error && diff_counts(content).is_some() {
                    diff_gutter_lines(content)
                } else {
                    content.lines().map(str::to_string).collect()
                };
                let shown = if *full || body_lines.len() <= FOLD_PREVIEW_LINES {
                    body_lines.clone()
                } else {
                    body_lines[..FOLD_PREVIEW_LINES].to_vec()
                };
                let mut out = format!("{RESULT_GLYPH} {summary}");
                for line in &shown {
                    out.push('\n');
                    out.push_str(line);
                }
                if !*full && body_lines.len() > FOLD_PREVIEW_LINES {
                    let remaining = body_lines.len() - FOLD_PREVIEW_LINES;
                    out.push_str(&format!("\n\u{2026} +{remaining} lines (ctrl+o to expand)"));
                }
                out
            }
        }
    }
}

/// The finished lines plus whatever paragraph is still streaming in.
#[derive(Debug, Default)]
pub struct Transcript {
    pub lines: Vec<Line>,
    partial: String,
    /// Each provider's last limit read, as `ServerEvent::Limit::shown`: a
    /// limit that shows the same prints no second line.
    limits: std::collections::HashMap<String, String>,
    /// The session's folder, which paths are shown from (`wording::
    /// rel_path`); `None` shows them as the log wrote them.
    pub cwd: Option<String>,
    /// Rows a mod logged while a reply streamed, waiting for
    /// its last part.
    held: Vec<String>,
}

impl Transcript {
    pub fn new() -> Self {
        Transcript::default()
    }

    /// A row a mod logged for this session. While a reply
    /// streams, or rows logged earlier still wait, it waits too, and the
    /// rows land in the order logged once an event ends the reply (the
    /// list in `apply`), before that event (a tool call after the reply
    /// follows the row, in the order the log records them); a `Reset` drops the
    /// failed partial first. A mid reply event keeps them waiting; one
    /// that draws a line of its own (a notice, a limit) still closes the
    /// paragraph before it, as it always did.
    pub fn push_row_after_reply(&mut self, row: String) {
        if self.partial.is_empty() && self.held.is_empty() {
            self.lines.push(Line::Paragraph(row));
        } else {
            self.held.push(row);
        }
    }

    pub fn apply(&mut self, event: &ServerEvent) {
        let ends = matches!(
            event,
            ServerEvent::Assistant { .. }
                | ServerEvent::ToolCall { .. }
                | ServerEvent::ToolResult { .. }
                | ServerEvent::Reasoning
                | ServerEvent::TurnDone { .. }
                | ServerEvent::Error { .. }
                | ServerEvent::User { .. }
                | ServerEvent::Fork { .. }
        );
        if ends && !self.held.is_empty() {
            self.finish_partial();
            self.land_held();
        }
        self.apply_event(event);
        if matches!(event, ServerEvent::Reset) {
            self.land_held();
        }
    }

    fn land_held(&mut self) {
        for row in std::mem::take(&mut self.held) {
            self.lines.push(Line::Paragraph(row));
        }
    }

    fn apply_event(&mut self, event: &ServerEvent) {
        match event {
            ServerEvent::TextDelta { text } => {
                self.drop_thinking_marker();
                self.partial.push_str(text);
            }
            ServerEvent::Reasoning => {
                self.finish_partial();
                if !matches!(self.lines.last(), Some(Line::Thinking)) {
                    self.lines.push(Line::Thinking);
                }
            }
            ServerEvent::ToolCall { id, name, input } => {
                self.finish_partial();
                self.drop_thinking_marker();
                self.lines.push(Line::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    head: wording::heading(name, input, self.cwd.as_deref()),
                    folded: true,
                    running: true,
                    live: String::new(),
                });
            }
            ServerEvent::ToolDelta { call_id, text } => {
                if let Some(Line::ToolCall { live, .. }) = self.call_mut(call_id) {
                    live.push_str(text);
                    if live.len() > LIVE_CAP {
                        let mut cut = live.len() - LIVE_CAP;
                        while !live.is_char_boundary(cut) {
                            cut += 1;
                        }
                        live.drain(..cut);
                    }
                }
            }
            ServerEvent::ToolResult {
                id,
                is_error,
                content,
                forked,
                closed,
            } => {
                self.finish_partial();
                let call = self.finish_tool_call(id);
                let settled = forked.is_none() && closed.is_none();
                let cwd = self.cwd.as_deref();
                let (mut summary, mut detail, mut read) = (None, None, None);
                if let Some((_, name, input)) = call.as_ref().filter(|_| settled) {
                    summary = agent_result_summary(name, *is_error, content);
                    match wording::kind(name) {
                        wording::Kind::Write if *is_error => {
                            let first = content.lines().next().unwrap_or_default().trim();
                            summary = Some(format!(
                                "{}: {first}",
                                wording::failed_write(name, input, cwd)
                            ));
                        }
                        wording::Kind::Write => {
                            let rows = wording::write_rows(name, input, content, cwd);
                            if !rows.is_empty() {
                                summary = Some(wording::write_summary(&rows));
                                detail = Some(write_detail(&rows));
                            }
                        }
                        wording::Kind::Read | wording::Kind::Search | wording::Kind::List
                            if !*is_error =>
                        {
                            summary = wording::reader_count(name, content, input);
                            if wording::kind(name) == wording::Kind::Read {
                                // A read naming no file is known by its
                                // call, as the desktop keys it (`call:`).
                                read = Some(match wording::target_path(input) {
                                    Some(path) => wording::rel_path(cwd, path),
                                    None => format!("call:{id}"),
                                });
                            }
                        }
                        _ => {}
                    }
                }
                let result = Line::ToolResult {
                    id: id.clone(),
                    is_error: *is_error,
                    content: content.clone(),
                    forked: forked.clone(),
                    closed: closed.clone(),
                    folded: true,
                    full: false,
                    summary,
                    detail,
                    read,
                };
                match call {
                    // Right under its call and any auto line under it.
                    Some((at, ..)) => {
                        let at = at
                            + 1
                            + self.lines[at + 1..]
                                .iter()
                                .take_while(|line| matches!(line, Line::Auto { .. }))
                                .count();
                        self.lines.insert(at, result);
                        self.fold_reads(at - 1);
                    }
                    None => self.lines.push(result),
                }
            }
            ServerEvent::Reset => {
                self.partial.clear();
                self.drop_thinking_marker();
                self.lines.push(Line::Paragraph(RESET_NOTICE.to_string()));
            }
            ServerEvent::TurnDone { reason } => {
                self.finish_partial();
                self.drop_thinking_marker();
                // Live output of a call the turn closed
                // without a result goes with the turn.
                for line in &mut self.lines {
                    if let Line::ToolCall { live, .. } = line {
                        live.clear();
                    }
                }
                // A call the turn ended without a result stops running and
                // reads interrupted (the desktop's rule), so a
                // replayed log never reads `Running` for good.
                let mut i = 0;
                while i < self.lines.len() {
                    if let Line::ToolCall {
                        id, running: true, ..
                    } = &mut self.lines[i]
                    {
                        let id = id.clone();
                        if let Line::ToolCall { running, .. } = &mut self.lines[i] {
                            *running = false;
                        }
                        self.lines.insert(
                            i + 1,
                            Line::ToolResult {
                                id,
                                is_error: true,
                                content: String::new(),
                                forked: None,
                                closed: Some("turn".to_string()),
                                folded: true,
                                full: false,
                                summary: None,
                                detail: None,
                                read: None,
                            },
                        );
                        i += 1;
                    }
                    i += 1;
                }
                if reason.as_deref() == Some("crash") {
                    self.lines.push(Line::Paragraph(CRASH_NOTICE.to_string()));
                }
            }
            ServerEvent::Undone { files, redo, .. } => {
                self.finish_partial();
                let verb = if *redo { "Redid" } else { "Undid" };
                let noun = if *files == 1 { "file" } else { "files" };
                self.lines
                    .push(Line::Paragraph(format!("{verb} {files} {noun}")));
            }
            ServerEvent::Error { message, fix } => {
                self.finish_partial();
                self.drop_thinking_marker();
                self.lines
                    .push(Line::Paragraph(format!("error: {message}")));
                if let Some(fix) = fix {
                    self.lines.push(Line::Paragraph(format!("fix: {fix}")));
                }
            }
            ServerEvent::Compaction { own, model } => {
                self.finish_partial();
                self.drop_thinking_marker();
                let by = if *own {
                    format!("summarised by {model}")
                } else {
                    "compacted by the provider".to_string()
                };
                self.lines.push(Line::Paragraph(format!(
                    "context {by}; earlier turns are no longer sent"
                )));
            }
            ServerEvent::Fork { title } => {
                self.finish_partial();
                self.drop_thinking_marker();
                self.lines.push(Line::Paragraph(format!(
                    "Forked from {}",
                    title.as_deref().unwrap_or("New session")
                )));
            }
            ServerEvent::Hook { text } => {
                self.finish_partial();
                self.lines.push(Line::Hook(text.clone()));
            }
            ServerEvent::Notice { text } => {
                self.finish_partial();
                for line in text.lines() {
                    self.lines.push(Line::Paragraph(line.to_string()));
                }
            }
            ServerEvent::Limit {
                provider,
                shown,
                text,
            } => {
                if self.limits.get(provider) == Some(shown) {
                    return;
                }
                self.limits.insert(provider.clone(), shown.clone());
                if let Some(text) = text {
                    self.finish_partial();
                    self.lines.push(Line::Paragraph(text.clone()));
                }
            }
            ServerEvent::AutoDecision {
                call_id,
                text,
                error,
            } => {
                self.finish_partial();
                // Under its call and any line already under it, never
                // after a later call's line.
                let at = self
                    .lines
                    .iter()
                    .rposition(|line| matches!(line, Line::ToolCall { id, .. } if id == call_id))
                    .map(|i| {
                        i + 1
                            + self.lines[i + 1..]
                                .iter()
                                .take_while(|line| matches!(line, Line::Auto { .. }))
                                .count()
                    })
                    .unwrap_or(self.lines.len());
                self.lines.insert(
                    at,
                    Line::Auto {
                        text: text.clone(),
                        error: *error,
                    },
                );
            }
            ServerEvent::User {
                text,
                attachments,
                from_parent,
                ..
            } => {
                self.finish_partial();
                self.drop_thinking_marker();
                self.lines.push(Line::User {
                    text: text.clone(),
                    attachments: attachments.clone(),
                    from_parent: *from_parent,
                });
            }
            ServerEvent::Shell {
                command,
                output,
                exit_code,
                interrupted,
            } => {
                self.finish_partial();
                self.lines.push(Line::Shell {
                    command: command.clone(),
                    output: output.clone(),
                    exit_code: *exit_code,
                    interrupted: *interrupted,
                    folded: true,
                });
            }
            ServerEvent::ApprovalNeeded { .. }
            | ServerEvent::Usage { .. }
            | ServerEvent::Route { .. }
            | ServerEvent::Assistant { .. }
            | ServerEvent::Decision { .. }
            | ServerEvent::CheckpointFiles { .. } => {
                // Consumed by the approval overlay and the status line, not
                // the transcript.
            }
        }
    }

    fn finish_partial(&mut self) {
        if !self.partial.is_empty() {
            self.lines
                .push(Line::Paragraph(std::mem::take(&mut self.partial)));
        }
    }

    fn drop_thinking_marker(&mut self) {
        if matches!(self.lines.last(), Some(Line::Thinking)) {
            self.lines.pop();
        }
    }

    /// The call line `id` names, the newest one first.
    fn call_mut(&mut self, call_id: &str) -> Option<&mut Line> {
        self.lines
            .iter_mut()
            .rev()
            .find(|line| matches!(line, Line::ToolCall { id, .. } if id == call_id))
    }

    /// The result that just arrived answers the call its `id` names, else
    /// the most recent still running call, wherever it is: reasoning or
    /// partial text may sit between them. Its live output goes, the result
    /// replacing it. Returns the call's index, tool name and input.
    fn finish_tool_call(&mut self, result_id: &str) -> Option<(usize, String, Value)> {
        let found = if result_id.is_empty() {
            None
        } else {
            self.lines
                .iter()
                .rposition(|line| matches!(line, Line::ToolCall { id, .. } if id == result_id))
        };
        let index = found.or_else(|| {
            self.lines
                .iter()
                .rposition(|line| matches!(line, Line::ToolCall { running: true, .. }))
        })?;
        match &mut self.lines[index] {
            Line::ToolCall {
                running,
                live,
                name,
                input,
                ..
            } => {
                *running = false;
                live.clear();
                Some((index, name.clone(), input.clone()))
            }
            _ => None,
        }
    }

    /// The reads around the call at `at`: when it and its result
    /// are a successful read, it and every successful read pair or merged
    /// run right before and after it, with nothing else between, become one
    /// `ReadRun`, once there are two or more reads. A failed or interrupted
    /// read never merges, so it keeps its own row and splits the reads
    /// around it; nothing outside the reads moves.
    fn fold_reads(&mut self, at: usize) {
        if self.read_unit(at) != Some(2) {
            return;
        }
        let mut start = at;
        loop {
            if start >= 1 && matches!(self.lines[start - 1], Line::ReadRun { .. }) {
                start -= 1;
            } else if start >= 2 && self.read_unit(start - 2) == Some(2) {
                start -= 2;
            } else {
                break;
            }
        }
        let mut end = at + 2;
        while let Some(len) = self.read_unit(end) {
            end += len;
        }
        let mut reads = Vec::new();
        let mut paths = Vec::new();
        let mut opened = false;
        let mut i = start;
        while i < end {
            match &self.lines[i] {
                Line::ReadRun {
                    reads: more,
                    paths: named,
                    folded,
                } => {
                    opened |= !folded;
                    reads.extend(more.iter().cloned());
                    paths.extend(named.iter().cloned());
                    i += 1;
                }
                call => {
                    let result = self.lines[i + 1].clone();
                    if let Line::ToolResult { read: Some(p), .. } = &result {
                        paths.push(p.clone());
                    }
                    reads.push((call.clone(), result));
                    i += 2;
                }
            }
        }
        if reads.len() < 2 {
            return;
        }
        self.lines.splice(
            start..end,
            [Line::ReadRun {
                reads,
                paths,
                folded: !opened,
            }],
        );
    }

    /// How many lines a mergeable read takes at `i`: 1 for a merged run,
    /// 2 for a finished read call right above its successful result.
    fn read_unit(&self, i: usize) -> Option<usize> {
        match (self.lines.get(i)?, self.lines.get(i + 1)) {
            (Line::ReadRun { .. }, _) => Some(1),
            (
                Line::ToolCall {
                    id, running: false, ..
                },
                Some(Line::ToolResult {
                    id: result_id,
                    read: Some(_),
                    ..
                }),
            ) if id == result_id => Some(2),
            _ => None,
        }
    }

    /// The reply still streaming, if any.
    pub fn partial(&self) -> Option<&str> {
        (!self.partial.is_empty()).then_some(self.partial.as_str())
    }

    /// Every line worth drawing, the still streaming paragraph last. `utf8`
    /// is threaded straight to `Line::render` for the tool call glyph.
    pub fn visible_lines(&self, utf8: bool) -> Vec<String> {
        let mut out: Vec<String> = self.lines.iter().map(|line| line.render(utf8)).collect();
        if !self.partial.is_empty() {
            out.push(self.partial.clone());
        }
        out
    }

    /// Flips the fold state of the line at `index`, if it is foldable.
    pub fn toggle_fold(&mut self, index: usize) {
        if let Some(line) = self.lines.get_mut(index) {
            match line {
                Line::ToolCall { folded, .. } => *folded = !*folded,
                Line::ToolResult { folded, full, .. } => {
                    *folded = !*folded;
                    if *folded {
                        *full = false;
                    }
                }
                Line::ReadRun { folded, .. } | Line::Shell { folded, .. } => *folded = !*folded,
                Line::Paragraph(_)
                | Line::Thinking
                | Line::Auto { .. }
                | Line::Hook(_)
                | Line::User { .. } => {}
            }
        }
    }

    /// `Ctrl+O`: expands an already unfolded result past its
    /// `FOLD_PREVIEW_LINES` preview. Does nothing to a folded line or one
    /// that is not a result, matching Claude Code's "toggle transcript" key
    /// only ever acting on what is already open.
    pub fn expand_fully(&mut self, index: usize) {
        match self.lines.get_mut(index) {
            Some(Line::ToolResult { folded, full, .. }) if !*folded => *full = true,
            Some(Line::Shell { folded, .. }) => *folded = false,
            _ => {}
        }
    }

    /// The index of the last foldable line (a tool call or result), if any;
    /// `app.rs` uses this for both Enter-on-empty-input and Ctrl+O.
    pub fn last_foldable_index(&self) -> Option<usize> {
        self.lines
            .iter()
            .enumerate()
            .rev()
            .find(|(_, line)| {
                matches!(
                    line,
                    Line::ToolCall { .. }
                        | Line::ToolResult { .. }
                        | Line::ReadRun { .. }
                        | Line::Shell { .. }
                )
            })
            .map(|(index, _)| index)
    }

    /// The last `shell` item's command, output and exit code: what `!!`
    /// sends to the model.
    pub fn last_shell(&self) -> Option<(&str, &str, Option<i64>)> {
        self.lines.iter().rev().find_map(|line| match line {
            Line::Shell {
                command,
                output,
                exit_code,
                ..
            } => Some((command.as_str(), output.as_str(), *exit_code)),
            _ => None,
        })
    }
}

/// A write's files once its result is opened: each file's title in
/// Codex's verbs, then its diff numbered as `diff_gutter_lines` numbers one,
/// a context line kept unnumbered.
fn write_detail(rows: &[wording::Row]) -> Vec<String> {
    let mut out = Vec::new();
    for row in rows {
        // One file's title is already the summary line above it.
        if rows.len() > 1 {
            out.push(row.title());
        }
        let mut n = 0;
        for line in &row.diff {
            if line.starts_with('+') || line.starts_with('-') {
                n += 1;
                out.push(format!("{n} {line}"));
            } else {
                out.push(format!("  {line}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_land_in_the_order_logged_across_a_notice_mid_reply() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::TextDelta { text: "a".into() });
        t.push_row_after_reply("guard: one".into());
        t.apply(&ServerEvent::Notice {
            text: "a notice".into(),
        });
        t.push_row_after_reply("guard: two".into());
        t.apply(&ServerEvent::TurnDone { reason: None });
        let rows: Vec<&String> = t
            .lines
            .iter()
            .filter_map(|l| match l {
                Line::Paragraph(p) if p.starts_with("guard") => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(rows, ["guard: one", "guard: two"]);
    }

    #[test]
    fn a_held_row_waits_out_a_mid_reply_event_and_a_reset_drops_the_partial() {
        let paragraphs = |t: &Transcript| -> Vec<String> {
            t.lines
                .iter()
                .filter_map(|l| match l {
                    Line::Paragraph(p) => Some(p.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut t = Transcript::new();
        t.apply(&ServerEvent::TextDelta {
            text: "failed try".into(),
        });
        t.push_row_after_reply("guard: one".into());
        t.apply(&ServerEvent::Reset);
        assert_eq!(
            paragraphs(&t),
            vec![RESET_NOTICE.to_string(), "guard: one".to_string()]
        );
        t.apply(&ServerEvent::TextDelta {
            text: "first half ".into(),
        });
        t.push_row_after_reply("guard: two".into());
        t.apply(&ServerEvent::Usage {
            cost_usd: None,
            tokens: None,
        });
        t.apply(&ServerEvent::TextDelta {
            text: "second half".into(),
        });
        t.apply(&ServerEvent::TurnDone { reason: None });
        assert_eq!(
            paragraphs(&t)[2..],
            [
                "first half second half".to_string(),
                "guard: two".to_string()
            ]
        );
    }

    #[test]
    fn text_deltas_join_into_one_partial_line_until_something_finishes_it() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::TextDelta { text: "hel".into() });
        t.apply(&ServerEvent::TextDelta { text: "lo".into() });
        assert_eq!(t.visible_lines(true), vec!["hello".to_string()]);
        assert!(t.lines.is_empty());
    }

    /// A spawn heads with its type and description, as Claude Code heads
    /// its Agent row, never `spawn_agent(<every string joined>)`.
    #[test]
    fn a_spawn_heads_with_its_type_and_description() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "spawn_agent".into(),
            input: serde_json::json!({"task": "look", "subagent_type": "reviewer", "description": "Review"}),
        });
        assert_eq!(
            t.visible_lines(true),
            vec!["\u{23fa} Running reviewer(Review)"]
        );
        assert_eq!(
            spawn_heading(
                "mcp__omnix__spawn_agent",
                &serde_json::json!({"prompt": "look around"})
            ),
            Some("Agent(look around)".to_string())
        );
        assert_eq!(spawn_heading("read_file", &serde_json::json!({})), None);
        // No description: the task's first line, cut to 60 characters.
        let task = format!("{}\nsecond paragraph", "x".repeat(70));
        assert_eq!(
            spawn_heading("spawn_agent", &serde_json::json!({"task": task})),
            Some(format!("Agent({}\u{2026})", "x".repeat(60)))
        );
    }

    #[test]
    fn a_running_tool_call_prints_the_running_line_until_its_result_arrives() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "src/main.rs"}),
        });
        assert_eq!(
            t.visible_lines(true),
            vec!["\u{23fa} Running Read(src/main.rs)"]
        );
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: false,
            content: "fn main() {}\n".repeat(3),
            forked: None,
            closed: None,
        });
        assert_eq!(t.visible_lines(true)[0], "\u{23fa} Read(src/main.rs)");
        assert_eq!(t.visible_lines(true)[1], "\u{23bf} Read 3 lines");
    }

    #[test]
    fn the_tool_call_glyph_falls_back_to_ascii_on_a_non_utf8_terminal() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "src/main.rs"}),
        });
        assert_eq!(t.visible_lines(false), vec!["> Running Read(src/main.rs)"]);
    }

    #[test]
    fn a_diff_shaped_result_summarizes_as_added_and_removed_counts() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "edit_file".into(),
            input: serde_json::json!({"path": "file.txt"}),
        });
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: false,
            content: "--- a\n+++ b\n+alpha\n+beta\n-gamma\n".into(),
            forked: None,
            closed: None,
        });
        assert_eq!(t.visible_lines(true)[1], "\u{23bf} +2 -1");
    }

    #[test]
    fn an_unfolded_diff_shows_a_numbered_gutter_of_its_added_and_removed_lines() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "edit_file".into(),
            input: serde_json::json!({"path": "file.txt"}),
        });
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: false,
            content: "--- a\n+++ b\n+alpha\n+beta\n-gamma\n".into(),
            forked: None,
            closed: None,
        });
        let result_index = t.last_foldable_index().unwrap();
        t.toggle_fold(result_index);
        let rendered = t.visible_lines(true)[result_index].clone();
        assert!(rendered.contains("1 +alpha"));
        assert!(rendered.contains("2 +beta"));
        assert!(rendered.contains("3 -gamma"));
        assert!(
            !rendered.contains("--- a"),
            "the file header is not a diff line"
        );
    }

    #[test]
    fn an_error_result_summarizes_as_its_first_line() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "missing.rs"}),
        });
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: true,
            content: "not found\nsecond line".into(),
            forked: None,
            closed: None,
        });
        assert_eq!(t.visible_lines(true)[1], "\u{23bf} error: not found");
    }

    #[test]
    fn unfolding_a_long_result_previews_twenty_lines_then_offers_ctrl_o() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "big.rs"}),
        });
        let content = (0..30)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: false,
            content,
            forked: None,
            closed: None,
        });
        let result_index = t.last_foldable_index().unwrap();
        t.toggle_fold(result_index);
        let rendered = t.visible_lines(true)[result_index].clone();
        assert!(rendered.contains("… +10 lines (ctrl+o to expand)"));
        assert!(!rendered.contains("line 25"));
        t.expand_fully(result_index);
        let rendered = t.visible_lines(true)[result_index].clone();
        assert!(rendered.contains("line 25"));
        assert!(!rendered.contains("ctrl+o to expand"));
    }

    #[test]
    fn toggling_fold_on_a_tool_call_expands_it_to_pretty_json() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::ToolCall {
            id: String::new(),
            name: "grep".into(),
            input: serde_json::json!({"q": "x"}),
        });
        t.apply(&ServerEvent::ToolResult {
            id: String::new(),
            is_error: false,
            content: "ok".into(),
            forked: None,
            closed: None,
        });
        let call_index = 0;
        t.toggle_fold(call_index);
        assert!(t.visible_lines(true)[call_index].contains('\n'));
        t.toggle_fold(call_index);
        assert!(!t.visible_lines(true)[call_index].contains('\n'));
    }

    #[test]
    fn reasoning_shows_one_thinking_line_that_a_delta_removes() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::Reasoning);
        assert_eq!(t.visible_lines(true), vec!["thinking".to_string()]);
        t.apply(&ServerEvent::Reasoning);
        assert_eq!(
            t.lines.len(),
            1,
            "a second reasoning event does not stack markers"
        );
        t.apply(&ServerEvent::TextDelta {
            text: "answer".into(),
        });
        assert_eq!(t.visible_lines(true), vec!["answer".to_string()]);
    }

    #[test]
    fn turn_done_finishes_a_trailing_paragraph() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::TextDelta {
            text: "done soon".into(),
        });
        t.apply(&ServerEvent::TurnDone { reason: None });
        assert_eq!(t.lines, vec![Line::Paragraph("done soon".into())]);
        assert_eq!(t.visible_lines(true), vec!["done soon".to_string()]);
    }

    #[test]
    fn parsing_an_unknown_event_type_returns_none_instead_of_crashing() {
        assert!(ServerEvent::parse("mystery", "{}").is_none());
    }

    #[test]
    fn parsing_a_route_event_reads_provider_and_model() {
        let event = ServerEvent::parse(
            "route",
            r#"{"provider":"anthropic","model":"claude-sonnet-5","skipped":[]}"#,
        )
        .unwrap();
        match event {
            ServerEvent::Route {
                provider, model, ..
            } => {
                assert_eq!(provider, "anthropic");
                assert_eq!(model, "claude-sonnet-5");
            }
            other => panic!("expected Route, got {other:?}"),
        }
    }

    #[test]
    fn parsing_a_usage_event_sums_the_token_fields_it_finds() {
        let event = ServerEvent::parse(
            "usage",
            r#"{"input":10,"output":5,"cache_read":0,"cache_write":0,"reasoning":0,"cost_usd":0.0042}"#,
        )
        .unwrap();
        match event {
            ServerEvent::Usage { cost_usd, tokens } => {
                assert_eq!(cost_usd, Some(0.0042));
                assert_eq!(tokens, Some(15));
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn a_usage_event_with_no_token_fields_at_all_carries_no_token_count() {
        let event = ServerEvent::parse("usage", r#"{"cost_usd":0.01}"#).unwrap();
        match event {
            ServerEvent::Usage { tokens, .. } => assert_eq!(tokens, None),
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn a_compaction_event_closes_the_partial_text_and_prints_one_line_naming_the_summariser() {
        let mut t = Transcript::new();
        t.apply(&ServerEvent::TextDelta {
            text: "so far".into(),
        });
        let own = ServerEvent::parse("compaction", r#"{"content":"gist","own":true,"model":"m"}"#)
            .unwrap();
        t.apply(&own);
        let lines = t.visible_lines(true);
        assert_eq!(lines[0], "so far");
        assert_eq!(
            lines[1],
            "context summarised by m; earlier turns are no longer sent"
        );

        let provider =
            ServerEvent::parse("compaction", r#"{"content":"gist","signature":"s"}"#).unwrap();
        t.apply(&provider);
        assert_eq!(
            t.visible_lines(true)[2],
            "context compacted by the provider; earlier turns are no longer sent"
        );
    }

    #[test]
    fn a_limit_near_or_hit_is_one_notice_and_an_allowed_one_is_not_shown() {
        let notice = |data: &str| match ServerEvent::parse("rate_limit", data) {
            Some(ServerEvent::Limit { text, .. }) => text,
            _ => None,
        };
        assert_eq!(
            notice(r#"{"provider":"local","status":"rejected"}"#).as_deref(),
            Some("Rate limit reached")
        );
        assert_eq!(
            notice(r#"{"provider":"claude_code","status":"warning","utilization":0.98}"#)
                .as_deref(),
            Some("Approaching usage limit (98% used)")
        );
        assert_eq!(
            notice(r#"{"provider":"openai","status":"warning","utilization":0.95}"#).as_deref(),
            Some("Approaching rate limit (95% used)")
        );
        let soon = chrono::Utc::now().timestamp() + 3600;
        let hit = notice(&format!(
            r#"{{"provider":"claude_code","status":"rejected","resets_at":{soon}}}"#
        ))
        .unwrap();
        let at = chrono::DateTime::from_timestamp(soon, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%H:%M");
        assert_eq!(hit, format!("Usage limit reached, resets at {at}"));
        assert!(notice(r#"{"status":"allowed","utilization":0.1}"#).is_none());
        assert!(notice(r#"{"window":"five_hour"}"#).is_none());
    }

    /// A replayed or repeated limit prints only what a reader has not seen:
    /// a lifted one nothing, a held warning once, and a new warning after an
    /// `allowed` one again.
    #[test]
    fn a_lifted_or_repeated_limit_prints_no_new_line() {
        let mut t = Transcript::new();
        let past = chrono::Utc::now().timestamp() - 3600;
        let soon = chrono::Utc::now().timestamp() + 3600;
        let limit = |status: &str, at: i64| {
            format!(
                r#"{{"provider":"claude_code","window":"five_hour","status":"{status}","utilization":0.98,"resets_at":{at}}}"#
            )
        };
        assert!(ServerEvent::parse("rate_limit", &limit("rejected", past)).is_none());
        for (status, at) in [
            ("warning", soon),
            ("warning", soon + 30),
            ("allowed", soon),
            ("warning", soon),
        ] {
            if let Some(event) = ServerEvent::parse("rate_limit", &limit(status, at)) {
                t.apply(&event);
            }
        }
        let lines = t.visible_lines(true);
        let warnings = lines
            .iter()
            .filter(|l| l.starts_with("Approaching usage limit"))
            .count();
        assert_eq!(warnings, 2, "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("reached")), "{lines:?}");
    }

    #[test]
    fn a_call_a_fork_closed_reads_neutral_not_as_an_error() {
        for (forked, summary) in [
            ("not_run", "not run"),
            ("unknown", "outcome unknown"),
            ("source", "reports to the source session"),
        ] {
            let mut t = Transcript::default();
            let data = format!(
                r#"{{"id":"c1","is_error":true,"content":"Reworded by the server.","forked":"{forked}"}}"#
            );
            t.apply(&ServerEvent::parse("tool.result", &data).unwrap());
            let lines = t.visible_lines(true);
            assert_eq!(
                lines.last().unwrap(),
                &format!("{RESULT_GLYPH} {summary}"),
                "{lines:?}"
            );
        }
    }

    /// A call the server closed (a bridge decision timed out, a turn
    /// aborted) reads interrupted, never as an error.
    #[test]
    fn a_call_the_server_closed_reads_interrupted_not_as_an_error() {
        for closed in ["timed_out", "aborted"] {
            let mut t = Transcript::default();
            let data = format!(
                r#"{{"id":"c1","is_error":true,"content":"No decision came.","closed":"{closed}"}}"#
            );
            let event = ServerEvent::parse("tool.result", &data).unwrap();
            assert!(
                matches!(&event, ServerEvent::ToolResult { id, closed: Some(c), .. } if id == "c1" && c == closed),
                "{event:?}"
            );
            t.apply(&event);
            let lines = t.visible_lines(true);
            assert_eq!(
                lines.last().unwrap(),
                &format!("{RESULT_GLYPH} interrupted"),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn a_typed_childs_model_note_is_drawn_and_a_plain_session_item_is_not() {
        let mut t = Transcript::new();
        assert!(ServerEvent::parse("session", r#"{"cwd":"/w","tools":[]}"#).is_none());
        let noted = ServerEvent::parse(
            "session",
            r#"{"cwd":"/w","agent":{"name":"r","note":"Agent r asks for opus.\nAgent r sets hooks."}}"#,
        )
        .unwrap();
        t.apply(&noted);
        assert_eq!(
            t.visible_lines(true),
            ["Agent r asks for opus.", "Agent r sets hooks."]
        );
    }

    /// A hook's own line reads as it was written, one line per
    /// line, never as a failure.
    #[test]
    fn a_hook_line_is_a_notice_not_an_error() {
        let mut t = Transcript::new();
        let event = ServerEvent::parse(
            "error",
            r#"{"message":"Stop hook feedback:\nsave it","hook":true}"#,
        )
        .unwrap();
        assert!(matches!(event, ServerEvent::Notice { .. }));
        t.apply(&event);
        assert_eq!(t.visible_lines(true), ["Stop hook feedback:", "save it"]);
        assert!(matches!(
            ServerEvent::parse("error", r#"{"message":"boom"}"#).unwrap(),
            ServerEvent::Error { .. }
        ));
    }

    /// The server's own reason (`data.reason`) beats a reason the call's
    /// input carries, as the desktop card reads it.
    #[test]
    fn an_approvals_own_reason_beats_the_inputs() {
        let data = r#"{"approval_id":"a","tool_call_id":"c","name":"guard","input":{"reason":"input's","provider":"p"},"reason":"the server's"}"#;
        let ServerEvent::ApprovalNeeded { input, .. } =
            ServerEvent::parse("approval.needed", data).unwrap()
        else {
            panic!("an approval")
        };
        assert_eq!(input["reason"], "the server's");
        assert_eq!(input["provider"], "p");
    }

    /// A `turn.stalled` item is one notice line, minutes floored, seconds
    /// under a minute.
    #[test]
    fn a_stalled_turn_is_one_notice_line() {
        let mut t = Transcript::new();
        for data in [r#"{"silent_secs":3659}"#, r#"{"silent_secs":45}"#] {
            let event = ServerEvent::parse("turn.stalled", data).unwrap();
            assert!(matches!(event, ServerEvent::Notice { .. }));
            t.apply(&event);
        }
        assert_eq!(
            t.visible_lines(true),
            ["No output for 60 min", "No output for 45 s"]
        );
    }

    /// Another client's undo or redo rewrote files, so the TUI
    /// says so in a line even with no Undo of its own.
    #[test]
    fn an_undo_or_redo_is_one_line_naming_its_file_count() {
        let mut t = Transcript::new();
        for (kind, files) in [("undo", r#"["a","b"]"#), ("redo", r#"["a"]"#)] {
            let data = format!(r#"{{"turn":"t1","files":{files}}}"#);
            t.apply(&ServerEvent::parse(kind, &data).unwrap());
        }
        assert_eq!(t.visible_lines(true), ["Undid 2 files", "Redid 1 file"]);
    }

    fn parse(event: &str, data: &str) -> ServerEvent {
        ServerEvent::parse(event, data).unwrap()
    }

    /// An `auto.decision` is one muted line right
    /// under its call, in the words of `docs/omnix.md` 4.10, even with a later call
    /// drawn between.
    #[test]
    fn an_auto_decision_is_one_line_under_its_call() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            r#"{"id":"c1","name":"run_command","input":{"command":"git push"}}"#,
        ));
        t.apply(&parse(
            "tool.call",
            r#"{"id":"c2","name":"run_command","input":{"command":"ls"}}"#,
        ));
        t.apply(&parse(
            "auto.decision",
            r#"{"call_id":"c1","verdict":"deny","reason":"pushes to a remote","model":"claude-haiku-4-5"}"#,
        ));
        t.apply(&parse(
            "auto.decision",
            r#"{"call_id":"c2","verdict":"ask","reason":"a push always asks","model":null}"#,
        ));
        let lines = t.visible_lines(true);
        assert_eq!(
            lines[1],
            "Auto: denied (claude-haiku-4-5): pushes to a remote"
        );
        assert_eq!(lines[3], "Auto: asked: a push always asks");
        assert!(matches!(
            t.lines[1],
            Line::Auto {
                ref text,
                error: true
            } if text.starts_with("Auto: denied")
        ));
        assert!(matches!(t.lines[3], Line::Auto { error: false, .. }));
        let allowed = auto_decision_text(
            &serde_json::json!({"verdict": "allow", "reason": "reads the repo", "model": "m"}),
        );
        assert_eq!(
            allowed,
            ("Auto: allowed (m): reads the repo".to_string(), false)
        );
    }

    /// A running command's `tool.delta` text shows under its line, its
    /// last five lines only, and the result replaces it.
    #[test]
    fn a_running_commands_live_output_shows_under_its_line_until_the_result_replaces_it() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            r#"{"id":"c1","name":"run_command","input":{"command":"make"}}"#,
        ));
        for n in 1..=7 {
            let data = format!(r#"{{"call_id":"c1","stream":"stdout","text":"line {n}\n"}}"#);
            t.apply(&parse("tool.delta", &data));
        }
        t.apply(&parse(
            "tool.delta",
            r#"{"call_id":"other","stream":"stdout","text":"not mine"}"#,
        ));
        let shown = t.visible_lines(false).join("\n");
        assert_eq!(
            shown,
            "> Running run_command(make)\n  line 3\n  line 4\n  line 5\n  line 6\n  line 7"
        );
        t.apply(&parse("tool.result", r#"{"id":"c1","content":"done"}"#));
        assert_eq!(
            t.visible_lines(false),
            ["> run_command(make)", "\u{23bf} 1 lines"]
        );
    }

    /// A call the turn closed without a result loses its live output with
    /// the turn.
    #[test]
    fn a_turns_end_clears_live_output_its_calls_left() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            r#"{"id":"c1","name":"run_command","input":{"command":"make"}}"#,
        ));
        t.apply(&parse(
            "tool.delta",
            r#"{"call_id":"c1","stream":"stdout","text":"half\n"}"#,
        ));
        t.apply(&parse(
            "turn.done",
            r#"{"stop":{"type":"other","reason":"aborted"}}"#,
        ));
        assert!(!t.visible_lines(false).join("\n").contains("half"));
    }

    /// The live text keeps the newest 16 KiB, the result's own cap.
    #[test]
    fn live_output_keeps_only_the_newest_16_kib() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            r#"{"id":"c1","name":"run_command","input":{}}"#,
        ));
        let chunk = "x".repeat(4096);
        for _ in 0..5 {
            let data = format!(r#"{{"call_id":"c1","stream":"stdout","text":"{chunk}"}}"#);
            t.apply(&parse("tool.delta", &data));
        }
        let Some(Line::ToolCall { live, .. }) = t.lines.last() else {
            panic!("no call line");
        };
        assert_eq!(live.len(), LIVE_CAP);
    }

    /// A `reset` drops the partial reply the failed step streamed and says
    /// the retry started; the retried reply then reads on its own.
    #[test]
    fn a_reset_drops_the_partial_reply_and_says_the_retry_started() {
        let mut t = Transcript::new();
        t.apply(&parse("text.delta", r#"{"text":"half a rep"}"#));
        t.apply(&parse("reset", "{}"));
        t.apply(&parse("text.delta", r#"{"text":"the whole reply"}"#));
        t.apply(&parse("turn.done", r#"{"stop":{"type":"end_turn"}}"#));
        assert_eq!(t.visible_lines(true), [RESET_NOTICE, "the whole reply"]);
    }

    /// A turn a reopen closed after a crash says so.
    #[test]
    fn a_turn_a_crash_ended_says_so() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "turn.done",
            r#"{"stop":{"type":"other","reason":"crash"},"ts":"1"}"#,
        ));
        t.apply(&parse("turn.done", r#"{"stop":{"type":"end_turn"}}"#));
        assert_eq!(t.visible_lines(true), [CRASH_NOTICE]);
    }

    /// A refused settings file and the env scrub's notice are lines to
    /// read naming the file or the variables, never a failed turn.
    #[test]
    fn a_settings_refusal_and_a_notice_error_are_notice_lines_not_errors() {
        let refused = parse(
            "error",
            r#"{"message":"refused .claude/settings.json: expected value at line 1","kind":"settings"}"#,
        );
        let scrub = parse(
            "error",
            r#"{"message":"removed ANTHROPIC_API_KEY from the command's environment","notice":true}"#,
        );
        for event in [&refused, &scrub] {
            assert!(matches!(event, ServerEvent::Notice { .. }), "{event:?}");
        }
        let mut t = Transcript::new();
        t.apply(&refused);
        t.apply(&scrub);
        assert_eq!(
            t.visible_lines(true),
            [
                "refused .claude/settings.json: expected value at line 1",
                "removed ANTHROPIC_API_KEY from the command's environment"
            ]
        );
    }

    /// An expired CLI login is the error line, then its
    /// fix line; a `cli` error keeps its message whole.
    #[test]
    fn an_auth_error_draws_its_fix_line_under_the_error() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "error",
            r#"{"message":"Failed to authenticate: OAuth session expired\nrun claude login in a terminal, then send again","kind":"auth"}"#,
        ));
        t.apply(&parse(
            "error",
            r#"{"message":"tool crashed","kind":"cli"}"#,
        ));
        assert_eq!(
            t.visible_lines(true),
            [
                "error: Failed to authenticate: OAuth session expired",
                "fix: run claude login in a terminal, then send again",
                "error: tool crashed"
            ]
        );
    }

    /// `trust.decided` is one line naming the root, either way.
    #[test]
    fn trust_decided_is_one_notice_line() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "trust.decided",
            r#"{"root":"C:/w/app","hooks_hash":"ab","trusted":true}"#,
        ));
        t.apply(&parse(
            "trust.decided",
            r#"{"root":"C:/w/app","hooks_hash":"ab","trusted":false}"#,
        ));
        assert_eq!(
            t.visible_lines(true),
            [
                "Trusted the project hooks in C:/w/app",
                "Did not trust the project hooks in C:/w/app"
            ]
        );
    }

    /// The child agent tools head as what they do and read their result
    /// in one line; a failed or stopped `agent_done` says so.
    #[test]
    fn the_child_agent_tools_head_and_summarise_their_results() {
        let cases = [
            (
                "agent_wait",
                r#"{"id":"k1"}"#,
                false,
                r#"{"child_id":"k1","text":"\nAll green.\nmore","timed_out":false,"aborted":false}"#,
                "Wait for agent(k1)",
                "Agent replied: All green.",
            ),
            (
                "agent_wait",
                r#"{"id":"k1"}"#,
                false,
                r#"{"child_id":"k1","text":null,"timed_out":true,"aborted":false}"#,
                "Wait for agent(k1)",
                "Timed out waiting for the agent",
            ),
            (
                "mcp__omnix__agent_send",
                r#"{"id":"k1","text":"also docs"}"#,
                false,
                r#"{"child_id":"k1","queued":true}"#,
                "Message agent(k1)",
                "Message queued",
            ),
            (
                "agent_stop",
                r#"{"id":"k1"}"#,
                false,
                r#"{"child_id":"k1","stopped":["k2","k1"]}"#,
                "Stop agent(k1)",
                "Stopped 2 agents",
            ),
            (
                "agent_done",
                r#"{"child_id":"k1"}"#,
                true,
                r#"{"child_id":"k1","error":"the child panicked"}"#,
                "Agent finished(k1)",
                "Agent failed: the child panicked",
            ),
            (
                "agent_done",
                r#"{"child_id":"k1"}"#,
                false,
                r#"{"child_id":"k1","text":null,"aborted":true}"#,
                "Agent finished(k1)",
                "Agent stopped",
            ),
        ];
        for (name, input, is_error, content, head, summary) in cases {
            let mut t = Transcript::new();
            let call = format!(r#"{{"id":"c1","name":"{name}","input":{input}}}"#);
            t.apply(&parse("tool.call", &call));
            let result = format!(r#"{{"id":"c1","is_error":{is_error},"content":{content}}}"#);
            t.apply(&parse("tool.result", &result));
            assert_eq!(
                t.visible_lines(false),
                [format!("> {head}"), format!("\u{23bf} {summary}")],
                "{name}"
            );
        }
    }

    /// One call and its result, as the log writes
    /// them.
    fn call_and_result(t: &mut Transcript, id: &str, name: &str, input: &str, result: &str) {
        t.apply(&parse(
            "tool.call",
            &format!(r#"{{"id":"{id}","name":"{name}","input":{input}}}"#),
        ));
        t.apply(&parse(
            "tool.result",
            &format!(r#"{{"id":"{id}","content":{result}}}"#),
        ));
    }

    fn read_of(t: &mut Transcript, id: &str, path: &str) {
        let content = serde_json::json!({"content": "one\ntwo\n", "total_lines": 2}).to_string();
        call_and_result(
            t,
            id,
            "read_file",
            &format!(r#"{{"path":"{path}"}}"#),
            &serde_json::to_string(&content).unwrap(),
        );
    }

    /// Consecutive successful reads fold into
    /// one `Read N files` row with the names after it; a search keeps its
    /// own row and a lone read after it reads alone.
    #[test]
    fn consecutive_successful_reads_fold_into_one_row_naming_the_files() {
        let mut t = Transcript::new();
        t.cwd = Some("/w".into());
        read_of(&mut t, "r1", "src/a.rs");
        read_of(&mut t, "r2", "/w/src/b.rs");
        call_and_result(
            &mut t,
            "s1",
            "grep_files",
            r#"{"pattern":"todo"}"#,
            r#"{"matches":["src/a.rs:3:todo"]}"#,
        );
        read_of(&mut t, "r3", "src/c.rs");
        assert_eq!(
            t.visible_lines(false),
            [
                "> Read 2 files  a.rs, b.rs",
                "> Search(todo)",
                "\u{23bf} Found 1 line",
                "> Read(src/c.rs)",
                "\u{23bf} Read 2 lines",
            ]
        );
        // Enter opens the run onto each read's own rows.
        t.toggle_fold(0);
        assert_eq!(
            t.visible_lines(false)[0],
            "> Read 2 files  a.rs, b.rs\n  > Read(src/a.rs)\n  \u{23bf} Read 2 lines\n  > Read(src/b.rs)\n  \u{23bf} Read 2 lines"
        );
        // Two reads of one file read as that file.
        let mut t = Transcript::new();
        read_of(&mut t, "r1", "src/a.rs");
        read_of(&mut t, "r2", "src/a.rs");
        assert_eq!(t.visible_lines(false), ["> Read src/a.rs"]);
    }

    /// A failed read keeps its own row and splits the reads around it; a
    /// read its turn left without a result never merges.
    #[test]
    fn a_failed_or_interrupted_read_keeps_its_own_row() {
        let mut t = Transcript::new();
        read_of(&mut t, "r1", "a.rs");
        t.apply(&parse(
            "tool.call",
            r#"{"id":"r2","name":"read_file","input":{"path":"gone.rs"}}"#,
        ));
        t.apply(&parse(
            "tool.result",
            r#"{"id":"r2","is_error":true,"content":"not found"}"#,
        ));
        read_of(&mut t, "r3", "c.rs");
        read_of(&mut t, "r4", "d.rs");
        t.apply(&parse(
            "tool.call",
            r#"{"id":"r5","name":"read_file","input":{"path":"e.rs"}}"#,
        ));
        t.apply(&parse(
            "turn.done",
            r#"{"stop":{"type":"other","reason":"aborted"}}"#,
        ));
        assert_eq!(
            t.visible_lines(false),
            [
                "> Read(a.rs)",
                "\u{23bf} Read 2 lines",
                "> Read(gone.rs)",
                "\u{23bf} error: not found",
                "> Read 2 files  c.rs, d.rs",
                "> Read(e.rs)",
                "\u{23bf} interrupted",
            ]
        );
    }

    /// A parallel batch logs its calls first, then their results in any
    /// order: each result lands under its own call, and the reads fold.
    #[test]
    fn a_batchs_results_land_under_their_calls_and_its_reads_fold() {
        let mut t = Transcript::new();
        for (id, path) in [("c1", "a.rs"), ("c2", "b.rs")] {
            t.apply(&parse(
                "tool.call",
                &format!(r#"{{"id":"{id}","name":"Read","input":{{"file_path":"{path}"}}}}"#),
            ));
        }
        t.apply(&parse("tool.result", r#"{"id":"c2","content":"x\n"}"#));
        assert_eq!(
            t.visible_lines(false),
            [
                "> Running Read(a.rs)",
                "> Read(b.rs)",
                "\u{23bf} Read 1 line"
            ]
        );
        t.apply(&parse("tool.result", r#"{"id":"c1","content":"y\n"}"#));
        assert_eq!(t.visible_lines(false), ["> Read 2 files  a.rs, b.rs"]);
        // A result still lands under its call when text came after it.
        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            r#"{"id":"k","name":"run_command","input":{"command":"ls"}}"#,
        ));
        t.apply(&parse("text.delta", r#"{"text":"meanwhile"}"#));
        t.apply(&parse("tool.result", r#"{"id":"k","content":"a"}"#));
        assert_eq!(
            t.visible_lines(false),
            ["> run_command(ls)", "\u{23bf} 1 lines", "meanwhile"]
        );
    }

    /// An edit heads `Edit` (`Write` for a patch that only adds) and its
    /// result reads in Codex's verbs, `old → new` for a move, each file's
    /// diff under its title once opened, and a failure verb first.
    #[test]
    fn an_edits_result_reads_in_codexs_verbs() {
        let mut t = Transcript::new();
        let add = serde_json::json!({"patch": "*** Begin Patch\n*** Add File: notes.txt\n+one\n+two\n*** End Patch"});
        call_and_result(
            &mut t,
            "p1",
            "apply_patch",
            &add.to_string(),
            r#""{\"applied\":[\"notes.txt\"],\"deleted\":[],\"replaced\":[]}""#,
        );
        assert_eq!(
            t.visible_lines(false),
            ["> Write(notes.txt)", "\u{23bf} Added notes.txt +2 -0"]
        );
        t.toggle_fold(1);
        assert_eq!(
            t.visible_lines(false)[1],
            "\u{23bf} Added notes.txt +2 -0\n1 +one\n2 +two"
        );

        let mut t = Transcript::new();
        let moved = serde_json::json!({"patch": "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** Delete File: old.rs\n*** End Patch"});
        call_and_result(
            &mut t,
            "p2",
            "apply_patch",
            &moved.to_string(),
            r#"{"applied":["b.rs"],"deleted":[{"path":"old.rs","lines":4}],"replaced":[]}"#,
        );
        assert_eq!(
            t.visible_lines(false),
            ["> Edit(2 files)", "\u{23bf} Edited 2 files +1 -5"]
        );
        t.toggle_fold(1);
        assert!(
            t.visible_lines(false)[1]
                .contains("Edited a.rs \u{2192} b.rs +1 -1\n1 -x\n2 +y\nDeleted old.rs +0 -4"),
            "{:?}",
            t.visible_lines(false)
        );

        let mut t = Transcript::new();
        t.apply(&parse(
            "tool.call",
            &format!(r#"{{"id":"p3","name":"apply_patch","input":{}}}"#, add),
        ));
        t.apply(&parse(
            "tool.result",
            r#"{"id":"p3","is_error":true,"content":"notes.txt already exists\nmore"}"#,
        ));
        assert_eq!(
            t.visible_lines(false)[1],
            "\u{23bf} Failed to add notes.txt: notes.txt already exists"
        );
    }

    /// A `user` item draws once, dimmed by the renderer, with its files; a
    /// `shell` item draws its command card with Codex's ten line preview
    /// and its failure.
    #[test]
    fn a_user_item_and_a_shell_item_draw_from_the_log() {
        let mut t = Transcript::new();
        t.apply(&parse(
            "user",
            r#"{"text":"look at @src/a.rs\nand fix it","attachments":[{"name":"a.rs","mime":"","path":"p","bytes":3}]}"#,
        ));
        let output: String = (1..=14).map(|n| format!("line {n}\n")).collect();
        let shell =
            serde_json::json!({"command": "cargo test", "output": output, "exit_code": 101});
        t.apply(&parse("shell", &shell.to_string()));
        t.apply(&parse(
            "shell",
            r#"{"command":"true","output":"","exit_code":0}"#,
        ));
        t.apply(&parse(
            "shell",
            r#"{"command":"sleep 9","output":"half\n","exit_code":null,"interrupted":true}"#,
        ));
        let lines = t.visible_lines(true);
        assert_eq!(
            lines[0],
            "\u{203a} look at @src/a.rs\n  and fix it\n  Attached a.rs"
        );
        assert_eq!(
            lines[1],
            "! cargo test\n\u{23bf} line 1\n  line 2\n  line 3\n  line 4\n  line 5\n  \u{2026} +4 lines\n  line 10\n  line 11\n  line 12\n  line 13\n  line 14\n  Failed (exit 101)"
        );
        assert_eq!(lines[2], "! true\n\u{23bf} No output");
        assert_eq!(lines[3], "! sleep 9\n\u{23bf} half\n  Interrupted");
        // Enter opens every line.
        t.toggle_fold(1);
        assert!(t.visible_lines(true)[1].contains("line 7"));
        assert_eq!(t.last_shell(), Some(("sleep 9", "half\n", None)));
        // A steer's `user` item says so; the assistant item is read for
        // `/copy`, never drawn.
        assert!(matches!(
            parse("user", r#"{"text":"also docs","steer":true}"#),
            ServerEvent::User { steer: true, .. }
        ));
        let reply = parse(
            "assistant",
            r#"{"role":"assistant","content":[{"type":"text","text":"Done."},{"type":"tool_use","id":"x"}]}"#,
        );
        assert!(matches!(&reply, ServerEvent::Assistant { text } if text == "Done."));
        let before = t.lines.len();
        t.apply(&reply);
        assert_eq!(t.lines.len(), before);
    }

    /// A parent agent's message, steered or resuming the
    /// child, ends its user line ` (from parent)`; the person's does not.
    #[test]
    fn a_parents_message_ends_its_user_line_from_parent() {
        let mut t = Transcript::new();
        t.apply(&parse("user", r#"{"text":"check a"}"#));
        t.apply(&parse(
            "user",
            r#"{"text":"also b\nand c","steer":true,"from":"parent"}"#,
        ));
        t.apply(&parse("user", r#"{"text":"and now d","from":"parent"}"#));
        let lines = t.visible_lines(true);
        assert_eq!(lines[0], "\u{203a} check a");
        assert_eq!(lines[1], "\u{203a} also b\n  and c (from parent)");
        assert_eq!(lines[2], "\u{203a} and now d (from parent)");
    }
}

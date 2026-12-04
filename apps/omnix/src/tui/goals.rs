//! The terminal's commands for worktrees, goals and loops (`docs/omnix.md` 4.10's
//! "Worktrees, goals and loops"): `/new [--worktree]`, `/apply`, `/goal`,
//! `/loop` and `/best-of`, each one server call made by `mod.rs`'s loop
//! (`run`), and the status line's `goal 3/20` and `loops 2` (`Track`).

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::tui::client::Client;

/// What one of these slash commands asks the server.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// `/new [--worktree]`: a new session in the current folder.
    NewSession {
        worktree: bool,
    },
    /// `/apply [target] [mode]`: the open session, the last compare
    /// table's run `n`, or a child by id.
    Apply {
        target: Option<String>,
        mode: Option<String>,
    },
    SetGoal(String),
    StopGoal,
    ShowGoal,
    AddLoop {
        interval_secs: u64,
        prompt: String,
    },
    ListLoops,
    StopLoop(String),
    BestOf(Option<u64>),
}

/// What `run` came back with: a line to show, or a session to switch to.
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    Say(String),
    Open(String),
}

/// The apply modes `/apply` takes.
const MODES: [&str; 3] = ["merge", "squash", "patch"];

/// `/loop`'s interval: `90s`, `5m`, `1h`, or bare seconds.
pub fn parse_interval(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => text.split_at(at),
        None => (text, "s"),
    };
    let n: u64 = number.parse().ok()?;
    let secs = match unit {
        "s" => n,
        "m" => n.checked_mul(60)?,
        "h" => n.checked_mul(3600)?,
        _ => return None,
    };
    Some(secs)
}

/// One of these slash commands read into an `Ask`, or the usage
/// line a malformed one shows instead (`Err`).
pub fn parse(name: &str, arg: &str) -> Option<Result<Ask, String>> {
    let words: Vec<&str> = arg.split_whitespace().collect();
    Some(match name {
        "new" => match words.as_slice() {
            [] => Ok(Ask::NewSession { worktree: false }),
            ["--worktree"] => Ok(Ask::NewSession { worktree: true }),
            _ => Err(
                "/new [--worktree]: a new session here, in its own worktree with the flag".into(),
            ),
        },
        "apply" => {
            let mode = words
                .iter()
                .find(|w| MODES.contains(w))
                .map(|w| w.to_string());
            let rest: Vec<&&str> = words.iter().filter(|w| !MODES.contains(w)).collect();
            match rest.as_slice() {
                [] => Ok(Ask::Apply { target: None, mode }),
                [target] => Ok(Ask::Apply {
                    target: Some(target.to_string()),
                    mode,
                }),
                _ => Err("/apply [n or child id] [merge|squash|patch]".into()),
            }
        }
        "goal" => match arg.trim() {
            "" => Ok(Ask::ShowGoal),
            "stop" => Ok(Ask::StopGoal),
            text => Ok(Ask::SetGoal(text.to_string())),
        },
        "loop" => match words.as_slice() {
            [] => Ok(Ask::ListLoops),
            ["stop", id] => Ok(Ask::StopLoop(id.to_string())),
            [interval, ..] if words.len() > 1 => match parse_interval(interval) {
                Some(secs) => Ok(Ask::AddLoop {
                    interval_secs: secs,
                    prompt: arg.trim()[interval.len()..].trim().to_string(),
                }),
                None => {
                    Err("/loop <interval> <prompt>: the interval as 90s, 5m, 1h or seconds".into())
                }
            },
            _ => Err("/loop <interval> <prompt>, /loop, or /loop stop <id>".into()),
        },
        "best-of" => match words.as_slice() {
            [] => Ok(Ask::BestOf(None)),
            [n] => n
                .parse()
                .map(|n| Ask::BestOf(Some(n)))
                .map_err(|_| "/best-of [n]: n runs of the last message, 2 to 6".into()),
            _ => Err("/best-of [n]".into()),
        },
        _ => return None,
    })
}

/// The server's `{error}` sentence, or the status.
fn refused(what: &str, status: u16, body: &Value) -> anyhow::Error {
    match body["error"].as_str() {
        Some(e) => anyhow::anyhow!("{what}: {e}"),
        None => anyhow::anyhow!("{what}: the server answered {status}"),
    }
}

/// Runs `ask` against the server for the open session `id`.
pub fn run(client: &Client, id: &str, ask: Ask) -> Result<Done> {
    match ask {
        Ask::NewSession { worktree } => {
            let cwd = client
                .list_sessions()?
                .into_iter()
                .find(|r| r["id"] == id)
                .and_then(|r| r["cwd"].as_str().map(str::to_string));
            let (cwd, capability) = match &cwd {
                // A worktree session's own folder is its worktree: a new one
                // starts in the checkout the worktree came from.
                Some(c) => (Some(c.clone()), "default"),
                None => (None, "default"),
            };
            let body = json!({"capability": capability, "cwd": cwd, "worktree": worktree});
            let (status, value) = client.call("POST", "/sessions", Some(&body))?;
            if status != 200 {
                return Err(refused("new", status, &value));
            }
            let new = value["id"].as_str().context("the new session has no id")?;
            Ok(Done::Open(new.to_string()))
        }
        Ask::Apply { target, mode } => {
            let session = match target {
                None => id.to_string(),
                Some(t) => match t.parse::<usize>() {
                    Ok(n) => compare_run(client, id, n)?,
                    Err(_) => t,
                },
            };
            let body = json!({"mode": mode});
            let path = format!("/sessions/{session}/worktree/apply");
            let (status, value) = client.call("POST", &path, Some(&body))?;
            if status != 200 {
                return Err(refused("apply", status, &value));
            }
            let files = value["files"].as_array().map_or(0, Vec::len);
            Ok(Done::Say(format!(
                "Applied {} to {} ({}, {files} files)",
                value["branch"].as_str().unwrap_or_default(),
                value["base"].as_str().unwrap_or_default(),
                value["mode"].as_str().unwrap_or_default(),
            )))
        }
        Ask::SetGoal(text) => {
            let (status, value) = client.call(
                "POST",
                &format!("/sessions/{id}/goal"),
                Some(&json!({"text": text})),
            )?;
            if status != 200 {
                return Err(refused("goal", status, &value));
            }
            Ok(Done::Say(goal_line(&value["goal"])))
        }
        Ask::StopGoal => {
            let (status, value) = client.call("DELETE", &format!("/sessions/{id}/goal"), None)?;
            if status != 200 {
                return Err(refused("goal", status, &value));
            }
            Ok(Done::Say(goal_line(&value["goal"])))
        }
        Ask::ShowGoal => {
            let row = row_of(client, id)?;
            Ok(Done::Say(match row["goal"].is_object() {
                true => goal_line(&row["goal"]),
                false => "No goal: /goal <text> sets one".to_string(),
            }))
        }
        Ask::AddLoop {
            interval_secs,
            prompt,
        } => {
            let body = json!({"interval_secs": interval_secs, "prompt": prompt});
            let (status, value) =
                client.call("POST", &format!("/sessions/{id}/loops"), Some(&body))?;
            if status != 200 {
                return Err(refused("loop", status, &value));
            }
            Ok(Done::Say(format!("Added {}", loop_line(&value["loop"]))))
        }
        Ask::ListLoops => {
            let (status, value) = client.call("GET", &format!("/sessions/{id}/loops"), None)?;
            if status != 200 {
                return Err(refused("loop", status, &value));
            }
            let loops = value["loops"].as_array().cloned().unwrap_or_default();
            Ok(Done::Say(match loops.is_empty() {
                true => "No loops: /loop <interval> <prompt> adds one".to_string(),
                false => loops.iter().map(loop_line).collect::<Vec<_>>().join("\n"),
            }))
        }
        Ask::StopLoop(loop_id) => {
            let path = format!("/sessions/{id}/loops/{loop_id}");
            let (status, value) = client.call("DELETE", &path, None)?;
            if status != 200 {
                return Err(refused("loop", status, &value));
            }
            Ok(Done::Say(format!("Stopped loop {loop_id}")))
        }
        Ask::BestOf(n) => {
            let body = match n {
                Some(n) => json!({"n": n}),
                None => json!({}),
            };
            let (status, value) =
                client.call("POST", &format!("/sessions/{id}/best-of"), Some(&body))?;
            if status != 200 {
                return Err(refused("best-of", status, &value));
            }
            let runs = value["runs"].as_array().map_or(0, Vec::len);
            Ok(Done::Say(format!(
                "Best of {runs} started; the compare table prints when every run ends"
            )))
        }
    }
}

/// The open session's row.
fn row_of(client: &Client, id: &str) -> Result<Value> {
    client
        .list_sessions()?
        .into_iter()
        .find(|r| r["id"] == id)
        .with_context(|| format!("no session {id}"))
}

/// Run `n` (from 1) of the session's last `best_of.result`.
fn compare_run(client: &Client, id: &str, n: usize) -> Result<String> {
    let items = client.read_log(id, 0, None)?;
    let Some(result) = items.iter().rev().find(|i| i["item"] == "best_of.result") else {
        bail!("this session has no compare table yet");
    };
    let runs = result["data"]["runs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    n.checked_sub(1)
        .and_then(|i| runs.get(i))
        .and_then(|r| r["id"].as_str().map(str::to_string))
        .with_context(|| format!("the compare table has no run {n}"))
}

/// A goal in one line: `Goal: <text> (round 3 of 20)`, or how it ended.
pub fn goal_line(goal: &Value) -> String {
    let text = goal["text"].as_str().unwrap_or_default();
    let round = goal["round"].as_u64().unwrap_or(0);
    let max = goal["max_rounds"].as_u64().unwrap_or(0);
    let reason = goal["reason"].as_str();
    match goal["state"].as_str().unwrap_or_default() {
        "active" => format!("Goal: {text} (round {round} of {max})"),
        "met" => {
            let rounds = if round == 1 { "round" } else { "rounds" };
            format!("Goal met in {round} {rounds}: {text}")
        }
        state => format!(
            "Goal {}: {}",
            match state {
                "rounds" => "not met",
                "idle" => "stopped idle",
                other => other,
            },
            reason.unwrap_or(text)
        ),
    }
}

/// A loop in one line: `<id>  every 5 min: <prompt> (3 runs)`, or how it
/// ended.
pub fn loop_line(l: &Value) -> String {
    let secs = l["interval_secs"].as_u64().unwrap_or(0);
    let every = if secs.is_multiple_of(3600) {
        format!("{} h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    };
    let runs = l["runs"].as_u64().unwrap_or(0);
    let tail = match l["state"].as_str() {
        Some("ended") => format!(", {}", l["reason"].as_str().unwrap_or("ended")),
        _ => String::new(),
    };
    format!(
        "{}  every {every}: {} ({runs} runs{tail})",
        l["id"].as_str().unwrap_or_default(),
        l["prompt"].as_str().unwrap_or_default()
    )
}

/// The status line's part for goals and loops: `goal 3/20` while the open
/// session's goal is active, `loops 2` while loops are, read from its row
/// every few seconds once either was seen.
#[derive(Debug, Default)]
pub struct Track {
    goal: Option<(u64, u64)>,
    loops: usize,
    watching: bool,
    last: Option<Instant>,
}

/// How often `Track` asks for the row while it watches.
const EVERY: Duration = Duration::from_secs(2);

impl Track {
    /// Starts watching after a goal or loop command.
    pub fn watch(&mut self) {
        self.watching = true;
        self.last = None;
    }

    /// Reads the open session's row when due (and once at the first tick);
    /// quiet once nothing is active.
    pub fn tick(&mut self, client: &Client, id: &str) {
        // The first tick always looks, so a session opened with a goal or
        // loops already set shows them.
        let first = self.last.is_none();
        if (!self.watching && !first) || self.last.is_some_and(|at| at.elapsed() < EVERY) {
            return;
        }
        self.last = Some(Instant::now());
        let Ok(row) = row_of(client, id) else { return };
        self.take_row(&row);
        if let Ok((200, v)) = client.call("GET", &format!("/sessions/{id}/loops"), None) {
            self.take_loops(&v);
        }
        self.watching = self.loops > 0 || self.goal.is_some();
    }

    /// The goal from a row.
    pub fn take_row(&mut self, row: &Value) {
        let g = &row["goal"];
        self.goal = (g["state"] == "active").then(|| {
            (
                g["round"].as_u64().unwrap_or(0),
                g["max_rounds"].as_u64().unwrap_or(0),
            )
        });
        if self.goal.is_some() {
            self.watching = true;
        }
    }

    /// Counts the active loops of a `GET .../loops` answer.
    pub fn take_loops(&mut self, value: &Value) {
        self.loops = active_loops(value);
        if self.loops > 0 {
            self.watching = true;
        }
    }

    /// ` • goal 3/20 • loops 2`, empty with neither.
    pub fn status(&self) -> String {
        let mut out = String::new();
        if let Some((round, max)) = self.goal {
            out.push_str(&format!(" \u{2022} goal {round}/{max}"));
        }
        if self.loops > 0 {
            out.push_str(&format!(" \u{2022} loops {}", self.loops));
        }
        out
    }
}

fn active_loops(value: &Value) -> usize {
    value["loops"]
        .as_array()
        .map_or(0, |l| l.iter().filter(|l| l["state"] == "active").count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_command_reads_into_its_ask_or_its_usage_line() {
        assert_eq!(
            parse("new", ""),
            Some(Ok(Ask::NewSession { worktree: false }))
        );
        assert_eq!(
            parse("new", "--worktree"),
            Some(Ok(Ask::NewSession { worktree: true }))
        );
        assert!(matches!(parse("new", "x"), Some(Err(_))));
        assert_eq!(
            parse("apply", "2 squash"),
            Some(Ok(Ask::Apply {
                target: Some("2".into()),
                mode: Some("squash".into())
            }))
        );
        assert_eq!(
            parse("apply", ""),
            Some(Ok(Ask::Apply {
                target: None,
                mode: None
            }))
        );
        assert_eq!(
            parse("goal", "ship it"),
            Some(Ok(Ask::SetGoal("ship it".into())))
        );
        assert_eq!(parse("goal", "stop"), Some(Ok(Ask::StopGoal)));
        assert_eq!(parse("goal", ""), Some(Ok(Ask::ShowGoal)));
        assert_eq!(
            parse("loop", "5m check the build"),
            Some(Ok(Ask::AddLoop {
                interval_secs: 300,
                prompt: "check the build".into()
            }))
        );
        assert_eq!(
            parse("loop", "stop abc"),
            Some(Ok(Ask::StopLoop("abc".into())))
        );
        assert_eq!(parse("loop", ""), Some(Ok(Ask::ListLoops)));
        assert!(matches!(parse("loop", "soon do it"), Some(Err(_))));
        assert_eq!(parse("best-of", "3"), Some(Ok(Ask::BestOf(Some(3)))));
        assert_eq!(parse("model", ""), None);
    }

    #[test]
    fn an_interval_reads_seconds_minutes_and_hours() {
        assert_eq!(parse_interval("90s"), Some(90));
        assert_eq!(parse_interval("5m"), Some(300));
        assert_eq!(parse_interval("1h"), Some(3600));
        assert_eq!(parse_interval("120"), Some(120));
        assert_eq!(parse_interval("5d"), None);
        assert_eq!(parse_interval("m"), None);
    }

    #[test]
    fn a_goal_and_a_loop_read_as_one_line_and_the_status_counts_them() {
        let goal = json!({"text": "ship", "round": 3, "max_rounds": 20, "state": "active"});
        assert_eq!(goal_line(&goal), "Goal: ship (round 3 of 20)");
        let met = json!({"text": "ship", "round": 1, "max_rounds": 20, "state": "met"});
        assert_eq!(goal_line(&met), "Goal met in 1 round: ship");
        let idle = json!({"text": "ship", "state": "idle", "reason": "no activity for 900 s"});
        assert_eq!(goal_line(&idle), "Goal stopped idle: no activity for 900 s");
        let l = json!({"id": "L1", "interval_secs": 300, "prompt": "check", "runs": 2, "state": "ended", "reason": "ended after 2 idle runs"});
        assert_eq!(
            loop_line(&l),
            "L1  every 5 min: check (2 runs, ended after 2 idle runs)"
        );
        let mut track = Track::default();
        assert_eq!(track.status(), "");
        track.take_row(&json!({"goal": goal}));
        track.take_loops(&json!({"loops": [{"state": "active"}, {"state": "ended"}]}));
        assert_eq!(track.status(), " \u{2022} goal 3/20 \u{2022} loops 1");
    }
}

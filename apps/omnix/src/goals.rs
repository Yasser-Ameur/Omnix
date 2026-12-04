//! A session's goal (`docs/omnix.md` 4.19):
//! `POST /sessions/{id}/goal` sets an objective the session keeps working
//! toward across turns. After each `turn.done` the server asks the
//! classifier's route (4.3) whether the goal is met, through a strict
//! `{met, next}` schema (`omnix::run::judge_goal`), and a goal not met
//! starts the next round, a turn whose `user` item is `next` with `goal:
//! true`, until it is met, `max_rounds` is spent, the session sits idle
//! past `idle_limit_secs`, a turn is refused, fails or is stopped, or the
//! user deletes the goal. The ideas are Claude Code's `/goal` (a session
//! scoped condition an evaluator judges after each turn) and the DeepSeek
//! harness's `goal-round-driver` (`packages/goal/goal-round-driver/src/
//! index.ts`: one round reserved at a time, driven only at quiescence, the
//! round count a hard cap); the code is Omnix's own.
//!
//! The goal lives in the run folder's `flags.json` (`flags`), so it holds
//! across restarts and never adds a log item of its own: a goal round is a
//! turn like any other, logged through `turn::record`.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use omnix::log;
use serde_json::{Value, json};

use crate::remote::Principal;
use crate::serve::{ServeState, SimpleResponse};

/// The run folder's `flags.json`: one small JSON object per session that
/// never becomes a log item (an item after the last `turn.done` would
/// change the row's `state`). Another feature keeps its own keys in the same
/// file; this one's are `goal`, `goal_judged`, `loops`,
/// `worktree_applied` and `best_of`. Every write reads the whole file,
/// changes its own keys and renames a temporary file over it, every other
/// key kept as it was.
pub(crate) mod flags {
    use std::path::Path;
    use std::sync::Mutex;

    use serde_json::{Map, Value, json};

    pub const FILE: &str = "flags.json";

    /// One writer at a time per process: a read, change and rename is not
    /// atomic on its own, and the goal driver, the loop timer and the
    /// routes all write the same files.
    static WRITE: Mutex<()> = Mutex::new(());

    /// The writers' lock, for a caller that must read and act on the flags
    /// with no writer between (the boot retention sweep, `Sessions::
    /// update_flags`). Lock order everywhere: this, then `Sessions`'
    /// sessions lock, then its flags lock, then its deleted lock.
    pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
        WRITE.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The flags of the session in `dir`: empty when the file is missing.
    /// A file that cannot be read or does not parse reads as empty here,
    /// for a row, and is never overwritten (`update` refuses it).
    pub fn read(dir: &Path) -> Map<String, Value> {
        load(dir).unwrap_or_default()
    }

    pub(crate) fn load(dir: &Path) -> std::io::Result<Map<String, Value>> {
        match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(map)) => Ok(map),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} is not a JSON object", dir.join(FILE).display()),
                )),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(e),
        }
    }

    /// Runs `change` on the flags and writes them back through a
    /// temporary file renamed over `flags.json`, the keys `change` did not
    /// touch kept. A file that cannot be read or parsed is left alone and
    /// the error returned, so another feature's keys are never lost.
    pub fn update<T>(
        dir: &Path,
        change: impl FnOnce(&mut Map<String, Value>) -> T,
    ) -> std::io::Result<T> {
        let _held = WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let mut map = load(dir)?;
        let out = change(&mut map);
        let tmp = dir.join(format!("{FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(map))?)?;
        std::fs::rename(&tmp, dir.join(FILE))?;
        Ok(out)
    }

    /// [`update`], but nothing is read or written once `deleted` answers
    /// true (asked under the writers' lock): `None`. A session deleted
    /// before the write never gets a file back, whether its folder is
    /// still there or not.
    pub fn update_live<T>(
        dir: &Path,
        deleted: impl Fn() -> bool,
        change: impl FnOnce(&mut Map<String, Value>) -> T,
    ) -> std::io::Result<Option<T>> {
        let _held = WRITE.lock().unwrap_or_else(|p| p.into_inner());
        if deleted() {
            return Ok(None);
        }
        let mut map = load(dir)?;
        let out = change(&mut map);
        let tmp = dir.join(format!("{FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(map))?)?;
        std::fs::rename(&tmp, dir.join(FILE))?;
        Ok(Some(out))
    }

    /// A row's `worktree`, `best_of` and `goal` (`docs/omnix.md` 4.10's `GET
    /// /sessions`): the `session` item's `worktree` with `applied` from
    /// the flags, its `best_of`, and the flags' `goal`.
    pub fn row_fields(row: &mut Value, session: Option<&Value>, dir: &Path) {
        let flags = read(dir);
        let worktree = session
            .and_then(|s| s.get("worktree"))
            .filter(|w| w.is_object())
            .map(|w| {
                let mut w = w.clone();
                w["applied"] = flags
                    .get("worktree_applied")
                    .cloned()
                    .unwrap_or(Value::Null);
                w
            });
        row["worktree"] = json!(worktree);
        row["best_of"] = session
            .and_then(|s| s.get("best_of"))
            .cloned()
            .unwrap_or(Value::Null);
        row["goal"] = flags.get("goal").cloned().unwrap_or(Value::Null);
    }
}

/// `max_rounds` when a post names none, and the most it takes.
pub const DEFAULT_MAX_ROUNDS: u64 = 20;
pub const MAX_ROUNDS: u64 = 100;

/// `idle_limit_secs` when a post names none, and its bounds.
pub const DEFAULT_IDLE_SECS: u64 = 900;
pub const IDLE_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;

/// The longest goal text taken.
pub const TEXT_MAX: usize = 4000;

/// How often a goal's driver looks at its session.
const POLL: Duration = Duration::from_millis(200);

/// What this server drives now (`ServeState::drivers`): the sessions whose
/// goal has a driver thread, the best of N groups being watched, and
/// whether the loop timer runs, so a route and the boot never start a
/// second one.
#[derive(Default)]
pub struct Drivers {
    goals: Mutex<HashSet<String>>,
    pub(crate) groups: Mutex<HashSet<String>>,
    pub(crate) loops: AtomicBool,
    /// The sessions holding an active loop, so the loop timer reads only
    /// their flags.
    pub(crate) looping: Mutex<HashSet<String>>,
}

/// Who set a goal or a loop, as `flags.json` keeps it: `null` for the
/// desktop, `{phone}` for a phone. Each round runs as that principal
/// (`principal_of`), so a steer phone's rounds run under `default` as its
/// own turns do (`remote::phone_mode`), never under the settings'
/// `defaultMode`. The scope is never kept: it is read when each round
/// starts.
pub(crate) fn by_of(principal: &Principal) -> Value {
    match principal {
        Principal::Loopback => Value::Null,
        Principal::Phone { id, .. } => json!({"phone": id}),
    }
}

/// Why a goal or a loop a phone set ended once that phone went.
pub(crate) const REVOKED: &str = "its phone was revoked";

/// The principal a round runs as, from `by_of`'s value: a phone with the
/// scope it holds now (`Remote::live_scope`), `None` once it is no longer
/// paired (revoked, or unused past the 30 day limit).
pub(crate) fn principal_of(state: &ServeState, by: &Value) -> Option<Principal> {
    let Some(id) = by["phone"].as_str() else {
        return Some(Principal::Loopback);
    };
    let scope = state.remote.live_scope(id)?;
    Some(Principal::Phone {
        id: id.to_string(),
        scope,
    })
}

/// The goal a post asks for, checked; the error is the 400's sentence.
fn parse_goal(body: &[u8]) -> Result<Value, String> {
    let body: Value = serde_json::from_slice(body).map_err(|_| "bad json".to_string())?;
    let Some(text) = body.get("text").and_then(Value::as_str).map(str::trim) else {
        return Err("text is required".into());
    };
    if text.is_empty() {
        return Err("text must not be blank".into());
    }
    if text.chars().count() > TEXT_MAX {
        return Err(format!("text may hold at most {TEXT_MAX} characters"));
    }
    let number = |key: &str, default: u64, range: std::ops::RangeInclusive<u64>| match body.get(key)
    {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().filter(|n| range.contains(n)).ok_or_else(|| {
            format!(
                "{key} must be a whole number from {} to {}",
                range.start(),
                range.end()
            )
        }),
    };
    let max_rounds = number("max_rounds", DEFAULT_MAX_ROUNDS, 1..=MAX_ROUNDS)?;
    let idle_limit_secs = number("idle_limit_secs", DEFAULT_IDLE_SECS, IDLE_SECS)?;
    Ok(json!({
        "text": text,
        "round": 0,
        "max_rounds": max_rounds,
        "idle_limit_secs": idle_limit_secs,
        "state": "active",
        "reason": null,
    }))
}

/// `set`'s error for a session deleted before the goal landed; the route
/// answers it 404, as every route does for a deleted id.
const GONE: &str = "the session was deleted";

/// `POST /sessions/{id}/goal`.
pub(crate) fn post_route(
    state: &Arc<ServeState>,
    id: &str,
    body: &[u8],
    principal: &Principal,
) -> SimpleResponse {
    match parse_goal(body) {
        Ok(goal) => match set(state, id, goal, by_of(principal)) {
            Ok(goal) => SimpleResponse::json(200, json!({"goal": goal})),
            Err(e) if e == GONE => SimpleResponse::json(404, json!({"error": "no such session"})),
            Err(e) => SimpleResponse::json(500, json!({"error": e})),
        },
        Err(e) => SimpleResponse::json(400, json!({"error": e})),
    }
}

/// Sets `goal` on session `id`, set by `by` (`by_of`), and starts its
/// driver; an idle session's first round starts at once, a busy one's turn
/// end is its first round's. The turn ends that came before are never
/// judged for it.
pub(crate) fn set(
    state: &Arc<ServeState>,
    id: &str,
    mut goal: Value,
    by: Value,
) -> Result<Value, String> {
    let dir = state.home.join("runs").join(id);
    let judged = last_done(&log::read(&dir).unwrap_or_default()).map_or(0, |d| d.seq);
    // Each goal is told apart from the one it replaced (`goal_run`'s `id`),
    // so a judgement of the old one never starts a round of the new.
    let run = crate::ids::new_run_id();
    // Written before the first round starts, so its end is never judged
    // against an older goal.
    // Under the writers' lock the boot retention sweep also takes around
    // its recheck and tombstone: a goal is written to a live session, or
    // the session is found deleted and nothing is written.
    let written = flags::update_live(
        &dir,
        || state.sessions.is_deleted(id),
        |f| {
            f.insert("goal".into(), goal.clone());
            f.insert("goal_judged".into(), json!(judged));
            f.insert("goal_run".into(), json!({"id": run, "by": by}));
        },
    )
    .map_err(|e| format!("could not write flags.json: {e}"))?;
    if written.is_none() {
        return Err(GONE.into());
    }
    let idle = !state.sessions.is_running(id) && state.sessions.parked(id).is_none();
    let text = goal["text"].as_str().unwrap_or_default().to_string();
    if idle {
        let _ = start_if_current(state, id, &run, text, 1);
        // The round's count, or a phone gone since it posted.
        if let Some(now) = flags::read(&dir).get("goal") {
            goal = now.clone();
        }
    }
    state.sessions.notify(id);
    watch(state, id);
    Ok(goal)
}

/// The id of the goal `flags` holds (`set`'s `goal_run`); empty for a goal
/// written before goals carried one.
fn run_of(flags: &serde_json::Map<String, Value>) -> String {
    flags
        .get("goal_run")
        .and_then(|r| r["id"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// Whether `flags` hold the goal `run` names, still active.
fn current(flags: &serde_json::Map<String, Value>, run: &str) -> bool {
    flags.get("goal").is_some_and(|g| g["state"] == "active") && run_of(flags) == run
}

/// Starts round `round` of the goal `run` names, only while that goal is
/// the session's and still active: the check, the start and the count run
/// under `flags`' one lock, so a delete or a new goal landing while the
/// evaluator answers is never followed by a round. `None` when the goal is
/// no longer current, or when the phone that set it is gone, which ends it
/// `stopped` (`REVOKED`).
fn start_if_current(
    state: &Arc<ServeState>,
    id: &str,
    run: &str,
    text: String,
    round: u64,
) -> Option<Result<String, (u16, Option<String>)>> {
    let dir = state.home.join("runs").join(id);
    let started = flags::update(&dir, |f| {
        if !current(f, run) {
            return None;
        }
        let by = f
            .get("goal_run")
            .map(|r| r["by"].clone())
            .unwrap_or_default();
        let Some(principal) = principal_of(state, &by) else {
            if let Some(g) = f.get_mut("goal") {
                g["state"] = json!("stopped");
                g["reason"] = json!(REVOKED);
            }
            return None;
        };
        let started = start_round(state, id, text, &principal);
        if started.is_ok()
            && let Some(g) = f.get_mut("goal")
        {
            g["round"] = json!(round);
        }
        Some(started)
    });
    state.sessions.notify(id);
    started.unwrap_or_else(|e| Some(Err((500, Some(format!("could not write flags.json: {e}"))))))
}

/// `DELETE /sessions/{id}/goal`: an active goal stops; one that ended
/// answers as it stands.
pub(crate) fn delete_route(state: &Arc<ServeState>, id: &str) -> SimpleResponse {
    let dir = state.home.join("runs").join(id);
    let Some(goal) = flags::read(&dir).get("goal").cloned() else {
        return SimpleResponse::json(404, json!({"error": "this session has no goal"}));
    };
    if goal["state"] != "active" {
        return SimpleResponse::json(200, json!({"goal": goal}));
    }
    match end(state, id, None, "stopped", Some("stopped by the user")) {
        Ok(goal) => SimpleResponse::json(200, json!({"goal": goal})),
        Err(e) => SimpleResponse::json(500, json!({"error": e})),
    }
}

/// Ends session `id`'s active goal in `to` with `reason`, and says so on
/// the row; a goal no longer active, or (`run` named) one that replaced
/// the goal `run` names, is left as it is.
fn end(
    state: &ServeState,
    id: &str,
    run: Option<&str>,
    to: &str,
    reason: Option<&str>,
) -> Result<Value, String> {
    let dir = state.home.join("runs").join(id);
    let goal = flags::update(&dir, |f| {
        let ours = run.is_none_or(|run| run_of(f) == run);
        let goal = f.get_mut("goal")?;
        if goal["state"] == "active" && ours {
            goal["state"] = json!(to);
            goal["reason"] = json!(reason);
        }
        Some(goal.clone())
    })
    .map_err(|e| format!("could not write flags.json: {e}"))?;
    state.sessions.notify(id);
    goal.ok_or_else(|| "this session has no goal".to_string())
}

/// Starts one goal round on session `id` as `principal`: a turn whose
/// `user` item is `text` with `goal: true`, through the path a client's
/// turn takes.
fn start_round(
    state: &Arc<ServeState>,
    id: &str,
    text: String,
    principal: &Principal,
) -> Result<String, (u16, Option<String>)> {
    crate::serve::start_turn_marked(
        state,
        id,
        text,
        Default::default(),
        Vec::new(),
        None,
        principal,
        json!({"goal": true}),
    )
}

/// The last `turn.done` of a log: its `seq` and its reason.
struct Done {
    seq: u64,
    reason: String,
}

fn last_done(items: &[Value]) -> Option<Done> {
    let item = items.iter().rev().find(|i| i["item"] == "turn.done")?;
    Some(Done {
        seq: item["seq"].as_u64().unwrap_or(0),
        reason: item["data"]["stop"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    })
}

/// The text of the log's last `assistant` item.
pub(crate) fn last_reply(items: &[Value]) -> String {
    let Some(item) = items.iter().rev().find(|i| i["item"] == "assistant") else {
        return String::new();
    };
    item["data"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect()
}

/// Starts session `id`'s goal driver, unless one runs: a thread that looks
/// at the session every `POLL` while its goal is active, judges each turn
/// end once the session is idle again, and ends the goal on the idle
/// limit. It stops once the goal ended or the session was deleted.
pub(crate) fn watch(state: &Arc<ServeState>, id: &str) {
    if !state.drivers.goals.lock().unwrap().insert(id.to_string()) {
        return;
    }
    let (state, id) = (state.clone(), id.to_string());
    std::thread::spawn(move || {
        drive(&state, &id);
        state.drivers.goals.lock().unwrap().remove(&id);
    });
}

/// `watch`'s thread body.
fn drive(state: &Arc<ServeState>, id: &str) {
    let dir = state.home.join("runs").join(id);
    // The log's length when last read, so an unchanged log is not read
    // again.
    let mut seen: Option<u64> = None;
    loop {
        std::thread::sleep(POLL);
        if state.sessions.is_deleted(id) {
            return;
        }
        let flags = flags::read(&dir);
        let Some(goal) = flags.get("goal").filter(|g| g["state"] == "active") else {
            return;
        };
        if state.sessions.is_running(id) {
            continue;
        }
        let meta = std::fs::metadata(dir.join(log::FILE_NAME)).ok();
        let len = meta.as_ref().map(|m| m.len());
        if state.sessions.parked(id).is_none() && len != seen {
            seen = len;
            let items = log::read(&dir).unwrap_or_default();
            let judged = flags
                .get("goal_judged")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(done) = last_done(&items).filter(|d| d.seq > judged) {
                judge(state, id, goal, &run_of(&flags), &done, &items);
                seen = None;
                continue;
            }
        }
        let quiet = meta
            .and_then(|m| m.modified().ok())
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .unwrap_or_default();
        let limit = goal["idle_limit_secs"]
            .as_u64()
            .unwrap_or(DEFAULT_IDLE_SECS);
        if quiet >= Duration::from_secs(limit) {
            let reason = format!("no activity for {limit} s");
            let _ = end(state, id, Some(&run_of(&flags)), "idle", Some(&reason));
            return;
        }
    }
}

/// One turn end of session `id` judged for `goal`: a failed, refused or
/// stopped turn ends the goal; any other asks the evaluator, logs its
/// priced `usage` item and either ends the goal `met` or starts the next
/// round, unless `max_rounds` is spent. `run` names the goal judged: what
/// it decides lands only while that goal is still the session's.
fn judge(state: &Arc<ServeState>, id: &str, goal: &Value, run: &str, done: &Done, items: &[Value]) {
    let dir = state.home.join("runs").join(id);
    // A goal that replaced this one keeps its own count.
    let _ = flags::update(&dir, |f| {
        if run_of(f) == run {
            f.insert("goal_judged".into(), json!(done.seq));
        }
    });
    let ended = match done.reason.as_str() {
        "error" | "crash" => Some(("failed", "the goal's round ended in an error")),
        "blocked" => Some(("failed", "a hook blocked the round's prompt")),
        "refusal" => Some(("refused", "the model refused")),
        "aborted" => Some(("stopped", "the session was stopped")),
        _ => None,
    };
    if let Some((to, reason)) = ended {
        let _ = end(state, id, Some(run), to, Some(reason));
        return;
    }
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default")
        .to_string();
    let candidates = omnix::conventions::auto::candidates(
        &state.router.lock().unwrap_or_else(|p| p.into_inner()),
        &state.prices,
        &capability,
    );
    let text = goal["text"].as_str().unwrap_or_default();
    let judged = omnix::run::judge_goal(&state.providers, &candidates, text, &last_reply(items));
    let (met, next, usage, candidate) = match judged {
        Ok(v) => v,
        Err(why) => {
            let reason = format!("the goal's evaluator did not answer: {why}");
            let _ = end(state, id, Some(run), "failed", Some(&reason));
            return;
        }
    };
    let round = goal["round"].as_u64().unwrap_or(0);
    let plan = omnix::prices::is_subscription_provider(&candidate.provider);
    let cost = if plan {
        None
    } else {
        omnix::prices::cost(&usage, state.prices.get(&candidate.model))
    };
    crate::turn::record(
        &dir,
        &state.sessions,
        id,
        "usage",
        json!({
            "input": usage.input,
            "output": usage.output,
            "cache_read": usage.cache_read,
            "cache_write": usage.cache_write,
            "reasoning": usage.reasoning,
            "cost_usd": cost,
            "billing": plan.then_some("plan"),
            "kind": "goal",
            "round": round,
            "model": candidate.model,
        }),
    );
    if met {
        let _ = end(state, id, Some(run), "met", None);
        return;
    }
    let max = goal["max_rounds"].as_u64().unwrap_or(DEFAULT_MAX_ROUNDS);
    if round >= max {
        let reason = format!("the goal was not met in {max} rounds");
        let _ = end(state, id, Some(run), "rounds", Some(&reason));
        return;
    }
    let next = if next.is_empty() {
        format!("Keep working toward the goal: {text}")
    } else {
        next
    };
    match start_if_current(state, id, run, next, round + 1) {
        Some(Ok(_)) => state.sessions.notify(id),
        // Stopped or replaced while the evaluator answered; or the user's
        // own turn started first, and its end is judged instead.
        None | Some(Err((409, _))) => {}
        Some(Err((_, why))) => {
            let reason = format!(
                "the next round could not start: {}",
                why.unwrap_or_else(|| "the session is gone".into())
            );
            let _ = end(state, id, Some(run), "failed", Some(&reason));
        }
    }
}

/// At a server's start: a driver for every session whose goal is still
/// active, a watcher for every best of N group with no result yet, each
/// read from its run folder's `flags.json`, and the loop timer.
pub(crate) fn boot(state: &Arc<ServeState>) {
    for id in state.sessions.list_ids() {
        let flags = flags::read(&state.home.join("runs").join(&id));
        if flags.get("goal").is_some_and(|g| g["state"] == "active") {
            watch(state, &id);
        }
        if flags.get("best_of").is_some_and(|b| b["done"] == false) {
            crate::worktrees::watch_group(state, &id);
        }
    }
    crate::loops::start(state);
}

/// A server state for these tests: scripted providers on the
/// `default` route (`stub`) and the `classify` route (`judge`), an empty
/// user home, and helpers to wait on a session.
#[cfg(test)]
pub(crate) mod rig {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use omnix::model::{Block, Message, Request, Response, Role, Stop};
    use omnix::providers::Provider;
    use omnix::router::{Candidate, Route, Router};
    use serde_json::Value;

    use crate::config::Config;
    use crate::serve::ServeState;
    use crate::session::Sessions;

    /// Answers each call with the next scripted reply, then `fallback`
    /// for ever; keeps every request it saw.
    pub struct Script {
        pub id: String,
        pub replies: Mutex<VecDeque<(String, Stop)>>,
        pub fallback: String,
        pub seen: Arc<Mutex<Vec<Request>>>,
        /// How long each call takes, after it is seen.
        pub delay: Duration,
    }

    impl Provider for Script {
        fn id(&self) -> &str {
            &self.id
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            self.seen.lock().unwrap().push(req.clone());
            std::thread::sleep(self.delay);
            let (text, stop) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((self.fallback.clone(), Stop::EndTurn));
            Ok(Response {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Block::Text { text }],
                },
                stop,
                usage: omnix::model::Usage {
                    input: 10,
                    output: 5,
                    ..Default::default()
                },
                raw: Value::Null,
                rate_limits: None,
            })
        }
    }

    pub fn script(id: &str, replies: &[&str], fallback: &str) -> Script {
        Script {
            id: id.into(),
            replies: Mutex::new(
                replies
                    .iter()
                    .map(|r| (r.to_string(), Stop::EndTurn))
                    .collect(),
            ),
            fallback: fallback.into(),
            seen: Arc::default(),
            delay: Duration::ZERO,
        }
    }

    /// Points the conventions layer at one empty user home for this test
    /// binary, so the developer's own hooks and rules never run here.
    pub fn isolate_user_home() {
        static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
        // SAFETY: set to one empty folder, never changed after.
        unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    }

    fn route(provider: &str, model: &str) -> Route {
        Route {
            candidates: vec![Candidate {
                provider: provider.into(),
                model: model.into(),
                effort: None,
            }],
            floor: None,
            budget_usd: 1.0,
        }
    }

    pub struct Rig {
        pub home: tempfile::TempDir,
        pub state: Arc<ServeState>,
    }

    impl Rig {
        /// `stub` answers the `default` route's turns, `judge` the
        /// `classify` route's judgements.
        pub fn new(stub: Script, judge: Script) -> Rig {
            isolate_user_home();
            let home = tempfile::tempdir().unwrap();
            let cfg = Config {
                routes: BTreeMap::from([
                    ("default".to_string(), route("stub", "m")),
                    ("classify".to_string(), route("judge", "j")),
                ]),
                ..Default::default()
            };
            let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
            providers.insert("stub".into(), Box::new(stub));
            providers.insert("judge".into(), Box::new(judge));
            let sessions = Sessions::new(home.path().to_path_buf());
            let state = Arc::new(ServeState {
                router: Arc::new(Mutex::new(Router::new(cfg.routes.clone(), 300))),
                cfg,
                providers: Arc::new(providers),
                prices: Arc::new(BTreeMap::new()),
                home: home.path().to_path_buf(),
                bridge_waiters: sessions.bridge_waiters(),
                sessions,
                server_cwd: home.path().to_path_buf(),
                terminals: crate::terminal::Terminals::new(),
                stop: tokio::sync::watch::Sender::new(false),
                remote: Arc::new(crate::remote::Remote::new(
                    home.path(),
                    crate::config::RemoteConfig::default(),
                )),
                drivers: Arc::default(),
                mod_frames: tokio::sync::broadcast::Sender::new(16),
            });
            Rig { home, state }
        }

        pub fn session(&self, cwd: &Path) -> String {
            self.state
                .sessions
                .create_session("default", cwd.to_str(), &[], None, "session", None, None)
                .unwrap()
        }

        pub fn dir(&self, id: &str) -> PathBuf {
            self.home.path().join("runs").join(id)
        }

        pub fn items(&self, id: &str) -> Vec<Value> {
            omnix::log::read(&self.dir(id)).unwrap_or_default()
        }

        pub fn idle(&self, id: &str) -> bool {
            !self.state.sessions.is_running(id) && self.state.sessions.parked(id).is_none()
        }

        pub fn flags(&self, id: &str) -> serde_json::Map<String, Value> {
            super::flags::read(&self.dir(id))
        }
    }

    /// Waits up to `within` for `done`, polling every 20 ms.
    pub fn wait_until(within: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// A committed repository with a local author, `a.txt` holding three
    /// lines, on branch `main`.
    pub fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Tester"],
            &["config", "user.email", "tester@example.com"],
            &["config", "core.autocrlf", "false"],
            &["add", "-A"],
            &["commit", "-qm", "first"],
        ] {
            git(dir.path(), args);
        }
        dir
    }

    /// Runs git in `dir`, panicking on a failure; its stdout trimmed.
    pub fn git(dir: &Path, args: &[&str]) -> String {
        let out = omnix::process::command("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::rig::{Rig, Script, script, wait_until};
    use super::*;
    use crate::remote::Scope;
    use omnix::model::Stop;

    /// How long a wait on a turn runs before the test fails as hung; every
    /// wait returns as soon as its state shows, so the bound only guards a
    /// hang and a loaded machine stays well inside it.
    const LONG: Duration = Duration::from_secs(120);

    fn goal_of(rig: &Rig, id: &str) -> Value {
        rig.flags(id).get("goal").cloned().unwrap_or_default()
    }

    fn ended(rig: &Rig, id: &str) -> bool {
        let g = goal_of(rig, id);
        g.is_object() && g["state"] != "active" && rig.idle(id)
    }

    fn goal_users(rig: &Rig, id: &str) -> Vec<String> {
        rig.items(id)
            .into_iter()
            .filter(|i| i["item"] == "user" && i["data"]["goal"] == true)
            .map(|i| i["data"]["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn post(rig: &Rig, id: &str, body: Value) -> (u16, Value) {
        let resp = post_route(
            &rig.state,
            id,
            body.to_string().as_bytes(),
            &Principal::Loopback,
        );
        (resp.status, serde_json::from_slice(&resp.body).unwrap())
    }

    /// An idle session's goal starts its first round at once; the
    /// evaluator's `next` starts the second, marked `goal: true`; `met`
    /// ends it, each judgement logged as a `usage` item of kind `goal`.
    #[test]
    fn a_goal_not_met_runs_the_evaluators_next_round_until_it_is_met() {
        let judge = script(
            "judge",
            &[
                r#"{"met": false, "next": "add the missing test"}"#,
                r#"{"met": true, "next": ""}"#,
            ],
            "{}",
        );
        let seen = judge.seen.clone();
        let rig = Rig::new(script("stub", &[], "working on it"), judge);
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        let (status, body) = post(&rig, &id, json!({"text": "make the tests pass"}));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["goal"]["round"], 1);
        assert!(
            wait_until(LONG, || ended(&rig, &id)),
            "{}",
            goal_of(&rig, &id)
        );
        let goal = goal_of(&rig, &id);
        assert_eq!(goal["state"], "met");
        assert_eq!(goal["round"], 2);
        assert_eq!(
            goal_users(&rig, &id),
            ["make the tests pass", "add the missing test"]
        );
        let usage: Vec<Value> = rig
            .items(&id)
            .into_iter()
            .filter(|i| i["item"] == "usage" && i["data"]["kind"] == "goal")
            .collect();
        assert_eq!(usage.len(), 2);
        let asked = seen.lock().unwrap()[0].messages[0].content[0].clone();
        let omnix::model::Block::Text { text } = asked else {
            panic!("a text block")
        };
        let data: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(data["goal"], "make the tests pass");
        assert_eq!(data["last_reply"], "working on it");
        assert_eq!(rig.state.sessions.row(&id).unwrap()["goal"]["state"], "met");
    }

    /// The mode of session `id`'s next turn, read while it runs.
    fn mode_while_running(rig: &Rig, id: &str) -> Option<String> {
        assert!(wait_until(LONG, || rig.state.sessions.is_running(id)));
        std::thread::sleep(Duration::from_millis(100));
        rig.state.sessions.turn_pin(id).mode
    }

    /// A steer phone's goal and loop run every round as
    /// that phone, under `default`, never under the settings' `acceptEdits`
    /// the desktop's rounds take.
    #[test]
    fn a_phones_goal_and_loop_run_each_round_as_that_phone() {
        let stub = Script {
            delay: Duration::from_millis(500),
            ..script("stub", &[], "x")
        };
        let rig = Rig::new(stub, script("judge", &[], r#"{"met": true, "next": ""}"#));
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude/settings.json"),
            r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
        )
        .unwrap();
        let steer = Principal::Phone {
            id: "p1".into(),
            scope: Scope::DEFAULT,
        };
        rig.state.remote.pair_for_test("p1", Scope::DEFAULT, now());
        let desk = rig.session(cwd.path());
        assert_eq!(post(&rig, &desk, json!({"text": "g"})).0, 200);
        assert_eq!(mode_while_running(&rig, &desk), None);
        let phone = rig.session(cwd.path());
        let resp = post_route(&rig.state, &phone, br#"{"text": "g"}"#, &steer);
        assert_eq!(resp.status, 200);
        assert_eq!(mode_while_running(&rig, &phone).as_deref(), Some("default"));
        let looped = rig.session(cwd.path());
        let body = br#"{"interval_secs": 60, "prompt": "check"}"#;
        assert_eq!(
            crate::loops::post_route(&rig.state, &looped, body, &steer).status,
            200
        );
        flags::update(&rig.dir(&looped), |f| {
            for l in f.get_mut("loops").and_then(Value::as_array_mut).unwrap() {
                l["next_at"] = json!(0);
            }
        })
        .unwrap();
        crate::loops::start(&rig.state);
        assert_eq!(
            mode_while_running(&rig, &looped).as_deref(),
            Some("default")
        );
    }

    fn now() -> u64 {
        crate::worktrees::now_secs()
    }

    /// A tempdir whose settings make `acceptEdits` the default mode.
    fn accept_edits() -> tempfile::TempDir {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude/settings.json"),
            r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
        )
        .unwrap();
        cwd
    }

    /// A goal a phone set ends `stopped` once that phone is
    /// revoked, no round after; a loop it set ends.
    #[test]
    fn a_revoked_phones_goal_and_loop_end() {
        let stub = Script {
            delay: Duration::from_millis(400),
            ..script("stub", &[], "x")
        };
        let rig = Rig::new(
            stub,
            script("judge", &[], r#"{"met": false, "next": "more"}"#),
        );
        let cwd = tempfile::tempdir().unwrap();
        rig.state.remote.pair_for_test("p1", Scope::DEFAULT, now());
        let phone = Principal::Phone {
            id: "p1".into(),
            scope: Scope::DEFAULT,
        };
        let id = rig.session(cwd.path());
        assert_eq!(
            post_route(&rig.state, &id, br#"{"text": "g"}"#, &phone).status,
            200
        );
        let looped = rig.session(cwd.path());
        let body = br#"{"interval_secs": 60, "prompt": "check"}"#;
        assert_eq!(
            crate::loops::post_route(&rig.state, &looped, body, &phone).status,
            200
        );
        rig.state.remote.revoke_for_test("p1");
        assert!(
            wait_until(LONG, || ended(&rig, &id)),
            "{}",
            goal_of(&rig, &id)
        );
        let goal = goal_of(&rig, &id);
        assert_eq!(
            (goal["state"].as_str(), goal["reason"].as_str()),
            (Some("stopped"), Some(REVOKED))
        );
        assert_eq!(goal_users(&rig, &id).len(), 1);
        flags::update(&rig.dir(&looped), |f| {
            for l in f.get_mut("loops").and_then(Value::as_array_mut).unwrap() {
                l["next_at"] = json!(0);
            }
        })
        .unwrap();
        crate::loops::start(&rig.state);
        let loop_state = |rig: &Rig| rig.flags(&looped)["loops"][0].clone();
        assert!(wait_until(LONG, || loop_state(&rig)["state"] == "ended"));
        assert_eq!(loop_state(&rig)["reason"], REVOKED);
        assert!(rig.items(&looped).iter().all(|i| i["item"] != "user"));
    }

    /// A round runs under the scope its phone holds now,
    /// never the one it held when it set the goal: an approve phone's first
    /// round takes the settings' `acceptEdits`, and once its scope drops
    /// to steer the next round runs under `default`.
    #[test]
    fn a_downgraded_phones_next_round_runs_under_its_new_scope() {
        let stub = Script {
            delay: Duration::from_millis(500),
            ..script("stub", &[], "x")
        };
        let judge = script(
            "judge",
            &[r#"{"met": false, "next": "more"}"#],
            r#"{"met": true, "next": ""}"#,
        );
        let rig = Rig::new(stub, judge);
        let cwd = accept_edits();
        let approve = crate::remote::Scope {
            approve: true,
            ..Scope::DEFAULT
        };
        rig.state.remote.pair_for_test("p1", approve, now());
        let phone = Principal::Phone {
            id: "p1".into(),
            scope: approve,
        };
        let id = rig.session(cwd.path());
        assert_eq!(
            post_route(&rig.state, &id, br#"{"text": "g"}"#, &phone).status,
            200
        );
        assert_eq!(mode_while_running(&rig, &id), None);
        rig.state.remote.pair_for_test("p1", Scope::DEFAULT, now());
        assert!(wait_until(LONG, || goal_users(&rig, &id).len() == 2));
        assert_eq!(mode_while_running(&rig, &id).as_deref(), Some("default"));
    }

    /// A phone unused past the 30 day limit counts as
    /// revoked though it never connected to be dropped.
    #[test]
    fn a_phone_unused_for_30_days_ends_its_goal() {
        let rig = Rig::new(
            script("stub", &[], "x"),
            script("judge", &[], r#"{"met": false, "next": "more"}"#),
        );
        let cwd = tempfile::tempdir().unwrap();
        let old = now() - crate::remote::IDLE_LIMIT_SECS - 60;
        rig.state.remote.pair_for_test("p1", Scope::DEFAULT, old);
        let phone = Principal::Phone {
            id: "p1".into(),
            scope: Scope::DEFAULT,
        };
        let id = rig.session(cwd.path());
        let resp = post_route(&rig.state, &id, br#"{"text": "g"}"#, &phone);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["goal"]["state"], "stopped");
        assert_eq!(body["goal"]["reason"], REVOKED);
        assert!(goal_users(&rig, &id).is_empty());
    }

    /// A goal replaced while the old one's evaluator
    /// answers takes no round and no judgement of the old one: the new
    /// goal's own first round follows the turn end the old one judged.
    #[test]
    fn a_goal_replaced_while_its_evaluator_answers_takes_none_of_its_judgement() {
        let judge = Script {
            delay: Duration::from_millis(1500),
            ..script(
                "judge",
                &[r#"{"met": false, "next": "OLD NEXT"}"#],
                r#"{"met": true, "next": ""}"#,
            )
        };
        let seen = judge.seen.clone();
        let rig = Rig::new(script("stub", &[], "x"), judge);
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        post(&rig, &id, json!({"text": "old"}));
        assert!(wait_until(LONG, || !seen.lock().unwrap().is_empty()));
        assert_eq!(post(&rig, &id, json!({"text": "new"})).0, 200);
        assert!(
            wait_until(LONG, || ended(&rig, &id)),
            "{}",
            goal_of(&rig, &id)
        );
        assert_eq!(goal_of(&rig, &id)["text"], "new");
        assert_eq!(goal_of(&rig, &id)["state"], "met");
        assert_eq!(goal_users(&rig, &id), ["old", "new"]);
    }

    /// A goal stopped while its evaluator answers starts no
    /// further round once the answer lands.
    #[test]
    fn a_goal_stopped_while_its_evaluator_answers_starts_no_round() {
        let judge = Script {
            delay: Duration::from_millis(1500),
            ..script("judge", &[], r#"{"met": false, "next": "more"}"#)
        };
        let seen = judge.seen.clone();
        let rig = Rig::new(script("stub", &[], "x"), judge);
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        post(&rig, &id, json!({"text": "g"}));
        assert!(wait_until(LONG, || !seen.lock().unwrap().is_empty()));
        assert_eq!(delete_route(&rig.state, &id).status, 200);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(goal_users(&rig, &id).len(), 1);
        assert_eq!(goal_of(&rig, &id)["state"], "stopped");
        assert!(rig.idle(&id));
    }

    /// A Stop hook keeps blocking a goal round past
    /// the three block cap, which still ends a plain turn.
    #[test]
    fn a_stop_hook_blocks_a_goal_round_past_the_cap_that_ends_a_plain_turn() {
        let blocks = omnix::run::MAX_STOP_BLOCKS as usize + 2;
        let rig = Rig::new(
            script("stub", &[], "x"),
            script("judge", &[], r#"{"met": true, "next": ""}"#),
        );
        let hooked = || {
            let cwd = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
            let command = format!(
                "cat >/dev/null; f=\"$CLAUDE_PROJECT_DIR/.claude/n\"; n=$(cat \"$f\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"$f\"; if [ $n -le {blocks} ]; then echo '{{\"decision\":\"block\",\"reason\":\"KEEP-GOING\"}}'; fi"
            );
            let settings =
                json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": command}]}]}});
            std::fs::write(
                cwd.path().join(".claude/settings.json"),
                settings.to_string(),
            )
            .unwrap();
            let id = rig.session(cwd.path());
            (cwd, id)
        };
        let reminders = |id: &str| {
            rig.items(id)
                .iter()
                .filter(|i| {
                    i["item"] == "reminder"
                        && i["data"]["text"]
                            .as_str()
                            .is_some_and(|t| t.ends_with("KEEP-GOING"))
                })
                .count()
        };
        let (_goal_cwd, goal) = hooked();
        post(&rig, &goal, json!({"text": "g"}));
        assert!(
            wait_until(LONG, || ended(&rig, &goal)),
            "{}",
            goal_of(&rig, &goal)
        );
        assert_eq!(reminders(&goal), blocks);
        // The same session's next plain turn keeps the cap.
        std::fs::remove_file(_goal_cwd.path().join(".claude/n")).unwrap();
        let before = reminders(&goal);
        crate::serve::start_turn_marked(
            &rig.state,
            &goal,
            "plain".into(),
            Default::default(),
            Vec::new(),
            None,
            &Principal::Loopback,
            Value::Null,
        )
        .unwrap();
        assert!(wait_until(LONG, || rig
            .items(&goal)
            .iter()
            .filter(|i| i["item"] == "turn.done")
            .count()
            == 2
            && rig.idle(&goal)));
        assert_eq!(
            reminders(&goal) - before,
            omnix::run::MAX_STOP_BLOCKS as usize
        );
        let (_plain_cwd, plain) = hooked();
        crate::serve::start_turn_marked(
            &rig.state,
            &plain,
            "go".into(),
            Default::default(),
            Vec::new(),
            None,
            &Principal::Loopback,
            Value::Null,
        )
        .unwrap();
        assert!(wait_until(LONG, || rig
            .items(&plain)
            .iter()
            .any(|i| i["item"] == "turn.done")));
        assert_eq!(reminders(&plain), omnix::run::MAX_STOP_BLOCKS as usize);
    }

    /// A goal round is a turn of its own, so the Stop hook's three
    /// block cap never bounds the goal; `max_rounds` does.
    #[test]
    fn a_goal_runs_past_the_stop_hook_cap_and_ends_at_max_rounds() {
        let rounds = omnix::run::MAX_STOP_BLOCKS as u64 + 2;
        let rig = Rig::new(
            script("stub", &[], "still going"),
            script("judge", &[], r#"{"met": false, "next": "go on"}"#),
        );
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        post(&rig, &id, json!({"text": "finish", "max_rounds": rounds}));
        assert!(
            wait_until(LONG, || ended(&rig, &id)),
            "{}",
            goal_of(&rig, &id)
        );
        let goal = goal_of(&rig, &id);
        assert_eq!(goal["state"], "rounds");
        assert_eq!(goal["round"], rounds);
        assert_eq!(
            goal["reason"],
            format!("the goal was not met in {rounds} rounds")
        );
        assert_eq!(goal_users(&rig, &id).len() as u64, rounds);
    }

    /// A refused round ends the goal `refused`; an evaluator answering out
    /// of its schema ends it `failed`, saying so.
    #[test]
    fn a_refusal_or_an_evaluator_that_cannot_answer_ends_the_goal() {
        let refusing = Script {
            replies: std::sync::Mutex::new(
                [("no".to_string(), Stop::Other("refusal".into()))].into(),
            ),
            ..script("stub", &[], "x")
        };
        let rig = Rig::new(refusing, script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        post(&rig, &id, json!({"text": "do it"}));
        assert!(wait_until(LONG, || ended(&rig, &id)));
        assert_eq!(goal_of(&rig, &id)["state"], "refused");

        let rig = Rig::new(script("stub", &[], "x"), script("judge", &[], "not json"));
        let id = rig.session(cwd.path());
        post(&rig, &id, json!({"text": "do it"}));
        assert!(wait_until(LONG, || ended(&rig, &id)));
        let goal = goal_of(&rig, &id);
        assert_eq!(goal["state"], "failed");
        assert_eq!(
            goal["reason"],
            "the goal's evaluator did not answer: j's answer was not {met, next}"
        );
    }

    /// A goal set while a turn runs takes that turn's end as its first
    /// round's; `DELETE` stops it, and no round follows the turn's end.
    #[test]
    fn deleting_a_goal_stops_it_before_the_running_turn_ends() {
        let rig = Rig::new(
            script("stub", &[], "x"),
            script("judge", &[], r#"{"met": false, "next": "more"}"#),
        );
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        assert!(rig.state.sessions.try_start_turn(&id));
        let (_, body) = post(&rig, &id, json!({"text": "goal"}));
        assert_eq!(body["goal"]["round"], 0);
        let resp = delete_route(&rig.state, &id);
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["goal"]["state"], "stopped");
        assert_eq!(body["goal"]["reason"], "stopped by the user");
        crate::turn::record(
            &rig.dir(&id),
            &rig.state.sessions,
            &id,
            "turn.done",
            json!({"stop": {"type": "end_turn"}, "ts": "1"}),
        );
        rig.state.sessions.finish_turn(&id);
        std::thread::sleep(Duration::from_millis(600));
        assert!(goal_users(&rig, &id).is_empty());
        assert_eq!(goal_of(&rig, &id)["state"], "stopped");
    }

    /// A session left waiting on a decision past the idle limit
    /// ends its goal `idle`; the parked turn itself stays parked.
    #[test]
    fn a_park_left_unanswered_past_the_idle_limit_ends_the_goal() {
        let rig = Rig::new(script("stub", &[], "x"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        assert!(rig.state.sessions.try_start_turn(&id));
        assert!(rig.state.sessions.park(&id, "call-1"));
        let goal = json!({"text": "g", "round": 0, "max_rounds": 5, "idle_limit_secs": 1,
            "state": "active", "reason": null});
        set(&rig.state, &id, goal, Value::Null).unwrap();
        assert!(wait_until(LONG, || goal_of(&rig, &id)["state"] == "idle"));
        assert_eq!(goal_of(&rig, &id)["reason"], "no activity for 1 s");
        assert!(rig.state.sessions.parked(&id).is_some());
    }

    /// The route's 400s name the field; a delete with no goal is a 404.
    #[test]
    fn the_goal_route_refuses_a_bad_field_by_name() {
        let rig = Rig::new(script("stub", &[], "x"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        for (body, says) in [
            (json!({}), "text is required"),
            (json!({"text": "  "}), "text must not be blank"),
            (
                json!({"text": "g", "max_rounds": 0}),
                "max_rounds must be a whole number from 1 to 100",
            ),
            (
                json!({"text": "g", "idle_limit_secs": 5}),
                "idle_limit_secs must be a whole number from 60 to 86400",
            ),
        ] {
            let (status, answer) = post(&rig, &id, body);
            assert_eq!((status, answer["error"].as_str().unwrap()), (400, says));
        }
        let resp = delete_route(&rig.state, &id);
        assert_eq!(resp.status, 404);
        assert!(rig.items(&id).iter().all(|i| i["item"] != "user"));
    }

    /// A server that starts with an active goal whose last turn end was
    /// never judged judges it then.
    #[test]
    fn a_restarted_server_judges_the_turn_end_its_goal_missed() {
        let rig = Rig::new(
            script("stub", &[], "x"),
            script("judge", &[], r#"{"met": true, "next": ""}"#),
        );
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        let dir = rig.dir(&id);
        for (kind, data) in [
            ("user", json!({"text": "g", "goal": true})),
            (
                "assistant",
                json!({"role": "assistant", "content": [{"type": "text", "text": "done"}]}),
            ),
            (
                "turn.done",
                json!({"stop": {"type": "end_turn"}, "ts": "1"}),
            ),
        ] {
            log::append_item(&dir, kind, data).unwrap();
        }
        flags::update(&dir, |f| {
            f.insert(
                "goal".into(),
                json!({"text": "g", "round": 1, "max_rounds": 5, "idle_limit_secs": 900,
                    "state": "active", "reason": null}),
            );
            f.insert("goal_judged".into(), json!(0));
        })
        .unwrap();
        boot(&rig.state);
        assert!(wait_until(LONG, || goal_of(&rig, &id)["state"] == "met"));
    }

    /// `flags.json` keeps every key another feature wrote, and a file that
    /// does not parse is never overwritten.
    #[test]
    fn flags_keep_other_keys_and_never_overwrite_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(flags::FILE), r#"{"pinned": true}"#).unwrap();
        flags::update(dir.path(), |f| {
            f.insert("goal".into(), json!(1));
        })
        .unwrap();
        let f = flags::read(dir.path());
        assert_eq!(f["pinned"], true);
        assert_eq!(f["goal"], 1);
        std::fs::write(dir.path().join(flags::FILE), "{not json").unwrap();
        assert!(flags::update(dir.path(), |f| f.clear()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(flags::FILE)).unwrap(),
            "{not json"
        );
    }
}

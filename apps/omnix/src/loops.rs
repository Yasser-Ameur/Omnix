//! A session's loops (`docs/omnix.md` 4.19):
//! `POST /sessions/{id}/loops` runs a prompt as a turn on an interval while
//! the session is idle, Claude Code's and Cursor's `/loop` adapted (a
//! prompt bound to one session that fires between its turns, never over
//! one); the code is Omnix's own. Loops live in the run folder's
//! `flags.json` (`goals::flags`) and resume after a restart. One timer per
//! server looks at every session holding an active loop once a second.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use omnix::log;
use serde_json::{Map, Value, json};

use crate::goals::flags;
use crate::serve::{ServeState, SimpleResponse};

/// The interval bounds, in seconds.
pub const INTERVAL: std::ops::RangeInclusive<u64> = 60..=3600;

/// `until.idle_rounds` bounds.
pub const IDLE_ROUNDS: std::ops::RangeInclusive<u64> = 1..=100;

/// The most active loops one session holds; a new loop drops the ended
/// ones from the list.
pub const MAX_LOOPS: usize = 8;

/// The longest prompt taken.
pub const PROMPT_MAX: usize = 4000;

/// How often the timer looks.
const TICK: Duration = Duration::from_secs(1);

/// The tools whose calls leave a run idle: the own loop's readers and the
/// claude CLI's.
const CLI_READERS: [&str; 3] = ["Read", "Glob", "Grep"];

use crate::worktrees::now_secs;

/// The loop a post asks for, checked; the error is the 400's sentence.
fn parse_loop(body: &[u8]) -> Result<Value, String> {
    let body: Value = serde_json::from_slice(body).map_err(|_| "bad json".to_string())?;
    let interval = body
        .get("interval_secs")
        .and_then(Value::as_u64)
        .filter(|n| INTERVAL.contains(n))
        .ok_or_else(|| {
            format!(
                "interval_secs must be a whole number from {} to {}",
                INTERVAL.start(),
                INTERVAL.end()
            )
        })?;
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or("prompt must be a string that is not blank")?;
    if prompt.chars().count() > PROMPT_MAX {
        return Err(format!("prompt may hold at most {PROMPT_MAX} characters"));
    }
    let until = match body.get("until") {
        None | Some(Value::Null) => Value::Null,
        Some(u) => {
            let rounds = u
                .get("idle_rounds")
                .and_then(Value::as_u64)
                .filter(|n| IDLE_ROUNDS.contains(n))
                .ok_or_else(|| {
                    format!(
                        "until.idle_rounds must be a whole number from {} to {}",
                        IDLE_ROUNDS.start(),
                        IDLE_ROUNDS.end()
                    )
                })?;
            json!({"idle_rounds": rounds})
        }
    };
    let now = now_secs();
    Ok(json!({
        "id": crate::ids::new_run_id(),
        "interval_secs": interval,
        "prompt": prompt,
        "until": until,
        "runs": 0,
        "idle_runs": 0,
        "next_at": now + interval,
        "created_at": now,
        "state": "active",
        "reason": null,
    }))
}

/// A loop as the routes show it, the timer's own bookkeeping and who set
/// it left out.
fn shown(l: &Value) -> Value {
    let mut l = l.clone();
    if let Some(o) = l.as_object_mut() {
        o.remove("counted_seq");
        o.remove("by");
    }
    l
}

fn loops_of(f: &Map<String, Value>) -> Vec<Value> {
    f.get("loops")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// `POST /sessions/{id}/loops`; each run of the loop runs as `principal`
/// (`goals::principal_of`).
pub(crate) fn post_route(
    state: &Arc<ServeState>,
    id: &str,
    body: &[u8],
    principal: &crate::remote::Principal,
) -> SimpleResponse {
    let mut made = match parse_loop(body) {
        Ok(l) => l,
        Err(e) => return SimpleResponse::json(400, json!({"error": e})),
    };
    made["by"] = crate::goals::by_of(principal);
    let dir = state.home.join("runs").join(id);
    // Checked under the writers' lock the retention sweep also takes, and
    // nothing is written for a deleted session.
    let added = flags::update_live(
        &dir,
        || state.sessions.is_deleted(id),
        |f| {
            let mut list = loops_of(f);
            list.retain(|l| l["state"] == "active");
            if list.len() >= MAX_LOOPS {
                return false;
            }
            list.push(made.clone());
            f.insert("loops".into(), Value::Array(list));
            true
        },
    );
    match added {
        Ok(None) => SimpleResponse::json(404, json!({"error": "no such session"})),
        Ok(Some(true)) => {
            track(state, id);
            state.sessions.notify(id);
            SimpleResponse::json(200, json!({"loop": shown(&made)}))
        }
        Ok(Some(false)) => SimpleResponse::json(
            409,
            json!({"error": format!("this session already holds {MAX_LOOPS} loops; delete one first")}),
        ),
        Err(e) => SimpleResponse::json(
            500,
            json!({"error": format!("could not write flags.json: {e}")}),
        ),
    }
}

/// `GET /sessions/{id}/loops`.
pub(crate) fn list_route(state: &Arc<ServeState>, id: &str) -> SimpleResponse {
    let f = flags::read(&state.home.join("runs").join(id));
    let loops: Vec<Value> = loops_of(&f).iter().map(shown).collect();
    SimpleResponse::json(200, json!({"loops": loops}))
}

/// `DELETE /sessions/{id}/loops/{loop}`.
pub(crate) fn delete_route(state: &Arc<ServeState>, id: &str, loop_id: &str) -> SimpleResponse {
    let dir = state.home.join("runs").join(id);
    let removed = flags::update(&dir, |f| {
        let mut list = loops_of(f);
        let before = list.len();
        list.retain(|l| l["id"] != loop_id);
        let gone = list.len() != before;
        f.insert("loops".into(), Value::Array(list));
        gone
    });
    match removed {
        Ok(true) => {
            state.sessions.notify(id);
            SimpleResponse::json(200, json!({"deleted": loop_id}))
        }
        Ok(false) => SimpleResponse::json(
            404,
            json!({"error": format!("no loop {loop_id} on this session")}),
        ),
        Err(e) => SimpleResponse::json(
            500,
            json!({"error": format!("could not write flags.json: {e}")}),
        ),
    }
}

/// Puts session `id` on the timer's list and starts the timer.
fn track(state: &Arc<ServeState>, id: &str) {
    state.drivers.looping.lock().unwrap().insert(id.to_string());
    start(state);
}

/// Starts this server's loop timer, unless it runs, after putting on its
/// list every session whose `flags.json` holds an active loop.
pub(crate) fn start(state: &Arc<ServeState>) {
    if state.drivers.loops.swap(true, Ordering::SeqCst) {
        return;
    }
    for id in state.sessions.list_ids() {
        let f = flags::read(&state.home.join("runs").join(&id));
        if loops_of(&f).iter().any(|l| l["state"] == "active") {
            state.drivers.looping.lock().unwrap().insert(id);
        }
    }
    let state = state.clone();
    std::thread::spawn(move || {
        while !*state.stop.borrow() {
            std::thread::sleep(TICK);
            tick(&state);
        }
    });
}

/// One look at every tracked session of this server.
fn tick(state: &Arc<ServeState>) {
    let ids: Vec<String> = state
        .drivers
        .looping
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect();
    for id in ids {
        if !run_due(state, &id) {
            state.drivers.looping.lock().unwrap().remove(&id);
        }
    }
    // Every session holding a monitor, its lines
    // waiting on an idle session.
    let waiting = omnix::tools::monitor::waiting();
    for id in omnix::tools::monitor::sessions() {
        monitor_due(state, &id, waiting.contains(&id));
    }
}

/// Starts a turn on session `id` while it is idle, as a loop's run and a
/// monitor's batch both start one; its `user` item carries `marks`, and
/// `mode` is its turn mode (`None` for the session's own). None when it
/// runs a turn, waits on a decision or is gone, or the start was refused.
pub(crate) fn start_idle(
    state: &Arc<ServeState>,
    id: &str,
    text: String,
    principal: &crate::remote::Principal,
    marks: Value,
    mode: Option<String>,
) -> Option<String> {
    if state.sessions.is_deleted(id)
        || state.sessions.is_running(id)
        || state.sessions.parked(id).is_some()
    {
        return None;
    }
    let opts = omnix::plugin::TurnOptions {
        mode,
        ..Default::default()
    };
    crate::serve::start_turn_marked(state, id, text, opts, Vec::new(), None, principal, marks).ok()
}

/// How far a mode lets a call run without asking, for the wake's cap:
/// `plan` least, `bypassPermissions` most.
fn reach(mode: &str) -> u8 {
    match mode {
        "plan" => 0,
        "dontAsk" => 1,
        "acceptEdits" => 3,
        "auto" => 4,
        "bypassPermissions" => 5,
        _ => 2,
    }
}

/// The trailing turns started for monitor lines (`user` items marked
/// `monitor`), a hook's, a goal's, a loop's, a plugin's (`plugin`) or a
/// mod's (`origin`) turn neither counted nor ending the run, a person's
/// (or a parent's) ending it.
fn monitor_wakes_in_a_row(items: &[Value]) -> usize {
    items
        .iter()
        .rev()
        .filter(|i| i["item"] == "user")
        .filter(|u| {
            let d = &u["data"];
            let other = ["system", "goal", "loop"].iter().any(|k| d[*k] == true)
                || d["plugin"].is_string()
                || d["origin"].is_string();
            d["monitor"] == true || !other
        })
        .take_while(|u| u["data"]["monitor"] == true)
        .count()
}

/// One turn for session `id`'s waiting monitor lines once it is idle: the
/// turn's first step takes them as `monitor.event` items (`run.rs`). A
/// session of another server is left alone; a deleted or archived one's
/// monitors are killed, and a child agent is never woken (its monitors end
/// with its turn, in `turn::record` at the child's `turn.done`); the third
/// wake in a row says it is the last, and after it the lines wait for a
/// person's turn. The wake runs under the most cautious of the modes its
/// monitors' turns ran under and the session's own, never above the
/// session's own.
fn monitor_due(state: &Arc<ServeState>, id: &str, waiting: bool) {
    use omnix::tools::monitor;
    let dir = state.home.join("runs").join(id);
    if !dir.join(log::FILE_NAME).is_file() {
        return;
    }
    let child = log::read_session(&dir)
        .ok()
        .flatten()
        .is_some_and(|s| s["kind"] == "agent");
    if state.sessions.is_deleted(id) || state.sessions.flags(id).archived {
        monitor::forget(id);
        return;
    }
    if child || !waiting || state.sessions.is_running(id) {
        return;
    }
    // A log that cannot be read starts nothing this tick: every check below
    // reads it.
    let items = match log::read(&dir) {
        Ok(items) => items,
        Err(e) => {
            eprintln!("omnix: a monitor wake of {id} waits, its log could not be read: {e}");
            return;
        }
    };
    // A wake that ended before its first step took nothing; another would
    // end the same way, so the next turn the person starts takes the lines.
    if let Some(at) = items.iter().rposition(|i| i["item"] == "user")
        && items[at]["data"]["monitor"] == true
        && !items[at..].iter().any(|i| i["item"] == log::MONITOR_EVENT)
    {
        return;
    }
    let wakes = monitor_wakes_in_a_row(&items);
    if wakes >= monitor::MAX_WAKES_IN_A_ROW {
        return;
    }
    let (cwd, _) = crate::turn::session_settings(&items, &state.server_cwd);
    let home = crate::turn::user_home();
    // The row's mode: the last turn's own `mode`, when one was set.
    let row = items
        .iter()
        .rev()
        .find(|i| i["item"] == "route")
        .and_then(|r| r["data"]["mode"].as_str());
    let mode = monitor::wake_modes(id)
        .iter()
        .map(|m| m.as_deref())
        .chain([None, row])
        .map(|m| crate::turn::capped_mode(&cwd, &home, m))
        .min_by_key(|m| reach(m));
    let last = wakes + 1 == monitor::MAX_WAKES_IN_A_ROW;
    if last {
        monitor::note(id, monitor::WAKES_SPENT);
    }
    let started = start_idle(
        state,
        id,
        monitor::WAKE_TEXT.to_string(),
        &crate::remote::Principal::Loopback,
        json!({"system": true, "monitor": true}),
        mode,
    );
    match started {
        Some(_) => state.sessions.notify(id),
        None if last => monitor::unnote(id, monitor::WAKES_SPENT),
        None => {}
    }
}

/// Runs session `id`'s due loops while it is idle; false once it holds no
/// active loop (or is gone), so the timer drops it.
fn run_due(state: &Arc<ServeState>, id: &str) -> bool {
    if state.sessions.is_deleted(id) {
        return false;
    }
    let dir = state.home.join("runs").join(id);
    let f = flags::read(&dir);
    let loops = loops_of(&f);
    if !loops.iter().any(|l| l["state"] == "active") {
        return false;
    }
    let idle = !state.sessions.is_running(id) && state.sessions.parked(id).is_none();
    let now = now_secs();
    let due: Vec<Value> = loops
        .into_iter()
        .filter(|l| l["state"] == "active" && l["next_at"].as_u64().unwrap_or(0) <= now)
        .collect();
    if !idle || due.is_empty() {
        return true;
    }
    let items = log::read(&dir).unwrap_or_default();
    // One run at a time: the first due loop takes the idle session.
    let l = &due[0];
    let loop_id = l["id"].as_str().unwrap_or_default().to_string();
    let (idle_runs, counted) = count_idle(l, &items);
    // Run as whoever set it, with the scope it holds now; a phone gone
    // since ends the loop.
    let principal = crate::goals::principal_of(state, &l["by"]);
    let ended = match &principal {
        None => Some(crate::goals::REVOKED.to_string()),
        Some(_) => l["until"]["idle_rounds"]
            .as_u64()
            .filter(|n| idle_runs >= *n)
            .map(|n| format!("ended after {n} idle runs")),
    };
    let started = match (&ended, &principal) {
        (None, Some(principal)) => start_idle(
            state,
            id,
            l["prompt"].as_str().unwrap_or_default().to_string(),
            principal,
            json!({"loop": true, "loop_id": loop_id}),
            None,
        ),
        _ => None,
    };
    let _ = flags::update(&dir, |f| {
        let mut list = loops_of(f);
        for each in list.iter_mut().filter(|e| e["id"] == loop_id.as_str()) {
            each["idle_runs"] = json!(idle_runs);
            each["counted_seq"] = json!(counted);
            if let Some(reason) = &ended {
                each["state"] = json!("ended");
                each["reason"] = json!(reason);
            } else if started.is_some() {
                let interval = each["interval_secs"].as_u64().unwrap_or(*INTERVAL.start());
                each["runs"] = json!(each["runs"].as_u64().unwrap_or(0) + 1);
                each["next_at"] = json!(now + interval);
            }
        }
        f.insert("loops".into(), Value::Array(list));
    });
    state.sessions.notify(id);
    true
}

/// The loop's idle runs in a row, its last run counted once: the latest
/// `user` item carrying its `loop_id` (above the one already counted) is
/// idle when its turn made no tool call but a reader's. With the `seq` of
/// the run counted now.
fn count_idle(l: &Value, items: &[Value]) -> (u64, u64) {
    let idle_runs = l["idle_runs"].as_u64().unwrap_or(0);
    let counted = l["counted_seq"].as_u64().unwrap_or(0);
    let Some(at) = items.iter().rposition(|i| {
        i["item"] == "user"
            && i["data"]["loop_id"] == l["id"]
            && i["seq"].as_u64().unwrap_or(0) > counted
    }) else {
        return (idle_runs, counted);
    };
    let seq = items[at]["seq"].as_u64().unwrap_or(0);
    let turn = items[at + 1..]
        .iter()
        .take_while(|i| i["item"] != "turn.done")
        .filter(|i| i["item"] == "tool.call");
    let mut busy = false;
    for call in turn {
        let name = call["data"]["name"].as_str().unwrap_or_default();
        if !crate::turn::READERS.contains(&name) && !CLI_READERS.contains(&name) {
            busy = true;
        }
    }
    (if busy { 0 } else { idle_runs + 1 }, seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::rig::{Rig, script, wait_until};

    /// How long a wait on a turn runs before the test fails as hung; every
    /// wait returns as soon as its state shows, so the bound only guards a
    /// hang and a loaded machine stays well inside it.
    const LONG: Duration = Duration::from_secs(120);
    const LOOPBACK: crate::remote::Principal = crate::remote::Principal::Loopback;

    fn rig() -> Rig {
        Rig::new(
            script("stub", &[], "nothing new"),
            script("judge", &[], "{}"),
        )
    }

    /// A loop written straight into the flags with a one second interval
    /// (the route takes 60 at least), as a restarted server finds it.
    fn stored_loop(rig: &Rig, id: &str, idle_rounds: Option<u64>) -> String {
        let mut l = parse_loop(br#"{"interval_secs": 60, "prompt": "check the build"}"#).unwrap();
        l["interval_secs"] = json!(1);
        l["next_at"] = json!(0);
        if let Some(n) = idle_rounds {
            l["until"] = json!({"idle_rounds": n});
        }
        flags::update(&rig.dir(id), |f| {
            let mut list = loops_of(f);
            list.push(l.clone());
            f.insert("loops".into(), Value::Array(list));
        })
        .unwrap();
        l["id"].as_str().unwrap().to_string()
    }

    fn loop_runs(rig: &Rig, id: &str) -> Vec<Value> {
        rig.items(id)
            .into_iter()
            .filter(|i| i["item"] == "user" && i["data"]["loop"] == true)
            .collect()
    }

    fn listed(rig: &Rig, id: &str) -> Vec<Value> {
        let resp = list_route(&rig.state, id);
        serde_json::from_slice::<Value>(&resp.body).unwrap()["loops"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// A loop kept in `flags.json` runs after a restart, each run a
    /// turn whose `user` item carries `loop: true` and `loop_id`; the list
    /// counts its runs, and a delete stops it.
    #[test]
    fn a_loop_runs_its_prompt_on_the_interval_until_it_is_deleted() {
        let rig = rig();
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        let loop_id = stored_loop(&rig, &id, None);
        start(&rig.state);
        assert!(wait_until(LONG, || loop_runs(&rig, &id).len() >= 2 && rig.idle(&id)));
        let first = &loop_runs(&rig, &id)[0]["data"];
        assert_eq!(first["text"], "check the build");
        assert_eq!(first["loop_id"], loop_id);
        let l = listed(&rig, &id);
        assert_eq!(l.len(), 1);
        assert!(l[0]["runs"].as_u64().unwrap() >= 2);
        assert!(l[0].get("counted_seq").is_none());
        let resp = delete_route(&rig.state, &id, &loop_id);
        assert_eq!(resp.status, 200);
        let after = loop_runs(&rig, &id).len();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(loop_runs(&rig, &id).len(), after);
        assert!(listed(&rig, &id).is_empty());
        assert_eq!(delete_route(&rig.state, &id, &loop_id).status, 404);
    }

    /// A run that falls due while a turn runs starts once the
    /// session is idle, once, never piled up.
    #[test]
    fn a_due_run_waits_for_the_session_to_be_idle_and_runs_once() {
        let rig = rig();
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        assert!(rig.state.sessions.try_start_turn(&id));
        stored_loop(&rig, &id, None);
        start(&rig.state);
        std::thread::sleep(Duration::from_millis(3500));
        assert!(loop_runs(&rig, &id).is_empty());
        rig.state.sessions.finish_turn(&id);
        assert!(wait_until(LONG, || !loop_runs(&rig, &id).is_empty()));
        assert!(wait_until(LONG, || rig.idle(&id)));
        // Three seconds of intervals passed while busy; one run came of it.
        let at = loop_runs(&rig, &id)[0]["seq"].as_u64().unwrap();
        let later: Vec<Value> = loop_runs(&rig, &id)
            .into_iter()
            .filter(|r| r["seq"].as_u64().unwrap() > at)
            .collect();
        assert!(later.len() <= 1, "{later:?}");
    }

    /// `until.idle_rounds` ends the loop after that many runs in a
    /// row that called no tool but a reader's.
    #[test]
    fn until_idle_rounds_ends_the_loop_after_that_many_idle_runs() {
        let rig = rig();
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        stored_loop(&rig, &id, Some(2));
        start(&rig.state);
        assert!(wait_until(LONG, || listed(&rig, &id)[0]["state"] == "ended"));
        let l = &listed(&rig, &id)[0];
        assert_eq!(l["reason"], "ended after 2 idle runs");
        assert_eq!(l["runs"], 2);
        assert_eq!(loop_runs(&rig, &id).len(), 2);
    }

    /// A run that wrote is not idle and resets the count; a reader's call,
    /// the CLI's own included, leaves it idle.
    #[test]
    fn a_run_is_idle_only_when_it_called_no_tool_but_a_readers() {
        let l = json!({"id": "L", "idle_runs": 1});
        let run = |calls: &[&str]| {
            let mut items = vec![json!({"item": "user", "seq": 5, "data": {"loop_id": "L"}})];
            for name in calls {
                items.push(json!({"item": "tool.call", "data": {"name": name}}));
            }
            items.push(json!({"item": "turn.done", "data": {}}));
            count_idle(&l, &items)
        };
        assert_eq!(run(&["read_file", "Grep", "Glob"]), (2, 5));
        assert_eq!(run(&["read_file", "apply_patch"]), (0, 5));
        assert_eq!(run(&["Bash"]), (0, 5));
    }

    /// Monitor wakes in a row are
    /// counted past a hook's, a goal's or a loop's turn, and a person's
    /// turn ends the run; the mode cap reads plan as the most cautious.
    #[test]
    fn monitor_wakes_count_past_other_wakes_and_a_person_resets_them() {
        let user = |data: Value| json!({"item": "user", "data": data});
        let wake = || user(json!({"text": "w", "system": true, "monitor": true}));
        let items = vec![
            user(json!({"text": "person"})),
            wake(),
            user(json!({"text": "h", "system": true})),
            wake(),
            user(json!({"text": "g", "goal": true})),
            wake(),
        ];
        assert_eq!(monitor_wakes_in_a_row(&items), 3);
        let mut reset = items.clone();
        reset.push(user(json!({"text": "again"})));
        assert_eq!(monitor_wakes_in_a_row(&reset), 0);
        // A plugin's or a mod's turn between wakes is no
        // person's, so it never resets the run.
        let mut driven = vec![user(json!({"text": "person"})), wake()];
        driven.push(user(json!({"text": "next", "plugin": "hello"})));
        driven.push(wake());
        driven.push(user(json!({"text": "again", "origin": "mod"})));
        driven.push(wake());
        assert_eq!(monitor_wakes_in_a_row(&driven), 3);
        let modes = ["bypassPermissions", "default", "plan", "acceptEdits"];
        assert_eq!(modes.iter().min_by_key(|m| reach(m)), Some(&"plan"));
    }

    /// The route's 400s name the field, and a ninth loop is a 409.
    #[test]
    fn the_loop_route_refuses_a_bad_field_and_a_ninth_loop() {
        let rig = rig();
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        for (body, says) in [
            (
                json!({"interval_secs": 30, "prompt": "p"}),
                "interval_secs must be a whole number from 60 to 3600",
            ),
            (
                json!({"interval_secs": 60, "prompt": " "}),
                "prompt must be a string that is not blank",
            ),
            (
                json!({"interval_secs": 60, "prompt": "p", "until": {"idle_rounds": 0}}),
                "until.idle_rounds must be a whole number from 1 to 100",
            ),
        ] {
            let resp = post_route(&rig.state, &id, body.to_string().as_bytes(), &LOOPBACK);
            let answer: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(
                (resp.status, answer["error"].as_str().unwrap()),
                (400, says)
            );
        }
        for n in 0..=MAX_LOOPS {
            let body = json!({"interval_secs": 3600, "prompt": format!("p{n}")});
            let resp = post_route(&rig.state, &id, body.to_string().as_bytes(), &LOOPBACK);
            let want = if n < MAX_LOOPS { 200 } else { 409 };
            assert_eq!(resp.status, want, "loop {n}");
        }
        assert_eq!(listed(&rig, &id).len(), MAX_LOOPS);
    }
}

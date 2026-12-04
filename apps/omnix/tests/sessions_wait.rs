//! The usage limit wait (`[server] wait_for_limits`). A
//! turn whose every candidate is held by a limit logs `turn.waiting`, reads
//! `waiting`, and goes on at the reset or on `POST .../continue`; a Stop
//! ends it. Driven through the fixture provider answering 429 with a
//! `retry-after`, then swapped to answer the retried request.

mod sessions_support;

use httpmock::MockServer;
use serde_json::{Value, json};
use sessions_support::{Server, start, text_stream};

const OPT_IN: &str = "[server]\nwait_for_limits = true";

fn limited<'a>(mock: &'a MockServer, retry_after: &str) -> httpmock::Mock<'a> {
    let retry_after = retry_after.to_string();
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(429)
            .header("retry-after", retry_after.as_str())
            .json_body(json!({"error": {"message": "rate limited"}}));
    })
}

fn answers(mock: &MockServer) {
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("after the wait"));
    });
}

fn turn(server: &Server) -> String {
    let id = server.create(None);
    let (status, answer) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "go"}));
    assert_eq!(status, 202, "{answer}");
    id
}

fn of_kind<'a>(items: &'a [Value], kind: &str) -> Vec<&'a Value> {
    items.iter().filter(|i| i["item"] == kind).collect()
}

#[test]
fn a_turn_waits_out_a_429_reset_and_finishes_on_the_same_turn() {
    let mock = MockServer::start();
    let mut first = limited(&mock, "2");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let before = now_secs();
    let id = turn(&server);
    let row = server.row_until(&id, |r| r["state"] == "waiting");
    assert_eq!(row["running"], true, "{row}");
    assert_eq!(row["activity"], "waiting for the usage limit", "{row}");
    let until = row["waiting_until"].as_i64().expect("waiting_until");
    assert!((before + 1..=now_secs() + 4).contains(&until), "{row}");
    first.delete();
    answers(&mock);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "done", "{row}");
    assert_eq!(row["waiting_until"], Value::Null);
    let items = server.items(&id);
    let kinds: Vec<&str> = items.iter().filter_map(|i| i["item"].as_str()).collect();
    let at = |k: &str| {
        kinds
            .iter()
            .position(|x| *x == k)
            .unwrap_or_else(|| panic!("no {k}: {kinds:?}"))
    };
    assert!(at("rate_limit") < at("turn.waiting"), "{kinds:?}");
    assert!(at("turn.waiting") < at("turn.resumed"), "{kinds:?}");
    assert!(at("turn.resumed") < at("assistant"), "{kinds:?}");
    let waiting = of_kind(&items, "turn.waiting")[0];
    assert_eq!(
        waiting["data"],
        json!({"until": until, "reason": "usage_limit"})
    );
    assert_eq!(
        of_kind(&items, "turn.resumed")[0]["data"],
        json!({"by": "reset"})
    );
    assert_eq!(
        of_kind(&items, "usage").len(),
        1,
        "one usage item a turn: {kinds:?}"
    );
    assert_eq!(of_kind(&items, "user").len(), 1, "the same turn: {kinds:?}");
    assert!(of_kind(&items, "error").is_empty(), "{kinds:?}");
    let done = of_kind(&items, "turn.done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["data"]["stop"]["type"], "end_turn");
}

#[test]
fn continue_ends_the_wait_at_once() {
    let mock = MockServer::start();
    let mut first = limited(&mock, "600");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    let row = server.row_until(&id, |r| r["state"] == "waiting");
    // The waiting turn's limit reaches the server's shared router at once,
    // so every other session sees the provider parked, not hours later.
    let (status, routes) = server.get("/routes");
    assert_eq!(status, 200);
    assert_eq!(routes[0]["candidates"][0]["cooldown"], "parked", "{routes}");
    first.delete();
    answers(&mock);
    let (status, answer) = server.post(&format!("/sessions/{id}/continue"), &json!({}));
    assert_eq!(status, 202, "{answer}");
    assert_eq!(answer["until"], row["waiting_until"]);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "done", "{row}");
    let items = server.items(&id);
    assert_eq!(
        of_kind(&items, "turn.resumed")[0]["data"],
        json!({"by": "continue"})
    );
    // Try now lifts the park for every session, not only
    // in the waiting turn's own copy.
    let (_, routes) = server.get("/routes");
    assert_eq!(routes[0]["candidates"][0]["cooldown"], "ok", "{routes}");
    // Not waiting any more: a second continue has nothing to end.
    let (status, answer) = server.post(&format!("/sessions/{id}/continue"), &json!({}));
    assert_eq!(status, 409, "{answer}");
    assert_eq!(
        answer["error"],
        "the session is not waiting on a usage limit"
    );
}

#[test]
fn a_stop_ends_the_wait_with_an_aborted_turn() {
    let mock = MockServer::start();
    let _limited = limited(&mock, "600");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    server.row_until(&id, |r| r["state"] == "waiting");
    let (status, _) = server.post(&format!("/sessions/{id}/abort"), &json!({}));
    assert_eq!(status, 204);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_ne!(row["state"], "waiting", "{row}");
    let items = server.items(&id);
    assert!(of_kind(&items, "turn.resumed").is_empty());
    assert!(
        of_kind(&items, "error").is_empty(),
        "a Stop is no failure: {items:?}"
    );
    let done = of_kind(&items, "turn.done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["data"]["stop"]["reason"], "aborted");
}

#[test]
fn without_the_opt_in_a_429_fails_the_turn_as_before() {
    let mock = MockServer::start();
    let _limited = limited(&mock, "600");
    let server = start(&mock.base_url(), "", |_| {});
    let id = turn(&server);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "error", "{row}");
    let items = server.items(&id);
    assert!(of_kind(&items, "turn.waiting").is_empty(), "{items:?}");
    assert_eq!(
        of_kind(&items, "turn.done")[0]["data"]["stop"]["reason"],
        "error"
    );
    let (status, _) = server.post(&format!("/sessions/{id}/continue"), &json!({}));
    assert_eq!(status, 409);
}

/// A limit that never lifts waits a bounded number of times, then fails
/// the turn with its error, never forever.
#[test]
fn a_limit_that_never_lifts_waits_ten_times_then_fails() {
    let mock = MockServer::start();
    let _limited = limited(&mock, "1");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    let row = server.row_within(&id, std::time::Duration::from_secs(120), |r| {
        r["running"] == false
    });
    assert_eq!(row["state"], "error", "{row}");
    let items = server.items(&id);
    assert_eq!(of_kind(&items, "turn.waiting").len(), 10, "{items:?}");
    assert_eq!(of_kind(&items, "turn.resumed").len(), 10);
    assert_eq!(of_kind(&items, "turn.done").len(), 1);
    assert_eq!(
        of_kind(&items, "turn.done")[0]["data"]["stop"]["reason"],
        "error"
    );
}

/// A reset more than four hours away (a weekly window) is
/// not waited for; the turn fails at once.
#[test]
fn a_reset_past_four_hours_is_not_waited_for() {
    let mock = MockServer::start();
    let _limited = limited(&mock, "18000");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "error", "{row}");
    assert!(of_kind(&server.items(&id), "turn.waiting").is_empty());
}

/// A Stop and a Try now sent together end the turn
/// `aborted`, and it never hangs.
#[test]
fn a_stop_and_a_continue_at_once_end_the_turn_aborted() {
    let mock = MockServer::start();
    let _limited = limited(&mock, "600");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    server.row_until(&id, |r| r["state"] == "waiting");
    let (a, b) = std::thread::scope(|s| {
        let cont = s.spawn(|| {
            server
                .post(&format!("/sessions/{id}/continue"), &json!({}))
                .0
        });
        let stop = s.spawn(|| server.post(&format!("/sessions/{id}/abort"), &json!({})).0);
        (cont.join().unwrap(), stop.join().unwrap())
    });
    assert!(matches!(a, 202 | 409), "{a}");
    assert_eq!(b, 204);
    server.row_until(&id, |r| r["running"] == false);
    let items = server.items(&id);
    let done = of_kind(&items, "turn.done");
    assert_eq!(done.len(), 1, "{items:?}");
    assert_eq!(done[0]["data"]["stop"]["reason"], "aborted");
}

/// A wait lives in the server's memory, so a restarted
/// server closes the turn it left waiting as stopped, not as a crash.
#[test]
fn a_wait_left_by_a_dead_server_closes_as_aborted_on_reopen() {
    let id = "6f00000000000001";
    let server = start("http://127.0.0.1:1", OPT_IN, |home| {
        let dir = home.join("runs").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            json!({"v": 1, "id": id, "capability": "default", "provider": "", "model": "pending", "started_at": "1700000000"}),
            json!({"item": "session", "data": {"cwd": null, "tools": [], "parent": null, "kind": "session"}, "seq": 1}),
            json!({"item": "user", "data": {"text": "go"}, "seq": 2}),
            json!({"item": "turn.waiting", "data": {"until": 1_900_000_000, "reason": "usage_limit"}, "seq": 3}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(dir.join("log.jsonl"), text).unwrap();
    });
    let (status, items) = server.get(&format!("/sessions/{id}"));
    assert_eq!(status, 200);
    let last = items.as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["item"], "turn.done", "{items}");
    assert_eq!(last["data"]["stop"]["reason"], "aborted");
}

/// On a live server, opening a waiting session (its log,
/// its list row) never closes the wait as a dead server's; the turn goes
/// on and ends once, as it would have.
#[test]
fn a_live_servers_reopen_leaves_a_waiting_turn_alone() {
    let mock = MockServer::start();
    let mut first = limited(&mock, "600");
    let server = start(&mock.base_url(), OPT_IN, |_| {});
    let id = turn(&server);
    server.row_until(&id, |r| r["state"] == "waiting");
    let (status, _) = server.get(&format!("/sessions/{id}"));
    assert_eq!(status, 200);
    let (status, _) = server.get("/sessions");
    assert_eq!(status, 200);
    assert!(of_kind(&server.items(&id), "turn.done").is_empty());
    let row = server.row_until(&id, |r| r["state"] == "waiting");
    assert_eq!(row["running"], true, "{row}");
    first.delete();
    answers(&mock);
    let (status, _) = server.post(&format!("/sessions/{id}/continue"), &json!({}));
    assert_eq!(status, 202);
    let row = server.row_until(&id, |r| r["running"] == false);
    assert_eq!(row["state"], "done", "{row}");
    let items = server.items(&id);
    let done = of_kind(&items, "turn.done");
    assert_eq!(done.len(), 1, "{done:?}");
    assert_ne!(done[0]["data"]["stop"]["reason"], "aborted");
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

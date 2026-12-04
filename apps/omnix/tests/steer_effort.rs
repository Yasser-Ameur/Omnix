//! Ultrathink steering through the real `omnix serve`: `POST
//! /sessions/{id}/steer` takes `effort`, validated against the running
//! candidate's `efforts` (400 before anything is queued), and the running
//! turn's next model request and every later one run at it when it ranks
//! above the effort the turn runs at, never below. DeepSeek is the provider
//! because its `reasoning_effort` shows each request's effort on the wire.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

struct ServerGuard {
    child: Child,
    _home: tempfile::TempDir,
    _user: tempfile::TempDir,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server whose only route is DeepSeek at `effort`, against `base_url`.
fn start(base_url: &str, effort: &str) -> (ServerGuard, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.deepseek]
            base_url = "{base_url}"

            [routes.default]
            candidates = [{{ provider = "deepseek", model = "deepseek-v4-pro", effort = "{effort}" }}]
            "#
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .env("OMNIX_DEEPSEEK_API_KEY", "sk-scripted")
        .env("OMNIX_TRUST_ALL", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let path = home.path().join("serve.json");
    let started = Instant::now();
    let boot: Value = loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break v;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no boot file");
        std::thread::sleep(Duration::from_millis(20));
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], boot["port"].as_u64().unwrap() as u16));
    let token = boot["token"].as_str().unwrap().to_string();
    (
        ServerGuard {
            child,
            _home: home,
            _user: user,
        },
        addr,
        token,
    )
}

fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let body = body.map(Value::to_string).unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = TcpStream::connect(addr).unwrap();
    // The bound only guards a hang; a loaded machine answers well inside it.
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn body_json(req: &HttpMockRequest) -> Value {
    serde_json::from_slice(req.body().as_ref()).unwrap_or(Value::Null)
}

/// A request that already carries the `list_dir` result: the step after the
/// tool batch, the one a steer's effort has to reach.
fn after_tool(req: &HttpMockRequest) -> bool {
    String::from_utf8_lossy(req.body().as_ref()).contains("\"role\":\"tool\"")
}

const STEER: &str = "ultrathink about it";

fn tool_call_sse() -> String {
    let chunk1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"t1","function":{"name":"list_dir","arguments":""}}]}}]});
    let chunk2 =
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]});
    let chunk3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let chunk4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!(
        "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {chunk4}\n\ndata: [DONE]\n\n"
    )
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

fn wait_for_calls(mock: &httpmock::Mock, n: usize) {
    let start = Instant::now();
    while mock.calls() < n {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the mock was never reached"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn items(addr: SocketAddr, id: &str, token: &str) -> Vec<Value> {
    let (_, items) = call(addr, "GET", &format!("/sessions/{id}"), token, None);
    items.as_array().cloned().unwrap_or_default()
}

/// Waits for the turn's `turn.done` and for the session to stop running.
fn wait_done(addr: SocketAddr, id: &str, token: &str) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let all = items(addr, id, token);
        let (_, rows) = call(addr, "GET", "/sessions", token, None);
        let running = rows
            .as_array()
            .and_then(|r| r.iter().find(|r| r["id"] == id))
            .is_some_and(|r| r["running"] == true);
        if all.iter().any(|i| i["item"] == "turn.done") && !running {
            return all;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{all:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A session with a folder holding one file, and a first turn posted: the
/// turn's first request is in flight when this returns.
fn begin(addr: SocketAddr, token: &str, first: &httpmock::Mock) -> (String, tempfile::TempDir) {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "a").unwrap();
    let (status, created) = call(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&json!({"text": "list the directory"})),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_calls(first, 1);
    (id, cwd)
}

/// The mocks of one turn on DeepSeek: a first request at `first_effort`
/// answering a `list_dir` call after a delay (the window a steer lands in),
/// then the answer, matched only by a request at `later_effort`; any other
/// request after the tool result is `missed`.
fn script<'a>(
    server: &'a MockServer,
    first_effort: &'static str,
    later_effort: &'static str,
    steered: bool,
) -> (httpmock::Mock<'a>, httpmock::Mock<'a>, httpmock::Mock<'a>) {
    let first = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/chat/completions")
            .is_true(move |r| !after_tool(r) && body_json(r)["reasoning_effort"] == first_effort);
        then.status(200)
            .delay(Duration::from_millis(400))
            .header("content-type", "text/event-stream")
            .body(tool_call_sse());
    });
    let answered = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/chat/completions")
            .is_true(move |r| {
                // The request that carries the steer's words is the one at
                // the raised level, not the one after it.
                let carries = String::from_utf8_lossy(r.body().as_ref()).contains(STEER);
                after_tool(r)
                    && carries == steered
                    && body_json(r)["reasoning_effort"] == later_effort
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let missed = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/chat/completions")
            .is_true(move |r| {
                let carries = String::from_utf8_lossy(r.body().as_ref()).contains(STEER);
                after_tool(r)
                    && (carries != steered || body_json(r)["reasoning_effort"] != later_effort)
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("wrong effort"));
    });
    (first, answered, missed)
}

/// A steer typed with `ultrathink` into a turn running at `low`: the
/// request after the tool batch runs at the steer's `high`, a `route` item
/// with `raised: true` records it, and the turn's final `route` names it.
#[test]
fn a_steer_effort_above_the_running_effort_raises_the_next_request() {
    let server = MockServer::start();
    let (first, answered, missed) = script(&server, "low", "high", true);
    let (_guard, addr, token) = start(&server.base_url(), "low");
    let (id, _cwd) = begin(addr, &token, &first);
    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/steer"),
        &token,
        Some(&json!({"text": STEER, "effort": "high"})),
    );
    assert_eq!(status, 202, "{body}");
    let all = wait_done(addr, &id, &token);
    answered.assert_calls(1);
    missed.assert_calls(0);
    let raised: Vec<&Value> = all
        .iter()
        .filter(|i| i["item"] == "route" && i["data"]["raised"] == true)
        .collect();
    assert_eq!(raised.len(), 1, "{all:?}");
    assert_eq!(raised[0]["data"]["effort"], "high");
    assert_eq!(raised[0]["data"]["model"], "deepseek-v4-pro");
    let last_route = all.iter().rev().find(|i| i["item"] == "route").unwrap();
    assert_eq!(last_route["data"]["effort"], "high", "{all:?}");
}

/// A steer asking for less than the turn already runs at changes nothing:
/// no raise is logged and the next request keeps `max`.
#[test]
fn a_steer_effort_at_or_below_the_running_effort_is_ignored() {
    let server = MockServer::start();
    let (first, answered, missed) = script(&server, "max", "max", true);
    let (_guard, addr, token) = start(&server.base_url(), "max");
    let (id, _cwd) = begin(addr, &token, &first);
    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/steer"),
        &token,
        Some(&json!({"text": STEER, "effort": "high"})),
    );
    assert_eq!(status, 202, "{body}");
    let all = wait_done(addr, &id, &token);
    answered.assert_calls(1);
    missed.assert_calls(0);
    assert!(
        all.iter().all(|i| i["data"]["raised"] != true),
        "no raise is logged: {all:?}"
    );
}

/// A level the running candidate does not list, or no string, is a 400
/// before the steer is queued: the log holds no steer item and the turn
/// runs on at its own effort.
#[test]
fn a_steer_effort_the_candidate_does_not_list_is_a_400_and_queues_nothing() {
    let server = MockServer::start();
    let (first, answered, missed) = script(&server, "low", "low", false);
    let (_guard, addr, token) = start(&server.base_url(), "low");
    let (id, _cwd) = begin(addr, &token, &first);
    let path = format!("/sessions/{id}/steer");
    let (status, body) = call(
        addr,
        "POST",
        &path,
        &token,
        Some(&json!({"text": "ultrathink", "effort": "xhigh"})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"], "`xhigh` is not an effort deepseek-v4-pro takes: low, high, max",
        "{body}"
    );
    let (status, body) = call(
        addr,
        "POST",
        &path,
        &token,
        Some(&json!({"text": "ultrathink", "effort": 5})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "effort must be a string");
    let all = wait_done(addr, &id, &token);
    answered.assert_calls(1);
    missed.assert_calls(0);
    assert!(
        all.iter().all(|i| i["data"]["steer"] != true),
        "nothing was queued: {all:?}"
    );
}

/// A steer into a session with no turn running stays a 409 with an effort
/// the candidate lists, and a null effort is the steer as it always was.
#[test]
fn a_steer_effort_with_no_turn_running_is_a_409_and_a_null_effort_is_no_effort() {
    let server = MockServer::start();
    let (_guard, addr, token) = start(&server.base_url(), "low");
    let (status, created) = call(
        addr,
        "POST",
        "/sessions",
        &token,
        Some(&json!({"capability": "default"})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap();
    let path = format!("/sessions/{id}/steer");
    let (status, body) = call(
        addr,
        "POST",
        &path,
        &token,
        Some(&json!({"text": "ultrathink", "effort": "high"})),
    );
    assert_eq!(status, 409, "{body}");
    let (status, body) = call(
        addr,
        "POST",
        &path,
        &token,
        Some(&json!({"text": "ultrathink", "effort": null})),
    );
    assert_eq!(status, 409, "{body}");
}

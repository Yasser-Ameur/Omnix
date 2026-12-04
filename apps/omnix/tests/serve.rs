//! Integration tests for `omnix serve` (`docs/omnix.md` 4.10): the SSE
//! replay-then-follow behaviour against a fake provider (the `local`
//! provider pointed at an httpmock streaming body, since the library has no
//! separate "test provider" type), the 401 and 403 paths, the 409 on a
//! second turn while one runs, the request body cap, and a resumed turn's
//! message list.
//!
//! The server is started on a background thread with an ephemeral port
//! (`--port 0`); each test waits for `<home>/serve.json` to appear and reads
//! the real port and token from it, the same file a real client would read.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

/// How long a poll for a turn's end, a park or a child's hand back waits
/// before the test fails as hung; never a fixed sleep, since every poll
/// returns as soon as its item is there. A loaded machine (the suite's own
/// threads beside another build) was measured taking 13 s from a session's
/// first item to its first model request and 10 s for one patch's
/// checkpoint, so a turn there runs past 30 s.
const POLL_BOUND: Duration = Duration::from_secs(120);

/// How often such a poll asks again. Each ask is a new connection the
/// server closes; asking every 10 or 20 ms left about 12,000 loopback
/// sockets in TIME_WAIT per run of this binary.
const POLL_EVERY: Duration = Duration::from_millis(100);

/// A stream read that ran out its read timeout: Linux says `WouldBlock`,
/// Windows `TimedOut`; either means read again.
fn is_wait(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

/// Kills the `omnix serve` subprocess when a test ends (including on a
/// panic, via `Drop`), the same way `run_and_runs.rs` would if it needed a
/// long-lived child rather than a one-shot `run`.
struct ServerGuard {
    child: Child,
    #[allow(dead_code)]
    home: tempfile::TempDir,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_boot(home: &Path) -> (u16, String) {
    let path = home.join("serve.json");
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            let port = v["port"].as_u64().unwrap() as u16;
            let token = v["token"].as_str().unwrap().to_string();
            return (port, token);
        }
        if start.elapsed() > POLL_BOUND {
            panic!("omnix serve never wrote {}", path.display());
        }
        std::thread::sleep(POLL_EVERY);
    }
}

/// The server's conventions layer reads `~/.claude` through `OMNIX_USER_HOME`
/// when it is set; a test must never run the developer's own hooks and rules,
/// so every test server points it at its empty temp home. Tests share one
/// process, so the variable is set once to a directory that stays empty for
/// the whole run rather than per test.
fn isolate_user_home(_home: &Path) {
    static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
    // SAFETY: called before any server thread reads the variable in this
    // test process, and the value never changes afterwards.
    unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    // Fixtures' project hooks run unasked (the test only escape).
    // SAFETY: as above.
    unsafe { std::env::set_var("OMNIX_TRUST_ALL", "1") };
    // On Windows a fixture's `sh` is an MSYS program, which
    // cannot start under the restricted token while another MSYS program
    // runs (Git Bash, this test's own shell), so the servers here default
    // to `unconfined`; a sandbox test chooses its mode through the route,
    // which outranks this. Linux keeps the default and runs every fixture
    // under Landlock.
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        std::env::set_var("OMNIX_SANDBOX", "unconfined")
    };
}

/// Starts `omnix serve --port 0` as a subprocess, `OMNIX_HOME` a fresh temp
/// dir with `providers.local.base_url` pointed at `local_base_url` so a
/// route naming `local` reaches the fake provider instead of the network;
/// drives the real binary the way every other test in this app does.
fn start_server(local_base_url: &str) -> (ServerGuard, u16, String) {
    start_server_with(local_base_url, "")
}

fn start_server_with(local_base_url: &str, extra: &str) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    isolate_user_home(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            {extra}

            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

fn request(addr: std::net::SocketAddr, raw: &[u8]) -> (u16, Vec<(String, String)>, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw).unwrap();
    // No half close: the server reads the request by its length and closes
    // first, so the TIME_WAIT is its own, on its listening port, and a full
    // suite run does not use up the client's ephemeral ports (about 12,000
    // loopback TIME_WAIT sockets per run at 24 threads did, `AddrInUse`).
    // A route that holds its answer (a parked bridge call) can outlast one
    // read timeout, which Linux reports as WouldBlock: keep reading, the
    // bytes so far kept in `buf`, up to 60 s in all.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut buf = Vec::new();
    loop {
        match s.read_to_end(&mut buf) {
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() < deadline => {}
            Err(e) => panic!("no answer from {addr}: {e}"),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    (status, headers, body.to_string())
}

fn get(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
) -> (u16, Vec<(String, String)>, String) {
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    request(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: x\r\n{auth}\r\n").as_bytes(),
    )
}

fn post(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
    body: &Value,
) -> (u16, Vec<(String, String)>, String) {
    let body_str = body.to_string();
    let raw = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body_str}",
        body_str.len(),
    );
    request(addr, raw.as_bytes())
}

/// The request body as UTF-8, so a mock can tell one turn's request apart
/// from the next by whether the rebuilt transcript already carries a tool
/// result (`"role":"tool"` on the wire, `crates/omnix/src/providers/local.rs`).
fn body_str(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

/// A Chat Completions streaming body carrying one tool call, chunked the way
/// a real local server would send an id and name in the first delta and the
/// arguments in a second (`crates/omnix/src/providers/local.rs`'s own tests
/// use the same shape).
fn tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let chunk1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
    let chunk2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let chunk3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let chunk4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!(
        "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {chunk4}\n\ndata: [DONE]\n\n"
    )
}

/// A Chat Completions streaming body carrying one final text answer, no
/// tool call, `finish_reason: "stop"`.
fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

/// One fake model reply: the name a test counts it by, its body (sent as
/// JSON when it starts with `{`, as an event stream otherwise), and whether
/// it waits for `HeldModel::release` first.
type Reply = (&'static str, String, bool);

/// A fake model endpoint whose replies a test can hold. A test that needs a
/// turn or a child still running at a check holds that call's reply, waits
/// for it with `wait_held`, checks, then releases it, so no timing decides
/// the check. Every request body goes to the test's `answer`; each
/// connection is served on its own thread, so a held reply never blocks
/// another. Dropping it releases every reply still held.
struct HeldModel {
    base: String,
    state: std::sync::Arc<HeldState>,
}

#[derive(Default)]
struct HeldState {
    /// Releases granted and not yet taken, and whether all are open.
    gate: std::sync::Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
    held: std::sync::atomic::AtomicUsize,
    names: std::sync::Mutex<Vec<&'static str>>,
}

impl HeldModel {
    fn start(answer: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = std::sync::Arc::new(HeldState::default());
        let answer = std::sync::Arc::new(answer);
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (state, answer) = (shared.clone(), answer.clone());
                std::thread::spawn(move || serve_held(stream, &state, &*answer));
            }
        });
        Self { base, state }
    }

    fn base_url(&self) -> String {
        self.base.clone()
    }

    /// Waits until `n` replies have been held in all.
    fn wait_held(&self, n: usize) {
        let start = Instant::now();
        while self.state.held.load(std::sync::atomic::Ordering::SeqCst) < n {
            assert!(
                start.elapsed() < POLL_BOUND,
                "the model call was never made"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Lets one held reply through, or the next one held.
    fn release(&self) {
        self.state.gate.lock().unwrap().0 += 1;
        self.state.changed.notify_all();
    }

    /// How many requests got the reply named `name`.
    fn calls_to(&self, name: &str) -> usize {
        let names = self.state.names.lock().unwrap();
        names.iter().filter(|n| **n == name).count()
    }
}

impl Drop for HeldModel {
    fn drop(&mut self) {
        self.state.gate.lock().unwrap().1 = true;
        self.state.changed.notify_all();
    }
}

/// Reads one request, then writes `answer`'s reply once its gate allows.
fn serve_held(mut stream: TcpStream, state: &HeldState, answer: &dyn Fn(&str) -> Reply) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let body = loop {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap_or(0));
        if buf.len() >= at + 4 + length {
            break String::from_utf8_lossy(&buf[at + 4..at + 4 + length]).into_owned();
        }
    };
    let (name, reply, hold) = answer(&body);
    state.names.lock().unwrap().push(name);
    if hold {
        state.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut gate = state.gate.lock().unwrap();
        while gate.0 == 0 && !gate.1 {
            gate = state.changed.wait(gate).unwrap();
        }
        if !gate.1 {
            gate.0 -= 1;
        }
    }
    let kind = if reply.starts_with('{') {
        "application/json"
    } else {
        "text/event-stream"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
}

/// Polls `GET /sessions/{id}` until a `turn.done` item lands, the same way a
/// real client would rather than assuming a fixed delay.
fn wait_for_turn_done(addr: std::net::SocketAddr, id: &str, token: &str) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let (status, _, body) = get(addr, &format!("/sessions/{id}"), token);
        if status == 200
            && let Ok(items) = serde_json::from_str::<Value>(&body)
            && let Some(arr) = items.as_array()
            && arr.iter().any(|it| it["item"] == "turn.done")
            // The log holds `turn.done` while it is still being synced to
            // disk, before the session stops running:
            // a next turn posted on the log alone could meet a 409.
            && session_row(addr, id, token)["running"] == false
        {
            return arr.clone();
        }
        if start.elapsed() > POLL_BOUND {
            panic!("the turn never finished: last body {body}");
        }
        std::thread::sleep(POLL_EVERY);
    }
}

/// One session's row from `GET /sessions`.
fn session_row(addr: std::net::SocketAddr, id: &str, token: &str) -> Value {
    let (status, _, body) = get(addr, "/sessions", token);
    assert_eq!(status, 200, "{body}");
    let rows: Value = serde_json::from_str(&body).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .cloned()
        .unwrap()
}

/// Polls until the session parks, returning the `tool_call_id` the parked
/// call carries (`approval.needed` on `GET /sessions/{id}`). The item is
/// logged a moment before the session is marked parked; a decision posted
/// in between waits for the park (`await_park`), so the `until=parked` wait
/// here only makes a test that reads the row's `awaiting` state right
/// after deterministic.
fn wait_for_approval(addr: std::net::SocketAddr, id: &str, token: &str) -> String {
    let start = Instant::now();
    loop {
        let (status, _, body) = get(addr, &format!("/sessions/{id}"), token);
        if status == 200
            && let Ok(items) = serde_json::from_str::<Value>(&body)
            && let Some(arr) = items.as_array()
            && let Some(item) = arr.iter().rev().find(|it| it["item"] == "approval.needed")
            && get(
                addr,
                &format!("/sessions/{id}/wait?until=parked&timeout=1"),
                token,
            )
            .0 == 200
        {
            return item["data"]["tool_call_id"].as_str().unwrap().to_string();
        }
        if start.elapsed() > POLL_BOUND {
            panic!("the session never parked: last body {body}");
        }
        std::thread::sleep(POLL_EVERY);
    }
}

#[test]
fn missing_token_is_401_and_a_disallowed_origin_is_403() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, _) = get(addr, "/routes", "");
    assert_eq!(status, 401);

    let (status, _, _) = get(addr, "/routes", "not-the-token");
    assert_eq!(status, 401);

    let (status, _, _) = request(
        addr,
        format!(
            "GET /health HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(
        status, 403,
        "no origin is listed, so any Origin header is refused"
    );

    let (status, _, _) = get(addr, "/health", "");
    assert_eq!(status, 200, "/health needs no token");
}

#[test]
fn a_routes_candidate_carries_its_accepted_efforts() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = get(addr, "/routes", &token);
    assert_eq!(status, 200);
    let table: Value = serde_json::from_str(&body).unwrap();
    let candidate = &table[0]["candidates"][0];
    assert_eq!(candidate["provider"], "local");
    assert_eq!(
        candidate["efforts"],
        json!([]),
        "the local provider takes no effort levels: {body}"
    );
}

#[test]
fn an_oversized_body_is_413_without_reading_it() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let raw = format!(
        "POST /sessions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
        70_000,
    );
    let (status, _, _) = request(addr, raw.as_bytes());
    assert_eq!(status, 413);
}

#[test]
fn a_second_turn_while_one_runs_is_409() {
    // The model's reply is held, so the first turn is still running when
    // the second arrives.
    let model = HeldModel::start(|_| ("hi", text_sse("hi"), true));

    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202);
    model.wait_held(1);

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "again, too soon"}),
    );
    assert_eq!(status, 409);
    model.release();
}

#[test]
fn a_turn_streams_through_events_then_a_reconnect_replays_the_same_log() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            ));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Connect to /events before starting the turn, so the deltas below are
    // observed live, following the log rather than replaying it.
    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "GET /sessions/{id}/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    events.write_all(req.as_bytes()).unwrap();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202);

    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while !collected.contains("turn.done") && start.elapsed() < POLL_BOUND {
        match events.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(e) if is_wait(&e) => continue,
            Err(_) => break,
        }
    }
    assert!(collected.contains("event: text.delta"), "{collected}");
    // The two chunks arrive within one 16 ms window, so
    // the turn logs them as one `text.delta`; the streamed text is the same.
    let streamed: String = collected
        .split("\n\n")
        .filter(|frame| frame.contains("event: text.delta"))
        .filter_map(|frame| frame.lines().find_map(|l| l.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .map(|d| d["text"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(streamed, "hello", "{collected}");
    assert!(collected.contains("event: usage"), "{collected}");
    assert!(collected.contains("event: turn.done"), "{collected}");

    // A second, fresh connection replays the whole log from the start: the
    // header line, then the same items the live stream already showed.
    let (status, _, log_body) = get(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 200);
    let items: Value = serde_json::from_str(&log_body).unwrap();
    let kinds: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|it| it["item"].as_str())
        .collect();
    assert!(kinds.contains(&"user"));
    assert!(kinds.contains(&"assistant"));
    assert!(kinds.contains(&"turn.done"));

    let assistant = items
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == "assistant")
        .unwrap();
    let text = assistant["data"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, "hello", "the coalesced assistant text is 'hel'+'lo'");
}

/// A reader (`docs/omnix.md` 4.11) never needs a decision: `list_dir` runs
/// the moment the model asks for it, inline in the same turn, and the turn
/// finishes with no `approval.needed` on the log. A second turn on the same
/// session then checks the other half of the same story: `turn.rs`'s
/// `rebuild_messages` has to turn that turn's `tool.result` item back into a
/// message, or the next turn's rebuilt transcript is missing the tool result
/// its own `tool_use` block demands, and the fake provider (matched on
/// whether the request body already carries `"role":"tool"`) would see a
/// fresh request with no tool result and hand back another tool call instead
/// of the plain answer this test expects.
#[test]
fn a_reader_tool_call_runs_inline_and_a_later_turn_rebuilds_the_result_into_context() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "hi").unwrap();

    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "list_dir", &json!({})));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("there is one file"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the directory"}),
    );
    assert_eq!(status, 202);

    let items = wait_for_turn_done(addr, &id, &token);
    let kinds: Vec<&str> = items.iter().filter_map(|it| it["item"].as_str()).collect();
    assert!(kinds.contains(&"tool.call"), "{kinds:?}");
    assert!(kinds.contains(&"tool.result"), "{kinds:?}");
    assert!(
        !kinds.contains(&"approval.needed"),
        "a reader must never park: {kinds:?}"
    );
    let first_done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(first_done["data"]["stop"]["type"], "end_turn");

    // A second turn: if `rebuild_messages` dropped the first turn's tool
    // result, the fake provider would see no `"role":"tool"` yet and answer
    // with another tool call, adding a second `tool.call` item below.
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "and the file inside it?"}),
    );
    assert_eq!(status, 202);

    let items = wait_for_turn_done(addr, &id, &token);
    let tool_calls = items.iter().filter(|it| it["item"] == "tool.call").count();
    assert_eq!(
        tool_calls, 1,
        "the rebuilt transcript should already carry the first turn's tool \
         result, so the second turn never needs to call the tool again: {items:?}"
    );
}

/// Whether every `"role":"tool"` message in a Chat Completions request
/// carries its content as a string, as the wire requires.
fn tool_messages_are_text(req: &HttpMockRequest) -> bool {
    let Ok(body) = serde_json::from_str::<Value>(&body_str(req)) else {
        return false;
    };
    let tools: Vec<&Value> = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .collect();
    !tools.is_empty() && tools.iter().all(|m| m["content"].is_string())
}

/// An own tool's object result is logged as that object
/// (`docs/omnix.md` 4.10's `tool.result` row), so a client reads `apply_patch`'s
/// `{applied, deleted, replaced}` and a reader's `{entries}` as fields,
/// never as JSON text; the model still reads it as text, on the turn and on
/// a later turn's rebuilt transcript alike.
#[test]
fn an_own_tool_object_result_is_logged_as_an_object_and_rebuilt_as_text() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("stale.txt"), "1\n2\n3\n").unwrap();
    let patch = "*** Begin Patch\n*** Delete File: stale.txt\n*** End Patch\n";

    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(tool_messages_are_text);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("deleted it"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "delete stale.txt", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202);
    let items = wait_for_turn_done(addr, &id, &token);
    let result = items
        .iter()
        .find(|it| it["item"] == "tool.result")
        .expect("a tool.result");
    assert_eq!(
        result["data"]["content"],
        json!({
            "applied": ["stale.txt"],
            "deleted": [{"path": "stale.txt", "lines": 3}],
            "replaced": []
        }),
        "{result}"
    );

    // A second turn rebuilds the first one's result from the log: the
    // provider must get it back as text, or the mock above never matches.
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "and now?"}),
    );
    assert_eq!(status, 202);
    let start = Instant::now();
    let items = loop {
        let (_, _, body) = get(addr, &format!("/sessions/{id}"), &token);
        let items: Vec<Value> = serde_json::from_str(&body).unwrap_or_default();
        if items.iter().filter(|it| it["item"] == "turn.done").count() == 2 {
            break items;
        }
        assert!(
            start.elapsed() < POLL_BOUND,
            "the second turn never ended: {body}"
        );
        std::thread::sleep(POLL_EVERY);
    };
    let done: Vec<&Value> = items
        .iter()
        .filter(|it| it["item"] == "turn.done")
        .collect();
    assert_eq!(done[1]["data"]["stop"]["type"], "end_turn", "{items:?}");
}

/// A non reader parks the first time it is called in a session
/// (`docs/omnix.md` 4.11): `POST .../decisions` with `allow: true` runs the
/// tool for real, appends its result, and the loop resumes to a finished
/// turn.
#[test]
fn a_parked_call_is_allowed_and_the_turn_finishes() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202);

    let tool_call_id = wait_for_approval(addr, &id, &token);
    assert!(
        session_row(addr, &id, &token)["awaiting"] == true,
        "a parked session's row says so, for a client with no stream open"
    );
    assert_eq!(
        session_row(addr, &id, &token)["cwd"].as_str(),
        cwd.path().to_str(),
        "the row names the working directory a client groups by"
    );
    // The approval is logged a moment before the turn finishes parking
    // (its `route` and `usage` still to write), so the row's `running`
    // clears shortly after `awaiting` is set: poll for it, bounded.
    let deadline = std::time::Instant::now() + POLL_BOUND;
    while session_row(addr, &id, &token)["running"] != false && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        session_row(addr, &id, &token)["running"] == false,
        "a parked session is not running"
    );

    // The parked turn already spent its one request; swap the mock for the
    // one the resumed loop's next turn will reach.
    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("added it"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    assert!(
        session_row(addr, &id, &token)["awaiting"] == false,
        "a decided session's row is no longer awaiting"
    );
    assert!(
        cwd.path().join("new.txt").exists(),
        "an allow should have run apply_patch for real"
    );
    let done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(done["data"]["stop"]["type"], "end_turn");
    let decision = items.iter().find(|it| it["item"] == "decision").unwrap();
    assert_eq!(decision["data"]["allow"], true);
    let tool_result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert_eq!(tool_result["data"]["is_error"], false);
}

/// The same parked call, denied: the tool never runs, the loop resumes with
/// an error tool result, and the turn still finishes rather than staying
/// parked.
#[test]
fn a_parked_call_is_denied_and_the_turn_finishes_with_an_error_result() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202);

    let tool_call_id = wait_for_approval(addr, &id, &token);

    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("understood, not adding it"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": false, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    assert!(
        !cwd.path().join("new.txt").exists(),
        "a deny must never run apply_patch"
    );
    let done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(done["data"]["stop"]["type"], "end_turn");
    let tool_result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert_eq!(tool_result["data"]["is_error"], true);
}

/// Parks one `apply_patch` of new.txt on a fresh own-loop session and
/// returns the server, its address, token, session id and the parked call.
fn parked_patch(
    mock_server: &MockServer,
    cwd: &std::path::Path,
) -> (ServerGuard, std::net::SocketAddr, String, String, String) {
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    let (guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &id, &token);
    (guard, addr, token, id, tool_call_id)
}

/// A denial's note is the person's words to the model. It is kept
/// on the `decision` item, so a replay draws "Denied ..." with it, and the
/// resumed model reads it in the denied call's result, never as a separate
/// user message.
#[test]
fn a_denial_with_a_note_logs_it_on_the_decision_and_the_model_reads_it() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let note = "use a temp dir instead";
    let (_guard, addr, token, id, tool_call_id) = parked_patch(&mock_server, cwd.path());
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| body_str(req).contains(note));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("understood"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": false, "remember": false, "note": note}),
    );
    assert_eq!(status, 204, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    let decision = items.iter().find(|it| it["item"] == "decision").unwrap();
    assert_eq!(decision["data"]["allow"], false, "{decision}");
    assert_eq!(decision["data"]["note"], note, "{decision}");
    let done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(
        done["data"]["stop"]["type"], "end_turn",
        "the model never got the note: {items:?}"
    );
    assert!(
        !items
            .iter()
            .any(|it| it["item"] == "user" && it["data"]["text"] == note),
        "the note is no second user message: {items:?}"
    );
}

/// Stop while a call waits on its approval cancels it. The call
/// closes with the `aborted` error result and the turn with `aborted`, as
/// any call a Stop cuts off, so a client draws "Cancelled" live and on
/// replay; the session no longer waits, and a late decision is refused.
#[test]
fn a_stop_on_a_parked_call_cancels_it_and_the_log_says_so() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let (_guard, addr, token, id, tool_call_id) = parked_patch(&mock_server, cwd.path());

    let (status, _, body) = post(addr, &format!("/sessions/{id}/abort"), &token, &json!({}));
    assert_eq!(status, 204, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    let result = items
        .iter()
        .find(|it| it["item"] == "tool.result" && it["data"]["id"] == tool_call_id.as_str())
        .unwrap_or_else(|| panic!("the parked call never closed: {items:?}"));
    assert_eq!(result["data"]["is_error"], true, "{result}");
    assert_eq!(result["data"]["content"], "aborted", "{result}");
    assert_eq!(result["data"]["closed"], "aborted", "{result}");
    let done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(done["data"]["stop"]["reason"], "aborted", "{done}");
    assert!(
        !items.iter().any(|it| it["item"] == "decision"),
        "a cancel is no decision: {items:?}"
    );
    assert!(
        !cwd.path().join("new.txt").exists(),
        "a cancelled call never runs"
    );
    assert!(
        session_row(addr, &id, &token)["awaiting"] == false,
        "a cancelled session no longer waits"
    );
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 409, "a cancelled call takes no decision");
}

/// A decision naming a session with nothing parked, or nothing parked yet,
/// is a 409, never something for `run.rs` to try to resume.
#[test]
fn a_decision_on_a_session_that_is_not_parked_is_409() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": "nothing-pending", "allow": true, "remember": false}),
    );
    assert_eq!(status, 409);
}

/// `POST .../abort` flips a flag `run.rs` checks once per loop iteration
/// (`docs/omnix.md` 4.4): a turn parked mid tool call keeps running that
/// call to completion, then the next iteration's check ends the run before a
/// second request ever reaches the provider.
#[test]
fn an_abort_mid_turn_stops_the_loop_after_the_current_tool_call() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "hi").unwrap();

    let model = HeldModel::start(|_| ("list", tool_call_sse("t1", "list_dir", &json!({})), true));

    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the directory"}),
    );
    assert_eq!(status, 202);

    // The first request is held in flight while the abort lands, then
    // answered with its tool call.
    model.wait_held(1);
    let (status, _, _) = post(addr, &format!("/sessions/{id}/abort"), &token, &json!({}));
    assert_eq!(status, 204);
    model.release();

    let items = wait_for_turn_done(addr, &id, &token);
    let done = items
        .iter()
        .rev()
        .find(|it| it["item"] == "turn.done")
        .unwrap();
    assert_eq!(done["data"]["stop"]["type"], "other");
    assert_eq!(done["data"]["stop"]["reason"], "aborted");
    assert!(
        items.iter().any(|it| it["item"] == "tool.result"),
        "the in-flight tool call still finishes before the abort takes \
         effect: {items:?}"
    );
    assert_eq!(model.calls_to("list"), 1);
}

/// A `.claude/settings.json` in the session's own `cwd` with a `PreToolUse`
/// hook that exits 2 blocks a tool call end to end, through the real server:
/// `run_turn` finds the settings file (`turn.rs::with_session_handler`),
/// wraps the session's handler in `Governed`, and the hook denies the call
/// before `LocalTools::apply_patch` ever runs: no file is created, and the
/// denial reaches the transcript as an ordinary error tool result rather
/// than a parked approval (`Governed::call` turns a hook's exit 2 straight
/// into `ToolOutcome::Denied`, `crates/omnix/src/conventions/mod.rs`).
#[test]
fn a_pre_tool_use_hook_exiting_two_blocks_a_call_through_the_server() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    let script = if cfg!(windows) {
        "echo blocked by policy 1>&2 && exit 2"
    } else {
        "echo blocked by policy 1>&2; exit 2"
    };
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{"hooks": [{"type": "command", "command": script}]}]
            }
        })
        .to_string(),
    )
    .unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202);

    let items = wait_for_turn_done(addr, &id, &token);
    let result = items
        .iter()
        .find(|it| it["item"] == "tool.result")
        .unwrap_or_else(|| panic!("no tool.result item: {items:?}"));
    assert_eq!(result["data"]["is_error"], true);
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .contains("blocked by policy"),
        "{result:?}"
    );
    assert!(
        !items.iter().any(|it| it["item"] == "approval.needed"),
        "a hook denial is not a proposal; it never parks: {items:?}"
    );
    assert!(
        !cwd.path().join("new.txt").exists(),
        "the hook must block the patch before LocalTools ever applies it"
    );
}

/// `start_server`, plus a `[brain]` table naming `workspace` so the session's
/// handler offers `recall`/`remember` (`turn.rs::with_session_handler`,
/// `docs/omnix.md` 4.15).
fn start_server_with_brain(local_base_url: &str, workspace: &Path) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    let workspace_toml = workspace.display().to_string().replace('\\', "/");
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]

            [brain]
            workspace = "{workspace_toml}"
            "#
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

/// The tool names a session's first request offers the model, in a fresh
/// folder with no skills, MCP servers, mods or plugins.
fn offered_tools(
    guard_port_token: (ServerGuard, u16, String),
    mock: &MockServer,
    tools: &[&str],
) -> Vec<String> {
    let (_guard, port, token) = guard_port_token;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap(), "tools": tools}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202);
    wait_for_turn_done(addr, &id, &token);
    TOOLS_SEEN
        .lock()
        .unwrap()
        .remove(&mock.port())
        .expect("the mock saw the request")
}

static TOOLS_SEEN: std::sync::Mutex<std::collections::BTreeMap<u16, Vec<String>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn recording_mock() -> MockServer {
    let server = MockServer::start();
    let port = server.port();
    server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |r| {
                let b: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                let mut names: Vec<String> = b["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                    .collect();
                names.sort();
                TOOLS_SEEN.lock().unwrap().insert(port, names);
                true
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    server
}

/// The tools a server session offers by default, then with `run_command`
/// asked for at `POST /sessions` and the notes connector's two tools, which
/// appear only once `[brain] workspace` names a folder. Prints both lists
/// (`--nocapture`).
#[test]
fn a_session_offers_its_own_tools_and_recall_and_remember_only_with_a_notes_workspace() {
    let plain = recording_mock();
    let names = offered_tools(start_server(&plain.base_url()), &plain, &[]);
    println!("default session tools: {}", names.join(" "));
    assert_eq!(
        names,
        [
            "agent_fork",
            "agent_send",
            "agent_stop",
            "agent_wait",
            "apply_patch",
            "grep_files",
            "list_dir",
            "read_file",
            "session_search",
            "spawn_agent",
        ]
    );

    let with_notes = recording_mock();
    let workspace = tempfile::tempdir().unwrap();
    let names = offered_tools(
        start_server_with_brain(&with_notes.base_url(), workspace.path()),
        &with_notes,
        &["run_command"],
    );
    println!(
        "with run_command and a [brain] workspace: {}",
        names.join(" ")
    );
    assert_eq!(
        names,
        [
            "agent_fork",
            "agent_send",
            "agent_stop",
            "agent_wait",
            "apply_patch",
            "grep_files",
            "list_dir",
            "monitor",
            "read_file",
            "recall",
            "remember",
            "run_command",
            "session_search",
            "spawn_agent",
        ]
    );
}

/// A `remember` proposal parks the turn (`BrainTools::remember` never
/// writes), and an `allow` decision commits it for real through
/// `BrainTools::commit_now` (`turn.rs::resume_turn`'s `"remember"` case),
/// running the notes folder's `remember.py` exactly once, end to end
/// through the real server, a fake `remember.py` standing in for the
/// script a user provides.
#[test]
fn a_remember_proposal_parks_and_an_allow_commits_through_a_fake_script() {
    let mock_server = MockServer::start();
    let workspace = tempfile::tempdir().unwrap();
    let brain_dir = workspace.path().join("_second_brain");
    std::fs::create_dir_all(&brain_dir).unwrap();
    std::fs::write(
        brain_dir.join("remember.py"),
        "import sys\nargs = sys.argv[1:]\nif '--dry-run' in args:\n    print('DRY RUN: would touch projects/Atlas.md')\nelse:\n    with open('calls.log', 'a') as f:\n        f.write('call\\n')\n    print('Updated projects/Atlas.md')\n",
    )
    .unwrap();

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "remember",
                &json!({"project": "Atlas", "fact": "Omnix ships the brain tools."}),
            ));
    });

    let (_guard, port, token) = start_server_with_brain(&mock_server.base_url(), workspace.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "remember something"}),
    );
    assert_eq!(status, 202);

    let tool_call_id = wait_for_approval(addr, &id, &token);

    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("saved it"));
    });

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204);

    let items = wait_for_turn_done(addr, &id, &token);
    let result = items
        .iter()
        .find(|it| it["item"] == "tool.result")
        .unwrap_or_else(|| panic!("no tool.result item: {items:?}"));
    assert_eq!(result["data"]["is_error"], false, "{result:?}");
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Updated"),
        "{result:?}"
    );

    let calls = std::fs::read_to_string(workspace.path().join("calls.log")).unwrap();
    assert_eq!(
        calls.lines().count(),
        1,
        "remember.py's real path ran exactly once, on the allow decision"
    );
}

/// `GET /sessions`' `title` (`docs/omnix.md` 4.10's
/// `GET /sessions` row) is `null` until a first turn lands a `user` item,
/// then the first line of that item's text, cut to 60 characters with an
/// ellipsis.
#[test]
fn a_session_row_carries_a_title_only_after_its_first_turn() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, body) = get(addr, "/sessions", &token);
    assert_eq!(status, 200, "{body}");
    let rows: Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert!(row["title"].is_null(), "no user item yet: {row:?}");

    let long_first_line = "a".repeat(70);
    let text = format!("{long_first_line}\nsecond line never shows");
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": text}),
    );
    assert_eq!(status, 202);
    wait_for_turn_done(addr, &id, &token);

    let (status, _, body) = get(addr, "/sessions", &token);
    assert_eq!(status, 200, "{body}");
    let rows: Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    let expected = format!("{}…", "a".repeat(60));
    assert_eq!(row["title"].as_str().unwrap(), expected, "{row:?}");
}

/// A `GET /sessions` row carries `mode`, the resolved default permission
/// mode for the session's cwd: with no
/// `.claude/settings.json` anywhere `conventions::settings::load` looks
/// (this test's cwd is a bare temp dir, and `OMNIX_USER_HOME` is the test
/// suite's own empty home), the fallback is `default`, the same one
/// `Rules::from_settings` applies with no `permissions.defaultMode` set.
#[test]
fn a_session_row_carries_its_resolved_permission_mode() {
    let mock_server = MockServer::start();
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let row = session_row(addr, &id, &token);
    assert_eq!(row["mode"].as_str().unwrap(), "default", "{row:?}");

    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"defaultMode": "plan"}}"#,
    )
    .unwrap();
    let row = session_row(addr, &id, &token);
    assert_eq!(
        row["mode"].as_str().unwrap(),
        "plan",
        "a settings file written after the session still resolves live: {row:?}"
    );
}

/// `GET /events` (`docs/omnix.md` 4.10): connecting sends `session.list`
/// (the same rows `GET /sessions` returns) once, then a live
/// `session.changed` with `running: true` the moment a turn starts on any
/// session, and `running: false` once it ends: the whole server's
/// firehose, not one session's own stream.
#[test]
fn the_firehose_sends_session_list_then_changed_rows_as_a_turn_starts_and_ends() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("hi"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!("GET /events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n");
    events.write_all(req.as_bytes()).unwrap();

    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    // Reads frames until `done` holds of what arrived, within POLL_BOUND.
    let mut read_until = |collected: &mut String, done: &dyn Fn(&str) -> bool| {
        let start = Instant::now();
        while !done(collected) && start.elapsed() < POLL_BOUND {
            match events.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(e) if is_wait(&e) => {}
                Err(_) => break,
            }
        }
    };
    // Subscribed before the turn is posted: the list on connect first, so
    // a slow subscribe never misses the turn's start.
    read_until(&mut collected, &|c| {
        sse_frames(c).iter().any(|(kind, _)| kind == "session.list")
    });

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202);

    // Then a `running: false` frame for this session (the turn's own end).
    read_until(&mut collected, &|c| {
        sse_frames(c).iter().any(|(kind, data)| {
            kind == "session.changed" && data["id"] == id && data["running"] == false
        })
    });
    let frames = sse_frames(&collected);
    let list = frames
        .iter()
        .find(|(kind, _)| kind == "session.list")
        .unwrap_or_else(|| panic!("no session.list frame: {collected}"));
    assert!(
        list.1.as_array().unwrap().iter().any(|row| row["id"] == id),
        "session.list should carry the session created before /events connected: {collected}"
    );
    let changed: Vec<&Value> = frames
        .iter()
        .filter(|(kind, data)| kind == "session.changed" && data["id"] == id)
        .map(|(_, data)| data)
        .collect();
    assert!(
        changed.iter().any(|d| d["running"] == true),
        "a session.changed row should carry running true once the turn starts: {collected}"
    );
    assert!(
        changed.iter().any(|d| d["running"] == false),
        "and running false once it ends: {collected}"
    );
}

/// Parses `event: <kind>\ndata: <json>\n\n` frames out of a raw SSE buffer,
/// skipping any partial frame still being read and any `: keep-alive`
/// comment.
fn sse_frames(buf: &str) -> Vec<(String, Value)> {
    buf.split("\n\n")
        .filter_map(|frame| {
            let mut kind = None;
            let mut data = None;
            for line in frame.lines() {
                if let Some(k) = line.strip_prefix("event: ") {
                    kind = Some(k.to_string());
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = serde_json::from_str::<Value>(d).ok();
                }
            }
            Some((kind?, data?))
        })
        .collect()
}

/// `GET /sessions/{id}/wait` (`docs/omnix.md` 4.10): `until=parked` returns
/// 200 the moment the canned tool call parks the session; `until=idle` at a
/// 1 s timeout while still parked answers 408, then 200 once the decision
/// resolves the turn.
#[test]
fn wait_resolves_on_parked_then_times_out_and_resolves_on_idle() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202);

    let (status, _, body) = get(addr, &format!("/sessions/{id}/wait?until=parked"), &token);
    assert_eq!(status, 200, "{body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["id"], id);
    assert_eq!(parsed["state"], "parked");

    let (status, _, body) = get(
        addr,
        &format!("/sessions/{id}/wait?until=idle&timeout=1"),
        &token,
    );
    assert_eq!(status, 408, "{body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["state"], "idle");

    let tool_call_id = wait_for_approval(addr, &id, &token);
    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("added it"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");

    let (status, _, body) = get(addr, &format!("/sessions/{id}/wait?until=idle"), &token);
    assert_eq!(status, 200, "{body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["id"], id);
    assert_eq!(parsed["state"], "idle");
}

/// An unknown session id is 404 on `/wait`, the same as every other
/// per-session route.
#[test]
fn wait_on_an_unknown_session_is_404() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, _) = get(addr, "/sessions/no-such-id/wait?until=idle", &token);
    assert_eq!(status, 404);
}

/// `start_server` with `[server] origins` set, for the CORS preflight test
/// and the spawn tests below (neither cares about the origin rule itself,
/// but a plain `start_server` never allows one, so `OPTIONS` would only ever
/// see the "not allowed" branch).
fn start_server_with_origin(local_base_url: &str, origin: &str) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]

            [server]
            origins = ["{origin}"]
            "#
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

/// A CORS preflight (`OPTIONS`) is answered on every route, not just the
/// ones a client happens to `fetch` from a browser pane first: 204 with the
/// allow headers for a listed origin, no body, no token required (a real
/// preflight carries none); a disallowed origin still gets the 403 the
/// non-preflight path already gives every other method.
#[test]
fn a_cors_preflight_is_204_with_headers_and_403_for_a_disallowed_origin() {
    let (_guard, port, _token) = start_server_with_origin("http://127.0.0.1:1", "https://app.test");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, headers, body) = request(
        addr,
        "OPTIONS /sessions HTTP/1.1\r\nHost: x\r\nOrigin: https://app.test\r\n\r\n".as_bytes(),
    );
    assert_eq!(status, 204, "{body}");
    assert!(body.is_empty());
    let names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    assert!(
        names.contains(&"Access-Control-Allow-Origin"),
        "{headers:?}"
    );
    assert!(
        names.contains(&"Access-Control-Allow-Methods"),
        "{headers:?}"
    );
    assert!(
        names.contains(&"Access-Control-Allow-Headers"),
        "{headers:?}"
    );

    let (status, _, _) = request(
        addr,
        "OPTIONS /sessions HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\n\r\n".as_bytes(),
    );
    assert_eq!(status, 403);
}

/// A foreground `spawn_agent` blocks the parent's tool call until the child's
/// turn ends, returning the child's id and its final text as the tool
/// result; the child shows up as its own row with `parent` set to the
/// caller and `kind` `"agent"` (`docs/omnix.md` 4.16).
#[test]
fn a_foreground_spawn_returns_the_childs_text_and_the_child_is_a_row_with_parent_set() {
    let mock_server = MockServer::start();
    let child_task_marker = "CHILD_TASK_MARKER_FG";

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": child_task_marker}),
            ));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let parent_id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent_id}/turns"),
        &token,
        &json!({"text": "please spawn a helper"}),
    );
    assert_eq!(status, 202);

    let tool_call_id = wait_for_approval(addr, &parent_id, &token);

    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes(child_task_marker);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("child says hi"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done after spawn"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent_id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");

    let items = wait_for_turn_done(addr, &parent_id, &token);
    let tool_result = items
        .iter()
        .find(|it| it["item"] == "tool.result" && it["data"]["id"] == tool_call_id)
        .expect("a tool.result for the spawn_agent call");
    // An own tool's object result is logged as the object (`docs/omnix.md` 4.10).
    let content = tool_result["data"]["content"].clone();
    assert_eq!(content["text"], "child says hi");
    let child_id = content["child_id"].as_str().unwrap().to_string();

    let child_row = session_row(addr, &child_id, &token);
    assert_eq!(child_row["parent"], parent_id);
    assert_eq!(child_row["kind"], "agent");
}

/// A background `spawn_agent` returns the child's id at once, with no text,
/// letting the parent's turn continue right away; once the child ends, its
/// result lands on the parent's own log as a synthetic `agent_done` tool
/// call and result, the same shape every other tool call takes.
#[test]
fn a_background_spawn_returns_at_once_and_the_parent_log_later_carries_agent_done() {
    let mock_server = MockServer::start();
    let child_task_marker = "CHILD_TASK_MARKER_BG";

    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": child_task_marker, "background": true}),
            ));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let parent_id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent_id}/turns"),
        &token,
        &json!({"text": "please spawn a helper in the background"}),
    );
    assert_eq!(status, 202);

    let tool_call_id = wait_for_approval(addr, &parent_id, &token);

    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes(child_task_marker);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("child bg done"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent kicked it off"));
    });

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent_id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");

    // The parent's own turn finishes right away: `spawn_agent` handed back
    // the child's id with no text, since `background` was true.
    let items = wait_for_turn_done(addr, &parent_id, &token);
    let tool_result = items
        .iter()
        .find(|it| it["item"] == "tool.result" && it["data"]["id"] == tool_call_id)
        .expect("a tool.result for the spawn_agent call");
    // An own tool's object result is logged as the object (`docs/omnix.md` 4.10).
    let content = tool_result["data"]["content"].clone();
    assert!(content["text"].is_null(), "{content}");
    let child_id = content["child_id"].as_str().unwrap().to_string();

    let start = Instant::now();
    let parent_items = loop {
        let (status, _, body) = get(addr, &format!("/sessions/{parent_id}"), &token);
        if status == 200
            && let Ok(v) = serde_json::from_str::<Value>(&body)
            && let Some(arr) = v.as_array()
            // The pair lands as two writes, so the wait is for
            // the result; a poll between them read the call alone and the
            // `expect` below failed under load.
            && arr
                .iter()
                .any(|it| it["item"] == "tool.result" && it["data"]["name"] == "agent_done")
        {
            break arr.clone();
        }
        if start.elapsed() > POLL_BOUND {
            panic!("agent_done never landed on the parent's log: last body {body}");
        }
        std::thread::sleep(POLL_EVERY);
    };
    let done_result = parent_items
        .iter()
        .find(|it| it["item"] == "tool.result" && it["data"]["name"] == "agent_done")
        .expect("an agent_done tool.result");
    let done_content = &done_result["data"]["content"];
    assert_eq!(done_content["child_id"], child_id);
    assert_eq!(done_content["text"], "child bg done");

    let child_row = session_row(addr, &child_id, &token);
    assert_eq!(child_row["parent"], parent_id);
    assert_eq!(child_row["kind"], "agent");
}

/// A turn that takes two model calls (a
/// reader tool call, then the final answer) must not log per-iteration
/// `usage` items from `run.rs` on top of `drive`'s own aggregate one, or a
/// session's `tokens` doubles (a real row read 694406 for 347203 real).
/// Exactly one `usage` item should land per server turn, and the row's
/// `tokens` (input plus output, never cache or reasoning) should equal that
/// one item's own input plus output.
#[test]
fn a_turn_with_a_tool_call_logs_exactly_one_usage_item_and_the_row_tokens_matches_it() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "hi").unwrap();

    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "list_dir", &json!({})));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("there is one file"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the directory"}),
    );
    assert_eq!(status, 202);

    let items = wait_for_turn_done(addr, &id, &token);
    let usage_items: Vec<&Value> = items.iter().filter(|it| it["item"] == "usage").collect();
    assert_eq!(
        usage_items.len(),
        1,
        "a turn with two model calls (the tool call, then the answer) must \
         still log exactly one usage item: {items:?}"
    );
    let usage = &usage_items[0]["data"];
    // `tool_call_sse` and `text_sse` each report input:1, output:1
    // (`crates/omnix/src/providers/local.rs`'s wire shape), so the two model
    // calls this one server turn made together carry input 2, output 2.
    assert_eq!(usage["input"], 2);
    assert_eq!(usage["output"], 2);

    let row = session_row(addr, &id, &token);
    assert_eq!(
        row["tokens"], 4,
        "the row's tokens (input plus output) must equal the one usage \
         item's own sum, not double it: {row}"
    );
    assert_eq!(row["turns"], 1);
}

/// `GET /launch-config?cwd=<path>` (`docs/omnix.md` 4.10):
/// reads `<cwd>/.claude/launch.json` the same way the Tauri app's own
/// `launch_config` command does, empty for a missing or malformed file, 400
/// with no `cwd`, and the same bearer token every other route needs.
#[test]
fn launch_config_reads_the_cwds_own_file_and_is_empty_or_400_otherwise() {
    let mock_server = MockServer::start();
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/launch.json"),
        r#"{"version":"0.0.1","configurations":[
            {"name":"web","runtimeExecutable":"npm","runtimeArgs":["run","dev"],"port":5173},
            {"name":"api","url":"http://localhost:8000"}
        ]}"#,
    )
    .unwrap();

    let (status, _, body) = get(
        addr,
        &format!(
            "/launch-config?cwd={}",
            percent_encode_for_test(cwd.path().to_str().unwrap())
        ),
        &token,
    );
    assert_eq!(status, 200, "{body}");
    let entries: Value = serde_json::from_str(&body).unwrap();
    let entries = entries.as_array().unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0]["name"], "web");
    assert_eq!(entries[0]["port"], 5173);
    assert_eq!(entries[1]["url"], "http://localhost:8000");

    let (status, _, _) = get(addr, "/launch-config", &token);
    assert_eq!(status, 400);

    let empty_dir = tempfile::tempdir().unwrap();
    let (status, _, body) = get(
        addr,
        &format!(
            "/launch-config?cwd={}",
            percent_encode_for_test(empty_dir.path().to_str().unwrap())
        ),
        &token,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!([]));
}

/// A minimal percent-encoder for a query value in a test, since a Windows
/// temp path's drive letter and backslashes are the only characters these
/// tests ever put in one; this is not meant to be a general purpose encoder,
/// only the counterpart to `serve.rs`'s own `percent_decode`.
fn percent_encode_for_test(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' | ':' | '/' => c.to_string(),
            other => {
                let mut buf = [0u8; 4];
                other
                    .encode_utf8(&mut buf)
                    .bytes()
                    .map(|b| format!("%{b:02X}"))
                    .collect()
            }
        })
        .collect()
}

/// Two `local` candidates on the `default` route, both against the same fake
/// provider (`docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row): a
/// turn's own `model` and `effort` are asserted against which one actually
/// answered, not against two different endpoints, since the `local` provider
/// itself does not vary its wire shape by candidate.
fn start_server_with_two_models(local_base_url: &str) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [
                {{ provider = "local", model = "model-a" }},
                {{ provider = "local", model = "model-b", effort = "low" }},
            ]
            "#
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

#[test]
fn a_turn_naming_a_foreign_model_is_a_400() {
    let mock_server = MockServer::start();
    let (_guard, port, token) = start_server_with_two_models(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "model": "not-a-real-model"}),
    );
    assert_eq!(status, 400, "{body}");

    // The 400 never marked the session busy: an ordinary turn right after it
    // still starts.
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202, "{body}");
}

#[test]
fn a_turn_with_a_named_model_and_effort_reaches_the_provider_and_the_route_item_and_row_carry_it() {
    let mock_server = MockServer::start();
    let seen = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"model\":\"model-b\""));
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });

    let (_guard, port, token) = start_server_with_two_models(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "model": "model-b", "effort": "high"}),
    );
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    seen.assert();
    let route = items
        .iter()
        .find(|i| i["item"] == "route")
        .expect("a route item");
    assert_eq!(route["data"]["model"], "model-b");
    assert_eq!(route["data"]["effort"], "high");

    let row = session_row(addr, &id, &token);
    assert_eq!(row["model"], "model-b");
    assert_eq!(row["effort"], "high");
}

/// `mode` (`docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row) is accepted,
/// applies to that turn's own `route` item, and is remembered on the
/// session row afterwards, the same mechanism `model` and `effort` already
/// use above.
#[test]
fn a_turn_with_a_known_mode_is_accepted_and_remembered_on_the_row() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("hi"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "mode": "acceptEdits"}),
    );
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    let route = items
        .iter()
        .find(|i| i["item"] == "route")
        .expect("a route item");
    assert_eq!(route["data"]["mode"], "acceptEdits");

    let row = session_row(addr, &id, &token);
    assert_eq!(row["mode"], "acceptEdits", "{row:?}");
}

/// An unknown `mode` string is a 400 before any provider is dialed, never a
/// silent fallback to `default`, the same shape `a_turn_naming_a_foreign_
/// model_is_a_400` already asserts for `model`.
#[test]
fn a_turn_naming_an_unknown_mode_is_a_400() {
    let mock_server = MockServer::start();
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "mode": "not-a-real-mode"}),
    );
    assert_eq!(status, 400, "{body}");

    // The 400 never marked the session busy: an ordinary turn right after it
    // still starts.
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("hi"));
    });
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello"}),
    );
    assert_eq!(status, 202, "{body}");
}

/// The eight byte PNG signature and a few bytes after it: enough for the
/// server's own signature check, which is all there is
/// needs; a provider never sees these bytes in these tests.
fn png_bytes() -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend_from_slice(b"\0\0\0\rIHDR fake body");
    v
}

fn b64(bytes: &[u8]) -> String {
    omnix::tools::computer::base64_encode(bytes)
}

fn new_session(addr: std::net::SocketAddr, token: &str) -> String {
    let (status, _, body) = post(addr, "/sessions", token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_turn_stores_its_attachments_and_logs_them_without_the_base64() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("seen"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let png = png_bytes();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "look", "attachments": [
            {"name": "shot one.png", "mime": "image/png", "data": b64(&png)},
            {"name": "main.rs", "mime": "", "data": b64(b"fn main() {}")},
        ]}),
    );
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    let user = items.iter().find(|i| i["item"] == "user").unwrap();
    let attachments = user["data"]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 2);
    assert_eq!(attachments[0]["name"], "shot one.png");
    assert_eq!(attachments[0]["mime"], "image/png");
    assert_eq!(attachments[0]["bytes"], png.len());
    assert_eq!(attachments[1]["mime"], "text/plain");
    assert!(
        !user.to_string().contains(&b64(&png)),
        "no base64 in the log"
    );
    let path = attachments[0]["path"].as_str().unwrap();
    assert!(path.ends_with("-1-shot_one.png"), "{path}");
    assert_eq!(std::fs::read(path).unwrap(), png);
    let text_path = attachments[1]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(text_path).unwrap(), b"fn main() {}");

    // The attachments route serves the stored file under the same token.
    let file = Path::new(text_path).file_name().unwrap().to_str().unwrap();
    let (status, headers, body) = get(addr, &format!("/sessions/{id}/attachments/{file}"), &token);
    assert_eq!(status, 200);
    assert_eq!(body, "fn main() {}");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v.starts_with("text/plain"))
    );
    let png_file = Path::new(path).file_name().unwrap().to_str().unwrap();
    let (status, headers, _) = get(
        addr,
        &format!("/sessions/{id}/attachments/{png_file}"),
        &token,
    );
    assert_eq!(status, 200);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "image/png")
    );
    let (status, _, _) = get(addr, &format!("/sessions/{id}/attachments/{png_file}"), "");
    assert_eq!(status, 401);
}

#[test]
fn the_attachments_route_refuses_traversal_and_unknown_files_with_404() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    for path in [
        format!("/sessions/{id}/attachments/.."),
        format!("/sessions/{id}/attachments/..%2Flog.jsonl"),
        format!("/sessions/{id}/attachments/..%5C..%5Cconfig.toml"),
        format!("/sessions/{id}/attachments/../log.jsonl"),
        "/sessions/../attachments/config.toml".to_string(),
        format!("/sessions/{id}/attachments/nothing.png"),
    ] {
        let (status, _, body) = get(addr, &path, &token);
        assert_eq!(status, 404, "{path}: {body}");
    }
}

#[test]
fn a_refused_attachment_is_a_400_naming_the_file_and_the_reason() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let turns = format!("/sessions/{id}/turns");

    let one = json!({"name": "a.txt", "mime": "text/plain", "data": b64(b"a")});
    let (status, _, body) = post(
        addr,
        &turns,
        &token,
        &json!({"text": "x", "attachments": vec![one; 6]}),
    );
    assert_eq!(status, 400);
    assert!(body.contains("at most 5"), "{body}");

    let (status, _, body) = post(
        addr,
        &turns,
        &token,
        &json!({"text": "x", "attachments": [
            {"name": "bundle.zip", "mime": "application/zip", "data": b64(b"PK\x03\x04")}
        ]}),
    );
    assert_eq!(status, 400);
    assert!(
        body.contains("bundle.zip") && body.contains("not accepted"),
        "{body}"
    );

    let (status, _, body) = post(
        addr,
        &turns,
        &token,
        &json!({"text": "x", "attachments": [
            {"name": "fake.png", "mime": "image/png", "data": b64(b"GIF89a")}
        ]}),
    );
    assert_eq!(status, 400);
    assert!(
        body.contains("fake.png") && body.contains("not a valid image/png"),
        "{body}"
    );

    let big = vec![b'a'; 10 * 1024 * 1024 + 1];
    let (status, _, body) = post(
        addr,
        &turns,
        &token,
        &json!({"text": "x", "attachments": [
            {"name": "huge.log", "mime": "text/plain", "data": b64(&big)}
        ]}),
    );
    assert_eq!(status, 400);
    assert!(
        body.contains("huge.log") && body.contains("10 MB"),
        "{body}"
    );

    // None of the refusals started a turn: the log holds no user item.
    let (_, _, body) = get(addr, &format!("/sessions/{id}"), &token);
    assert!(!body.contains("\"user\""), "{body}");
}

#[test]
fn an_attached_png_reaches_the_provider_as_an_image_and_a_text_file_as_text() {
    let png = png_bytes();
    let data_url = format!("data:image/png;base64,{}", b64(&png));
    let mock_server = MockServer::start();
    let seen = mock_server.mock(|when, then| {
        let data_url = data_url.clone();
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body: Value = serde_json::from_slice(&req.body().to_vec()).unwrap();
                let user = &body["messages"][1];
                user["content"]
                    == json!([
                        {"type": "text", "text": "what is in these?"},
                        {"type": "image_url", "image_url": {"url": data_url}},
                        {"type": "text", "text": "Attached notes.md:\n# Notes\nsquare is red"},
                    ])
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("a red square"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "what is in these?", "attachments": [
            {"name": "square.png", "mime": "image/png", "data": b64(&png)},
            {"name": "notes.md", "mime": "text/markdown", "data": b64(b"# Notes\nsquare is red")},
        ]}),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turn_done(addr, &id, &token);
    seen.assert();
    assert!(
        items
            .iter()
            .any(|i| i["item"] == "assistant" && i.to_string().contains("a red square"))
    );
}

// Rename and delete a session.

fn delete(addr: std::net::SocketAddr, path: &str, token: &str) -> (u16, String) {
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    let (status, _, body) = request(
        addr,
        format!("DELETE {path} HTTP/1.1\r\nHost: x\r\n{auth}\r\n").as_bytes(),
    );
    (status, body)
}

fn row_ids(addr: std::net::SocketAddr, token: &str) -> Vec<Value> {
    let (status, _, body) = get(addr, "/sessions", token);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

/// A renamed title is the row's title from then on: trimmed, kept whole up
/// to 200 characters, and not replaced by the first turn's own text.
#[test]
fn a_rename_sets_the_row_title_and_outlives_the_first_turn() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let rename = format!("/sessions/{id}/rename");

    let (status, _, body) = post(
        addr,
        &rename,
        &token,
        &json!({"title": "  Plan the release  "}),
    );
    assert!((200..300).contains(&status), "{status} {body}");
    assert_eq!(session_row(addr, &id, &token)["title"], "Plan the release");

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "a first message that would otherwise title the row"}),
    );
    assert_eq!(status, 202);
    wait_for_turn_done(addr, &id, &token);
    assert_eq!(session_row(addr, &id, &token)["title"], "Plan the release");

    let longest = "t".repeat(200);
    let (status, _, body) = post(addr, &rename, &token, &json!({"title": longest}));
    assert!((200..300).contains(&status), "{status} {body}");
    assert_eq!(
        session_row(addr, &id, &token)["title"],
        longest,
        "a renamed title is never cut to the derived title's 60 characters"
    );
}

#[test]
fn a_rename_refuses_a_blank_or_long_title_an_unknown_id_and_a_missing_token() {
    let (_guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let rename = format!("/sessions/{id}/rename");

    for body in [
        json!({"title": ""}),
        json!({"title": "   \t "}),
        json!({"title": "t".repeat(201)}),
        json!({"title": "two\nlines"}),
        json!({"title": "carriage\rreturn"}),
        json!({"title": "line\u{2028}separator"}),
        json!({"title": "paragraph\u{2029}separator"}),
        json!({"title": "\u{200B}"}),
        json!({"title": " \u{200D}\u{FEFF} "}),
        json!({"title": "a\ttab"}),
        json!({}),
        json!({"title": 7}),
    ] {
        let (status, _, resp) = post(addr, &rename, &token, &body);
        assert_eq!(status, 400, "{body}: {resp}");
    }
    assert!(session_row(addr, &id, &token)["title"].is_null());

    for path in [
        "/sessions/ses_nope/rename",
        "/sessions/../rename",
        "/sessions/./rename",
        "/sessions/..%2F..%2Fconfig.toml/rename",
    ] {
        let (status, _, resp) = post(addr, path, &token, &json!({"title": "x"}));
        assert_eq!(status, 404, "{path}: {resp}");
    }

    let (status, _, _) = post(addr, &rename, "", &json!({"title": "x"}));
    assert_eq!(status, 401);

    let (status, body) = delete(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 200, "{body}");
    let (status, _, _) = post(addr, &rename, &token, &json!({"title": "x"}));
    assert_eq!(status, 404, "a deleted id cannot be renamed");
}

/// Deleting an idle session removes its row, its whole run folder (the log
/// and the attachments in it) and every terminal it had open.
#[test]
fn a_delete_removes_the_row_the_run_log_the_attachments_and_the_terminals() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("seen"));
    });
    let (guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let keep = new_session(addr, &token);

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "look", "attachments": [
            {"name": "shot.png", "mime": "image/png", "data": b64(&png_bytes())},
        ]}),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turn_done(addr, &id, &token);
    let user = items.iter().find(|i| i["item"] == "user").unwrap();
    let stored = Path::new(user["data"]["attachments"][0]["path"].as_str().unwrap()).to_path_buf();
    let file = stored.file_name().unwrap().to_str().unwrap().to_string();

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/terminals"),
        &token,
        &json!({}),
    );
    assert_eq!(status, 200, "{body}");
    let tid = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _) = delete(addr, &format!("/sessions/{id}"), "");
    assert_eq!(status, 401);

    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let req = format!("GET /events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n");
    events.write_all(req.as_bytes()).unwrap();

    // The stream is subscribed once its `session.list` arrives; a delete
    // sent before that could land first and never reach it.
    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while !sse_frames(&collected)
        .iter()
        .any(|(kind, _)| kind == "session.list")
    {
        assert!(start.elapsed() < POLL_BOUND, "no session.list");
        if let Ok(n) = events.read(&mut buf) {
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }

    let run_dir = guard.home.path().join("runs").join(&id);
    assert!(run_dir.join("log.jsonl").is_file());
    let (status, body) = delete(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"deleted": [id]})
    );

    let start = Instant::now();
    let deleted_frame = |c: &str| {
        sse_frames(c)
            .iter()
            .any(|(kind, data)| kind == "session.deleted" && *data == json!({"id": id}))
    };
    while !deleted_frame(&collected) && start.elapsed() < POLL_BOUND {
        match events.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => {}
        }
    }
    assert!(
        deleted_frame(&collected),
        "no session.deleted frame: {collected}"
    );

    assert!(
        !run_dir.exists(),
        "the run folder is gone: {}",
        run_dir.display()
    );
    assert!(!stored.exists(), "the attachment is gone");
    assert!(row_ids(addr, &token).iter().all(|r| r["id"] != id.as_str()));
    let (status, _, _) = get(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 404);
    let (status, _, _) = get(addr, &format!("/sessions/{id}/attachments/{file}"), &token);
    assert_eq!(status, 404);
    let (status, _, _) = get(addr, &format!("/sessions/{id}/wait?until=idle"), &token);
    assert_eq!(status, 404);
    let (status, _, _) = post(
        addr,
        &format!("/terminals/{tid}/input"),
        &token,
        &json!({"data": b64(b"echo still here\r")}),
    );
    assert_eq!(status, 404, "the session's terminal was closed with it");

    let (status, _) = delete(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 404, "a second delete finds nothing");
    assert!(
        guard
            .home
            .path()
            .join("runs")
            .join(&keep)
            .join("log.jsonl")
            .is_file(),
        "another session is untouched"
    );
}

/// An id is a plain run folder name; anything that would resolve outside
/// one is absent, and nothing on disk moves.
#[test]
fn a_delete_of_an_unknown_or_traversal_id_is_404_and_touches_nothing() {
    let (guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _) = delete(addr, &format!("/sessions/{id}"), "");
    assert_eq!(status, 401, "a delete needs the token");
    for path in [
        "/sessions/ses_nope",
        "/sessions/.",
        "/sessions/..",
        "/sessions/%2E%2E",
        "/sessions/..%2F..",
        "/sessions/..%5C..",
        "/sessions/../runs",
    ] {
        let (status, body) = delete(addr, path, &token);
        assert_eq!(status, 404, "{path}: {body}");
        let (status, body) = delete(addr, &format!("{path}?force=1"), &token);
        assert_eq!(status, 404, "{path}?force=1: {body}");
    }
    assert!(guard.home.path().join("config.toml").is_file());
    assert!(
        guard
            .home
            .path()
            .join("runs")
            .join(&id)
            .join("log.jsonl")
            .is_file()
    );
    assert_eq!(row_ids(addr, &token).len(), 1);
}

/// An id is compared byte for byte with its run folder's name, so an alias
/// the filesystem would resolve to the same folder (another case, a
/// trailing dot, both of which NTFS ignores) is a 404 on rename, delete and
/// wait, and leaves the real session whole.
#[test]
fn a_case_or_trailing_dot_alias_of_an_id_is_404_and_touches_nothing() {
    let (guard, port, token) = start_server("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let upper = id.to_uppercase();
    assert_ne!(upper, id, "a run id carries a hex letter");
    for alias in [upper, format!("{id}."), format!("{id}..")] {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{alias}/rename"),
            &token,
            &json!({"title": "ghost"}),
        );
        assert_eq!(status, 404, "rename {alias}: {body}");
        let (status, body) = delete(addr, &format!("/sessions/{alias}?force=1"), &token);
        assert_eq!(status, 404, "delete {alias}: {body}");
        let (status, _, body) = get(
            addr,
            &format!("/sessions/{alias}/wait?until=idle&timeout=1"),
            &token,
        );
        assert_eq!(status, 404, "wait {alias}: {body}");
    }
    assert!(
        guard
            .home
            .path()
            .join("runs")
            .join(&id)
            .join("log.jsonl")
            .is_file()
    );
    let rows = row_ids(addr, &token);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], id.as_str());
    assert!(rows[0]["title"].is_null());
}

/// A running turn blocks a plain delete; `?force=1` aborts it first, and
/// the aborted turn never writes the folder back afterwards.
#[test]
fn a_delete_while_a_turn_runs_is_409_unless_forced() {
    let model = HeldModel::start(|_| ("late", text_sse("late"), true));
    let (guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "take your time"}),
    );
    assert_eq!(status, 202);
    model.wait_held(1);

    let run_dir = guard.home.path().join("runs").join(&id);
    let (status, body) = delete(addr, &format!("/sessions/{id}"), &token);
    assert_eq!(status, 409, "{body}");
    assert!(run_dir.join("log.jsonl").is_file());

    let (status, body) = delete(addr, &format!("/sessions/{id}?force=1"), &token);
    assert!((200..300).contains(&status), "{status} {body}");
    // The turn's reply goes out now; a write back would land within this.
    model.release();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!run_dir.exists(), "the aborted turn wrote the folder back");
    assert!(row_ids(addr, &token).iter().all(|r| r["id"] != id.as_str()));
}

/// Deleting a parent deletes its child agent with it: no row points at the
/// parent afterwards, the child's folder is gone, and the body lists the
/// parent first.
#[test]
fn a_deleted_parent_leaves_no_child_row_pointing_at_it() {
    let mock_server = MockServer::start();
    let marker = "CHILD_TASK_MARKER_S1";
    let mut m1 = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "spawn_agent", &json!({"task": marker})));
    });
    let (guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let parent = new_session(addr, &token);
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent}/turns"),
        &token,
        &json!({"text": "spawn a helper"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &parent, &token);
    m1.delete();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes(marker);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("child done"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    wait_for_turn_done(addr, &parent, &token);
    let child = row_ids(addr, &token)
        .into_iter()
        .find(|r| r["parent"] == parent.as_str())
        .expect("a child row")["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, body) = delete(addr, &format!("/sessions/{parent}"), &token);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"deleted": [parent, child]})
    );

    let rows = row_ids(addr, &token);
    assert!(
        rows.iter()
            .all(|r| r["parent"] != parent.as_str() && r["id"] != child.as_str()),
        "{rows:?}"
    );
    assert!(
        !guard.home.path().join("runs").join(&child).exists(),
        "a deleted child leaves no folder"
    );
}

/// A parent whose own turn is over but whose background child still runs
/// is busy: a plain delete is a 409, a forced one stops the child too.
#[test]
fn a_delete_is_409_while_only_a_child_runs_unless_forced() {
    const MARKER: &str = "CHILD_TASK_MARKER_S1_BG";
    // The child's model call is held until the test releases it, so the
    // child still runs at every check however slow the machine is.
    let model = HeldModel::start(|body| {
        if body.contains("\"role\":\"tool\"") {
            ("parent", text_sse("parent done"), false)
        } else if body.contains(MARKER) {
            ("child", text_sse("child done late"), true)
        } else {
            (
                "spawn",
                tool_call_sse(
                    "t1",
                    "spawn_agent",
                    &json!({"task": MARKER, "background": true}),
                ),
                false,
            )
        }
    });
    let (guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let parent = new_session(addr, &token);
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent}/turns"),
        &token,
        &json!({"text": "spawn a slow helper"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &parent, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    wait_for_turn_done(addr, &parent, &token);
    model.wait_held(1);
    let child = row_ids(addr, &token)
        .into_iter()
        .find(|r| r["parent"] == parent.as_str())
        .expect("a child row");
    assert_eq!(child["running"], true, "{child}");
    assert_eq!(session_row(addr, &parent, &token)["running"], false);
    let child = child["id"].as_str().unwrap().to_string();

    let (status, body) = delete(addr, &format!("/sessions/{parent}"), &token);
    assert_eq!(status, 409, "{body}");
    assert!(
        guard
            .home
            .path()
            .join("runs")
            .join(&parent)
            .join("log.jsonl")
            .is_file()
    );

    let (status, body) = delete(addr, &format!("/sessions/{parent}?force=1"), &token);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"deleted": [parent, child]})
    );
    // The child's reply goes out now; a write back would land within this.
    model.release();
    std::thread::sleep(Duration::from_millis(1500));
    let runs = guard.home.path().join("runs");
    assert!(!runs.join(&parent).exists(), "the parent folder came back");
    assert!(
        !runs.join(&child).exists(),
        "the child wrote its folder back"
    );
    assert!(row_ids(addr, &token).is_empty());
}

// Fork a session.
//
// `POST /sessions/{id}/fork {at_item?}` makes a new top level session whose
// log is the source's log (the array `GET /sessions/{id}` returns, header at
// index 0) copied up to and including `at_item`, or whole without it, then
// one `fork` item `{source, at_item}` naming where it came from. The new row
// is titled `Fork of <title>`, keeps the source's cwd and capability, and has
// no parent. The fork's next turn rebuilds its context from the copied items
// alone, and neither log ever sees the other's later turns.

fn log_items(addr: std::net::SocketAddr, id: &str, token: &str) -> Vec<Value> {
    let (status, _, body) = get(addr, &format!("/sessions/{id}"), token);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

/// Polls until the session's log carries `n` `turn.done` items.
/// Polls until the session logged `n` `turn.done` items and its row's
/// `running` cleared: the flag clears a moment after `turn.done` is logged,
/// and a fork or turn posted in that gap is a 409.
fn wait_for_turns(addr: std::net::SocketAddr, id: &str, token: &str, n: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let items = log_items(addr, id, token);
        if items.iter().filter(|it| it["item"] == "turn.done").count() >= n
            && session_row(addr, id, token)["running"] != true
        {
            return items;
        }
        if start.elapsed() > POLL_BOUND {
            panic!("turn {n} never finished: {items:?}");
        }
        std::thread::sleep(POLL_EVERY);
    }
}

fn turn(addr: std::net::SocketAddr, id: &str, token: &str, text: &str, n: usize) -> Vec<Value> {
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        token,
        &json!({"text": text}),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_turns(addr, id, token, n)
}

fn fork(addr: std::net::SocketAddr, id: &str, token: &str, body: &Value) -> String {
    let (status, _, resp) = post(addr, &format!("/sessions/{id}/fork"), token, body);
    assert_eq!(status, 200, "{resp}");
    let fork = serde_json::from_str::<Value>(&resp).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(fork, id, "a fork is a new session id");
    fork
}

/// The fork's log minus its own header: the copied items, then the marker.
fn assert_copied(fork_items: &[Value], copied: &[Value], source: &str) {
    let body = &fork_items[1..];
    assert!(
        body.len() > copied.len(),
        "the fork carries no marker: {body:?}"
    );
    assert_eq!(
        &body[..copied.len()],
        copied,
        "the fork replays the source's items verbatim up to the fork point"
    );
    let marker = &body[copied.len()];
    assert_eq!(marker["item"], "fork", "{marker}");
    assert_eq!(marker["data"]["source"], source, "{marker}");
}

#[test]
fn a_fork_at_an_index_copies_the_log_up_to_it_and_its_next_turn_sees_only_that_history() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("first question")
            .body_excludes("second question")
            .body_excludes("fork question");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("first answer"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("second question");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("second answer"));
    });
    // Only a request carrying the copied first exchange and nothing after
    // it answers the fork's turn.
    let on_fork = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("fork question")
            .body_includes("first question")
            .body_includes("first answer")
            .body_excludes("second question")
            .body_excludes("second answer");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("fork answer"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    turn(addr, &id, &token, "first question", 1);
    let source = turn(addr, &id, &token, "second question", 2);
    let source_row = session_row(addr, &id, &token);
    let at = source
        .iter()
        .position(|it| it["item"] == "turn.done")
        .unwrap();

    let forked = fork(addr, &id, &token, &json!({"at_item": at}));
    assert_copied(&log_items(addr, &forked, &token), &source[1..=at], &id);
    let row = session_row(addr, &forked, &token);
    assert_eq!(
        row["title"],
        format!("Fork of {}", source_row["title"].as_str().unwrap()),
        "{row}"
    );
    assert_eq!(row["cwd"], source_row["cwd"], "{row}");
    assert_eq!(row["capability"], source_row["capability"], "{row}");
    assert_eq!(row["kind"], "session", "{row}");
    assert!(row["parent"].is_null(), "{row}");

    let items = turn(addr, &forked, &token, "fork question", 2);
    assert_eq!(
        on_fork.calls(),
        1,
        "the fork's turn must send the first exchange and nothing past the fork point: {items:?}"
    );
    assert!(
        Value::Array(items).to_string().contains("fork answer"),
        "the fork's turn finished on the fork's own answer"
    );
    assert_eq!(
        log_items(addr, &id, &token),
        source,
        "a turn on the fork never touches the source log"
    );
    assert_eq!(session_row(addr, &id, &token)["turns"], source_row["turns"]);
}

#[test]
fn a_whole_fork_replays_the_source_and_the_two_logs_then_diverge_apart() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let source = turn(addr, &id, &token, "only question", 1);

    let forked = fork(addr, &id, &token, &json!({}));
    let fork_log = log_items(addr, &forked, &token);
    assert_copied(&fork_log, &source[1..], &id);
    assert_eq!(
        fork_log[0]["id"],
        forked.as_str(),
        "the header is the fork's own"
    );
    let (source_row, fork_row) = (
        session_row(addr, &id, &token),
        session_row(addr, &forked, &token),
    );
    assert_eq!(
        fork_row["model"], source_row["model"],
        "the same route: {fork_row}"
    );
    assert_eq!(fork_row["effort"], source_row["effort"], "{fork_row}");
    assert_ne!(source_row["tokens"], 0, "{source_row}");
    assert_eq!(
        fork_row["tokens"], 0,
        "the copied usage was paid by the source: {fork_row}"
    );

    turn(addr, &id, &token, "a later source question", 2);
    assert_eq!(
        log_items(addr, &forked, &token),
        fork_log,
        "a turn on the source never touches the fork"
    );

    // A cut at the header still takes the `session` item, so the fork
    // keeps the source's cwd and tools, then the marker.
    let empty = fork(addr, &id, &token, &json!({"at_item": 0}));
    let items = log_items(addr, &empty, &token);
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[1]["item"], "session");
    assert_eq!(items[2]["item"], "fork");
    assert_eq!(items[2]["data"]["at_item"], 0);

    // One past the last item of the log as it stands now, after the
    // source's second turn.
    let past = log_items(addr, &id, &token).len();
    for bad in [
        json!({"at_item": past}),
        json!({"at_item": -1}),
        json!({"at_item": "3"}),
        json!([]),
        json!(5),
        json!("x"),
        Value::Null,
    ] {
        let (status, _, body) = post(addr, &format!("/sessions/{id}/fork"), &token, &bad);
        assert_eq!(status, 400, "{bad}: {body}");
    }
    for unknown in ["ses_nope", "..", "..%2F..%2Fconfig.toml"] {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{unknown}/fork"),
            &token,
            &json!({}),
        );
        assert_eq!(status, 404, "{unknown}: {body}");
    }
    let (status, _, _) = post(addr, &format!("/sessions/{id}/fork"), "", &json!({}));
    assert_eq!(status, 401);
}

/// A stand-in `claude` on the claude_code route: every call appends
/// `---CALL---`, then its argv, one argument per line, then `---STDIN---` and
/// the prompt its stdin carried, to `argv.log`, and
/// answers `ok` under a session id that is new per call (`cli-1`, `cli-2`,
/// ...), so a test can tell which CLI session each turn resumed. It reads
/// only its first stream-json line, as the real CLI answers without waiting
/// for stdin to close. A prompt holding `SLOWLY` keeps the call running a
/// second after its stdin is logged, long enough for a test to act while
/// the CLI runs, and never reads a steer. One holding `STEERABLE` runs a
/// `Bash` call, then waits for the next stdin line and echoes it back as
/// the real CLI does with `--replay-user-messages`, before its answer.
#[cfg(unix)]
fn start_server_with_fake_claude() -> (ServerGuard, u16, String, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    let log = home.path().join("argv.log");
    let script = home.path().join("fake_claude.sh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
touch '{log}'
n=$(( $(grep -c '^---CALL---$' '{log}') + 1 ))
echo '---CALL---' >> '{log}'
for a in "$@"; do printf '%s\n' "$a" >> '{log}'; done
echo '---STDIN---' >> '{log}'
IFS= read -r line
printf '%s\n' "$line" > '{log}.in.'"$n"
cat '{log}.in.'"$n" >> '{log}'
if grep -q SLOWLY '{log}.in.'"$n"; then sleep 1; fi
printf '{{"type":"system","subtype":"init","session_id":"cli-%s"}}\n' "$n"
if grep -q STEERABLE '{log}.in.'"$n"; then
  printf '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"b1","name":"Bash","input":{{"command":"ls"}}}}]}}}}\n'
  printf '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"b1","content":"a.txt"}}]}}}}\n'
  IFS= read -r steer
  printf '%s\n' "$steer" | sed 's/}}$/,"isReplay":true}}/'
fi
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-%s","result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}\n' "$n"
"#,
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.claude_code]
            binary = "{}"

            [routes.default]
            candidates = [{{ provider = "claude_code", model = "claude-test" }}]
            "#,
            script.display()
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token, log)
}

/// Every fake `claude` call so far, one block per call: its argv lines, the
/// `---STDIN---` line, then its prompt's lines.
#[cfg(unix)]
fn cli_calls(log: &Path) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.split("---CALL---\n")
        .skip(1)
        .map(|call| call.lines().map(str::to_string).collect())
        .collect()
}

/// A call's argv, without the prompt its stdin carried.
#[cfg(unix)]
fn argv(call: &[String]) -> &[String] {
    let end = call
        .iter()
        .position(|a| a == "---STDIN---")
        .unwrap_or(call.len());
    &call[..end]
}

/// The prompt a call's stdin carried: the text of its stream-json user
/// line.
#[cfg(unix)]
fn prompt(call: &[String]) -> String {
    let start = call
        .iter()
        .position(|a| a == "---STDIN---")
        .map_or(call.len(), |i| i + 1);
    call[start..]
        .iter()
        .map(|l| {
            let line: Value = serde_json::from_str(l).expect("a stream-json user line");
            line["message"]["content"].as_str().unwrap().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The session id a call resumed, or `None` for a fresh CLI session.
#[cfg(unix)]
fn resumed(call: &[String]) -> Option<&str> {
    let call = argv(call);
    let at = call.iter().position(|a| a == "--resume")?;
    call.get(at + 1).map(String::as_str)
}

/// On the claude_code route a fork never continues the source's CLI
/// session: a fork, whole or at an index, always starts a fresh CLI session
/// seeded with the copied history (never the CLI's `--fork-session`, since
/// the source's CLI session grows past the fork point), the source keeps
/// resuming its own session, and the fork's next turn resumes the fork's own.
#[cfg(unix)]
#[test]
fn a_claude_code_fork_never_shares_the_source_cli_session() {
    let (_guard, port, token, log) = start_server_with_fake_claude();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    turn(addr, &id, &token, "alpha question", 1);
    let calls = cli_calls(&log);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(resumed(&calls[0]), None);

    let whole = fork(addr, &id, &token, &json!({}));
    turn(addr, &whole, &token, "fork question", 2);
    let call = &cli_calls(&log)[1];
    assert_eq!(
        resumed(call),
        None,
        "a fork starts a fresh CLI session: {call:?}"
    );
    assert!(
        !argv(call).iter().any(|a| a == "--fork-session"),
        "{call:?}"
    );
    assert!(
        prompt(call).contains("alpha question"),
        "a fresh CLI session is seeded with the copied history: {call:?}"
    );

    let source = turn(addr, &id, &token, "beta question", 2);
    assert_eq!(
        resumed(&cli_calls(&log)[2]),
        Some("cli-1"),
        "the source still resumes its own CLI session"
    );
    turn(addr, &whole, &token, "second fork question", 3);
    assert_eq!(
        resumed(&cli_calls(&log)[3]),
        Some("cli-2"),
        "the fork's next turn resumes the fork's own CLI session"
    );

    let at = source
        .iter()
        .position(|it| it["item"] == "turn.done")
        .unwrap();
    let partial = fork(addr, &id, &token, &json!({"at_item": at}));
    turn(addr, &partial, &token, "partial question", 2);
    let call = &cli_calls(&log)[4];
    assert_eq!(
        resumed(call),
        None,
        "a fork at an index cannot resume any CLI session: {call:?}"
    );
    let prompt = prompt(call);
    assert!(prompt.contains("alpha question"), "{call:?}");
    assert!(!prompt.contains("beta question"), "{call:?}");
}

/// A fork's first claude_code turn seeds a fresh CLI session with the whole
/// copied history, often past Windows' 32767-character command line and
/// Linux's 128 KiB per argument: it goes to the CLI on stdin, the command
/// line stays short, and the turn answers.
#[cfg(unix)]
#[test]
fn a_claude_code_fork_of_a_long_history_sends_it_on_stdin() {
    let (_guard, port, token, log) = start_server_with_fake_claude();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let long = format!(
        "{}end of the pasted file",
        "let port = 8080;\n".repeat(9_000)
    );
    assert!(long.len() > 140_000);
    turn(addr, &id, &token, &long, 1);

    let fork_id = fork(addr, &id, &token, &json!({}));
    let items = turn(addr, &fork_id, &token, "what port?", 2);
    let call = &cli_calls(&log)[1];
    assert_eq!(resumed(call), None, "{:?}", argv(call));
    let argv_len: usize = argv(call).iter().map(|a| a.len() + 1).sum();
    assert!(
        argv_len < 8_192,
        "argv is {argv_len} bytes: {:?}",
        argv(call)
    );
    let sent = prompt(call);
    assert!(sent.contains("end of the pasted file") && sent.contains("what port?"));
    assert!(
        !items.iter().any(|it| it["item"] == "error"),
        "the fork's turn failed: {:?}",
        items
            .iter()
            .filter(|it| it["item"] == "error")
            .collect::<Vec<_>>()
    );
    assert_eq!(
        items.iter().filter(|it| it["item"] == "assistant").count(),
        2
    );
}

/// While the source runs a turn, a fork is taken only before that turn's
/// `user` item: its `run_command` is still running in the cwd the fork
/// shares, and no closing result the fork could write for it would be true.
/// Once the turn ends the whole log forks, with every call settled.
#[cfg(unix)]
#[test]
fn a_fork_of_a_running_turn_is_refused_past_its_message_and_taken_before_it() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_excludes("slow question");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("first answer"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("slow question")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "c1",
                "run_command",
                &json!({"command": ["sleep", "2"]}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("slow question")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("slept"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap(), "tools": ["run_command"]}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    turn(addr, &id, &token, "first question", 1);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "slow question", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    let items = loop {
        let items = log_items(addr, &id, &token);
        if items.iter().any(|it| it["item"] == "tool.call") {
            break items;
        }
        assert!(start.elapsed() < POLL_BOUND, "{items:?}");
        std::thread::sleep(POLL_EVERY);
    };
    let asked = items.iter().rposition(|it| it["item"] == "user").unwrap();
    for body in [
        json!({}),
        json!({"at_item": asked}),
        json!({"at_item": items.len() - 1}),
    ] {
        let (status, _, resp) = post(addr, &format!("/sessions/{id}/fork"), &token, &body);
        assert_eq!(status, 409, "{body}: {resp}");
    }
    let before = fork(addr, &id, &token, &json!({"at_item": asked - 1}));
    let before_log = log_items(addr, &before, &token);
    assert_copied(&before_log, &items[1..asked], &id);
    assert!(
        !Value::Array(before_log)
            .to_string()
            .contains("slow question"),
        "a fork before the running turn copies none of it"
    );

    let done = wait_for_turns(addr, &id, &token, 2);
    let whole = fork(addr, &id, &token, &json!({}));
    let whole_log = log_items(addr, &whole, &token);
    assert_copied(&whole_log, &done[1..], &id);
    assert_eq!(
        whole_log.len(),
        done.len() + 1,
        "every call settled, none closed by the fork"
    );
}

/// Runs one `run_command` turn (`tools: ["run_command"]`, mode
/// `bypassPermissions` so nothing parks) and returns the logged
/// `tool.call` and `tool.result` data, the two items a client draws the
/// exec card from.
fn exec_turn(unix: &[&str], windows: &[&str]) -> (Value, Value) {
    exec_turn_in("bypassPermissions", unix, windows)
}

/// `exec_turn` under `mode`; under `default` the call parks (`run_command`
/// is not a reader), is allowed through `POST /decisions`, and re-runs on
/// `resume_turn`'s path instead of the loop's.
fn exec_turn_in(mode: &str, unix: &[&str], windows: &[&str]) -> (Value, Value) {
    let argv = if cfg!(windows) { windows } else { unix };
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "run_command",
                &json!({"command": argv}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ran it"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap(), "tools": ["run_command"]}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "run it", "mode": mode}),
    );
    assert_eq!(status, 202, "{body}");
    if mode == "default" {
        let tool_call_id = wait_for_approval(addr, &id, &token);
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/decisions"),
            &token,
            &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
        );
        assert_eq!(status, 204, "{body}");
    }
    let start = Instant::now();
    let items = loop {
        let items = wait_for_turn_done(addr, &id, &token);
        if items.iter().any(|it| it["item"] == "tool.result") {
            break items;
        }
        assert!(start.elapsed() < POLL_BOUND, "no tool.result");
        std::thread::sleep(POLL_EVERY);
    };
    let find = |kind: &str| {
        items
            .iter()
            .find(|it| it["item"] == kind)
            .unwrap_or_else(|| panic!("no {kind} in {items:?}"))["data"]
            .clone()
    };
    (find("tool.call"), find("tool.result"))
}

/// The logged output as a reader sees it: plain text lines, never a JSON
/// dump of `{exit_code, stdout, stderr}` (a card must not show raw JSON).
fn output_lines(result: &Value) -> Vec<String> {
    let content = result["content"]
        .as_str()
        .unwrap_or_else(|| panic!("content is text: {result}"));
    assert!(
        !content.trim_start().starts_with('{') && !content.starts_with('"'),
        "content is the command's output, not a JSON dump: {content:.200}"
    );
    content.lines().map(|l| l.trim_end().to_string()).collect()
}

#[test]
fn a_command_exiting_127_logs_a_failed_result_with_its_exit_code_output_and_timing() {
    let (call, result) = exec_turn(
        &["sh", "-c", "echo out; echo err >&2; exit 127"],
        &["cmd", "/C", "echo out& echo err 1>&2& exit 127"],
    );
    assert_eq!(
        result["is_error"], true,
        "a nonzero exit is a failed call: {result}"
    );
    assert_eq!(result["exit_code"], 127, "{result}");
    let lines = output_lines(&result);
    assert!(lines.iter().any(|l| l == "out"), "stdout kept: {lines:?}");
    assert!(lines.iter().any(|l| l == "err"), "stderr kept: {lines:?}");
    let (start, end) = (call["ts"].as_u64().unwrap(), result["ts"].as_u64().unwrap());
    assert!(end >= start, "a duration reads off the ts pair");
}

#[test]
fn a_three_line_success_logs_exit_code_zero_and_its_lines() {
    let (_, result) = exec_turn(
        &["sh", "-c", "printf 'line 1\\nline 2\\nline 3\\n'"],
        &["cmd", "/C", "echo line 1& echo line 2& echo line 3"],
    );
    assert_eq!(result["is_error"], false, "{result}");
    assert_eq!(result["exit_code"], 0, "{result}");
    let lines = output_lines(&result);
    for want in ["line 1", "line 2", "line 3"] {
        assert!(lines.iter().any(|l| l == want), "{want} in {lines:?}");
    }
}

#[test]
fn a_five_thousand_line_output_keeps_its_first_and_last_lines_as_text() {
    let (_, result) = exec_turn(
        &["sh", "-c", "seq -f 'line %g' 1 5000"],
        &["cmd", "/C", "for /L %i in (1,1,5000) do @echo line %i"],
    );
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(
        result.get("total_lines").is_none(),
        "the banner alone names the dropped lines: {result:.200}"
    );
    let lines = output_lines(&result);
    // The banner line ends with the note naming the
    // file the whole output was spilled to.
    assert!(
        lines.iter().any(|l| l.contains(" lines dropped) [... ")
            && l.contains("bytes dropped; the whole output is at ")
            && l.ends_with(".txt]")),
        "the banner stands in for the middle and names the spilled file"
    );
    assert!(
        result["spilled"]["bytes"]
            .as_u64()
            .is_some_and(|n| n > 16 * 1024),
        "{result:.300}"
    );
    for want in ["line 1", "line 5", "line 4996", "line 5000"] {
        assert!(
            lines.iter().any(|l| l == want),
            "head and tail survive any truncation: {want} missing"
        );
    }
}

/// The path most real calls take: `default` mode parks `run_command`, the
/// allow re-runs it through `resume_turn`, and that writer logs the same
/// shape the loop does (failure, exit code, plain text, the cap).
#[test]
fn an_approved_command_logs_its_exit_code_and_plain_text_like_the_loop() {
    let (_, result) = exec_turn_in(
        "default",
        &["sh", "-c", "echo out; exit 127"],
        &["cmd", "/C", "echo out& exit 127"],
    );
    assert_eq!(result["is_error"], true, "{result}");
    assert_eq!(result["exit_code"], 127, "{result}");
    let lines = output_lines(&result);
    assert_eq!(lines.first().map(String::as_str), Some("Exit code 127"));
    assert!(lines.iter().any(|l| l == "out"), "{lines:?}");

    let (_, result) = exec_turn_in(
        "default",
        &["sh", "-c", "seq -f 'line %g' 1 5000"],
        &["cmd", "/C", "for /L %i in (1,1,5000) do @echo line %i"],
    );
    let content = result["content"].as_str().unwrap();
    assert!(content.len() < 20 * 1024, "{}", content.len());
    let lines = output_lines(&result);
    assert!(lines.iter().any(|l| l == "line 1") && lines.iter().any(|l| l == "line 5000"));
}

/// One line over the 16 KiB cap (a minified bundle) is cut inside the line,
/// head and tail kept around the banner, never reduced to the banner alone.
#[test]
fn a_single_line_over_the_cap_keeps_its_head_and_tail() {
    let (_, result) = exec_turn(
        &["sh", "-c", "printf 'x%.0s' $(seq 1 20000)"],
        &[
            "powershell",
            "-NoProfile",
            "-Command",
            "[Console]::Write('x' * 20000)",
        ],
    );
    assert_eq!(
        (&result["exit_code"], &result["is_error"]),
        (&json!(0), &json!(false))
    );
    let lines = output_lines(&result);
    assert_eq!(lines.len(), 3, "head, banner, tail: {:.200?}", lines);
    assert!(lines[0].len() > 7000 && lines[0].bytes().all(|b| b == b'x'));
    assert!(lines[1].starts_with("Warning: truncated output (original size: 20000 bytes"));
    assert!(lines[2].len() > 7000 && lines[2].bytes().all(|b| b == b'x'));
}

// Subagent types from `.claude/agents`. The fixture is two agent
// files in Claude Code's own format: a project one whose frontmatter `name`
// differs from its file name, narrowed to two tools with a `haiku` model
// hint, and a user one with no tools line and an `opus` hint no candidate of
// the route carries. The route's first candidate is its default.

const AGENTS_ROUTE: &str = r#"[
    { provider = "local", model = "claude-sonnet-test" },
    { provider = "local", model = "claude-haiku-test" },
]"#;

/// `start_server` with `AGENTS_ROUTE` as the default route, and the two agent
/// files: `<cwd>/.claude/agents/code-reviewer.md` and the user level
/// `<OMNIX_USER_HOME>/.claude/agents/scout.md`.
fn start_server_with_agents(local_base_url: &str, cwd: &Path) -> (ServerGuard, u16, String) {
    start_server_with_agents_on(local_base_url, cwd, AGENTS_ROUTE)
}

/// `start_server_with_agents` on another default route.
fn start_server_with_agents_on(
    local_base_url: &str,
    cwd: &Path,
    route: &str,
) -> (ServerGuard, u16, String) {
    start_server_with_agents_and(local_base_url, cwd, route, "")
}

/// `start_server_with_agents_on` with `extra` appended to its config, and
/// an `openai` key set, so a route there may name that provider too.
fn start_server_with_agents_and(
    local_base_url: &str,
    cwd: &Path,
    route: &str,
    extra: &str,
) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    let user_home = std::path::PathBuf::from(std::env::var("OMNIX_USER_HOME").unwrap());
    let user_agents = user_home.join(".claude").join("agents");
    std::fs::create_dir_all(&user_agents).unwrap();
    std::fs::write(
        user_agents.join("scout.md"),
        "---\nname: scout\ndescription: Scouts the repo layout\nmodel: opus\npermissionMode: plan\n---\nSCOUT_SYSTEM_PROMPT You map the repository.\n",
    )
    .unwrap();
    let project_agents = cwd.join(".claude").join("agents");
    std::fs::create_dir_all(&project_agents).unwrap();
    std::fs::write(
        project_agents.join("code-reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews staged diffs for bugs\nmodel: haiku\neffort: medium\ntools: Read, Grep\n---\nREVIEWER_SYSTEM_PROMPT You review diffs.\n",
    )
    .unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{local_base_url}\"\n\n[routes.default]\ncandidates = {route}\n{extra}"
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_OPENAI_API_KEY", "test-key")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

/// A parent session in `cwd` whose first request calls `spawn_agent` with
/// `input`, allowed when it parks; its resume answers `parent done`. The
/// caller registers the child's own mock first. Returns the parent's id and
/// its finished log.
fn spawn_from_a_parent(
    mock_server: &MockServer,
    addr: std::net::SocketAddr,
    token: &str,
    cwd: &Path,
    input: &Value,
) -> (String, Vec<Value>) {
    spawn_from_a_parent_with(mock_server, addr, token, cwd, input, &[])
}

/// `spawn_from_a_parent` from a parent session offered `tools`.
fn spawn_from_a_parent_with(
    mock_server: &MockServer,
    addr: std::net::SocketAddr,
    token: &str,
    cwd: &Path,
    input: &Value,
    tools: &[&str],
) -> (String, Vec<Value>) {
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "spawn_agent", input));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let (status, _, body) = post(
        addr,
        "/sessions",
        token,
        &json!({"capability": "default", "cwd": cwd.to_str().unwrap(), "tools": tools}),
    );
    assert_eq!(status, 200, "{body}");
    let parent_id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent_id}/turns"),
        token,
        &json!({"text": "please spawn a helper"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &parent_id, token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent_id}/decisions"),
        token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    let items = wait_for_turn_done(addr, &parent_id, token);
    (parent_id, items)
}

/// The child session a successful `spawn_agent` result names.
fn spawned_child(items: &[Value]) -> String {
    let result = spawn_result(items);
    // An own tool's object result is logged as the object.
    let content = &result["content"];
    assert!(content.is_object(), "the spawn failed: {result:?}");
    content["child_id"].as_str().unwrap().to_string()
}

/// A child's `session` item's `agent`, as `GET /sessions/{id}` returns it.
fn child_agent_item(addr: std::net::SocketAddr, child_id: &str, token: &str) -> Value {
    let (status, _, body) = get(addr, &format!("/sessions/{child_id}"), token);
    assert_eq!(status, 200, "{body}");
    let items: Value = serde_json::from_str(&body).unwrap();
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item"] == "session")
        .unwrap_or_else(|| panic!("no session item: {body}"))["data"]["agent"]
        .clone()
}

/// The `spawn_agent` call's own result on the parent's log.
fn spawn_result(items: &[Value]) -> Value {
    items
        .iter()
        .find(|it| it["item"] == "tool.result" && it["data"]["id"] == "t1")
        .unwrap_or_else(|| panic!("no tool.result for the spawn_agent call: {items:?}"))["data"]
        .clone()
}

/// The model sees every agent type, project and user level, listed in the
/// `spawn_agent` description as Claude Code's Agent tool lists them, and a
/// `subagent_type` field in its schema.
#[test]
fn spawn_agent_lists_the_project_and_user_agent_types_in_its_description() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let listed = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("- reviewer: Reviews staged diffs for bugs")
            .body_includes("- scout: Scouts the repo layout")
            .body_includes("\"subagent_type\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("seen"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = {
        let (status, _, body) = post(
            addr,
            "/sessions",
            &token,
            &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "which agents can you spawn?"}),
    );
    assert_eq!(status, 202);
    let items = wait_for_turn_done(addr, &id, &token);
    assert_eq!(
        listed.calls(),
        1,
        "the request never listed both agent types: {items:?}"
    );
}

/// `subagent_type: "reviewer"` runs the child on the agent file's own system
/// prompt, only the tools its `tools` line names (Claude Code names mapped to
/// Omnix's, no spawn_agent of its own), and the route candidate its `haiku`
/// hint names instead of the route default.
#[test]
fn a_typed_spawn_applies_the_agents_prompt_tools_and_model() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let child = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_REVIEW")
            .body_includes("REVIEWER_SYSTEM_PROMPT")
            .body_includes("claude-haiku-test")
            .body_includes("\"read_file\"")
            .body_includes("\"grep_files\"")
            .body_excludes("\"apply_patch\"")
            .body_excludes("\"run_command\"")
            .body_excludes("\"spawn_agent\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("reviewer says lgtm"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_REVIEW", "subagent_type": "reviewer"}),
    );
    assert_eq!(
        child.calls(),
        1,
        "the child's request missed the reviewer's prompt, tools or model: {items:?}"
    );
    let result = spawn_result(&items);
    assert_eq!(result["is_error"], false, "{result:?}");
    assert!(
        result["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("reviewer says lgtm")),
        "{result:?}"
    );
    let child_id = spawned_child(&items);
    let agent = child_agent_item(addr, &child_id, &token);
    assert_eq!(agent["resolved_model"], "claude-haiku-test", "{agent}");
    assert!(agent.get("note").is_none(), "{agent}");
    // The row names the type. The agent's `medium` effort is not put on a
    // `local` candidate, whose provider takes no effort level (an `openai`
    // one gets it: `an_agents_effort_is_clamped_...`).
    let row = session_row(addr, &child_id, &token);
    assert!(row["effort"].is_null(), "{row}");
    assert_eq!(row["agent"], "reviewer", "{row}");
}

/// A model hint no candidate of the route carries (`opus`) is not an error:
/// the child runs on the route default, with a note naming the hint on its
/// own log.
#[test]
fn an_unknown_model_hint_falls_back_to_the_route_default_with_a_note() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let child = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_SCOUT")
            .body_includes("SCOUT_SYSTEM_PROMPT")
            .body_includes("claude-sonnet-test");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("scout mapped it"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_SCOUT", "subagent_type": "scout"}),
    );
    assert_eq!(
        child.calls(),
        1,
        "the child did not run on the route default: {items:?}"
    );
    let result = spawn_result(&items);
    assert_eq!(result["is_error"], false, "{result:?}");
    let child_id = spawned_child(&items);
    let agent = child_agent_item(addr, &child_id, &token);
    let note = agent["note"]
        .as_str()
        .unwrap_or_else(|| panic!("the unmatched hint left no note: {agent}"));
    // Plain sentences for a person, one per line, no markdown.
    assert_eq!(
        note,
        "Agent scout asks for opus, which the default route does not offer, so it runs on claude-sonnet-test.\n\
         Agent scout sets permissionMode, which the default route does not apply.",
    );
    assert!(agent.get("resolved_model").is_none(), "{agent}");
}

/// A model hint is a preference, not a pin: when the candidate it names
/// cannot answer (here its provider is not registered, as when the `claude`
/// CLI is not installed), the child's turn falls over to the route's next
/// candidate, as an untyped turn would, instead of ending in an error.
#[test]
fn a_hinted_candidate_that_cannot_answer_falls_over_to_the_next_one() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let child = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_FALLOVER")
            .body_includes("REVIEWER_SYSTEM_PROMPT")
            .body_includes("claude-sonnet-test");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("answered on the next candidate"));
    });
    let route = r#"[
    { provider = "local", model = "claude-sonnet-test" },
    { provider = "codex", model = "claude-haiku-test" },
]"#;
    let (_guard, port, token) =
        start_server_with_agents_on(&mock_server.base_url(), cwd.path(), route);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_FALLOVER", "subagent_type": "reviewer"}),
    );
    assert_eq!(child.calls(), 1, "the child never fell over: {items:?}");
    let child_id = spawned_child(&items);
    assert_eq!(
        child_agent_item(addr, &child_id, &token)["resolved_model"],
        "claude-haiku-test"
    );
    let result = spawn_result(&items);
    assert!(
        result["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("answered on the next candidate")),
        "{result:?}"
    );
}

/// On a route that carries the `claude` CLI, a file the CLI reads itself
/// (here the user level scout) keeps its claude only fields there, so the
/// note says they apply only while the CLI answers, never that they are
/// dropped.
#[test]
fn a_cli_read_agents_fields_are_noted_only_for_the_candidates_that_drop_them() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_SCOUT_CLI");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("mapped"));
    });
    let route = r#"[
    { provider = "claude_code", model = "claude-opus-test" },
    { provider = "local", model = "claude-sonnet-test" },
]"#;
    let (_guard, port, token) =
        start_server_with_agents_on(&mock_server.base_url(), cwd.path(), route);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_SCOUT_CLI", "subagent_type": "scout"}),
    );
    let agent = child_agent_item(addr, &spawned_child(&items), &token);
    assert_eq!(agent["resolved_model"], "claude-opus-test", "{agent}");
    assert_eq!(
        agent["note"],
        "Agent scout sets permissionMode, which applies only while the claude CLI answers.",
    );
}

/// A parent offered `run_command` offers it to its child, and an agent whose
/// `tools` list Bash keeps it, as a Claude Code subagent listing Bash has
/// Bash; one whose list leaves Bash out still loses it.
#[test]
fn a_typed_child_listing_bash_gets_run_command_from_a_parent_that_has_it() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let child = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_GATES")
            .body_includes("\"run_command\"")
            .body_includes("\"read_file\"")
            .body_excludes("\"grep_files\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("gates ran"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    std::fs::write(
        cwd.path()
            .join(".claude")
            .join("agents")
            .join("gatekeeper.md"),
        "---\nname: gatekeeper\ndescription: Runs the gates\ntools: Read, Bash\n---\nGATE_PROMPT\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent_with(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_GATES", "subagent_type": "gatekeeper"}),
        &["run_command"],
    );
    assert_eq!(
        child.calls(),
        1,
        "the child was not offered run_command: {items:?}"
    );
}

/// An unknown `subagent_type` is refused before any child exists, and the
/// refusal names the types that do, as Claude Code's does.
#[test]
fn an_unknown_subagent_type_is_refused_naming_the_available_ones() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": "CHILD_TASK_NONE", "subagent_type": "nope"}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let parent_id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{parent_id}/turns"),
        &token,
        &json!({"text": "please spawn a helper"}),
    );
    assert_eq!(status, 202);
    // Refused before any approval: the turn ends without parking, as
    // Claude Code checks the type before it asks.
    let items = wait_for_turn_done(addr, &parent_id, &token);
    assert!(
        !items.iter().any(|i| i["item"] == "approval.needed"),
        "a call that cannot run asked for approval: {items:?}"
    );
    let result = spawn_result(&items);
    assert_eq!(result["is_error"], true, "{result:?}");
    let content = result["content"].as_str().unwrap();
    for name in ["nope", "reviewer", "scout"] {
        assert!(content.contains(name), "{name} missing from {content}");
    }
    let (_, _, rows) = get(addr, "/sessions", &token);
    let rows: Value = serde_json::from_str(&rows).unwrap();
    assert!(
        !rows
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["parent"] == parent_id),
        "a refused spawn left a child row: {rows}"
    );
}

/// `Agent(scout)` in an agent's `tools` gives it the Agent tool for scout
/// alone, as Claude Code reads it: the child's spawn_agent lists scout only,
/// and its untyped (general-purpose) spawn is refused before any hook or
/// approval, so no grandchild appears.
#[test]
fn a_typed_child_with_agent_scout_may_not_spawn_another_type() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let asked = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_COORD")
            .body_includes("- scout: ")
            .body_excludes("- reviewer: ")
            .body_excludes("- general-purpose: ")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "g1",
                "spawn_agent",
                &json!({"task": "GRANDCHILD_TASK", "subagent_type": "general-purpose"}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_COORD")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("coordinated"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    std::fs::write(
        cwd.path()
            .join(".claude")
            .join("agents")
            .join("coordinator.md"),
        "---\nname: coordinator\ndescription: Coordinates scouts\ntools: Read, Agent(scout)\n---\nCOORD_PROMPT\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (parent_id, items) = spawn_from_a_parent_with(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_COORD", "subagent_type": "coordinator"}),
        &["run_command"],
    );
    assert_eq!(asked.calls(), 1, "the child saw more than scout: {items:?}");
    let child_id = spawned_child(&items);
    let (_, _, body) = get(addr, &format!("/sessions/{child_id}"), &token);
    let child_items: Vec<Value> = serde_json::from_str(&body).unwrap();
    assert!(
        !child_items.iter().any(|i| i["item"] == "approval.needed"),
        "a refused spawn asked for approval: {child_items:?}"
    );
    let refused = child_items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "g1")
        .unwrap_or_else(|| panic!("no result for the grandchild spawn: {child_items:?}"));
    assert_eq!(refused["data"]["is_error"], true, "{refused}");
    assert!(
        refused["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Agent type 'general-purpose' not found. Available agents: scout"),
        "{refused}"
    );
    let (_, _, rows) = get(addr, "/sessions", &token);
    let rows: Value = serde_json::from_str(&rows).unwrap();
    let rows = rows.as_array().unwrap();
    assert!(
        !rows.iter().any(|r| r["parent"] == child_id),
        "a grandchild row appeared: {rows:?}"
    );
    assert!(rows.iter().any(|r| r["parent"] == parent_id));
}

/// A `.claude/settings.json` PreToolUse hook whose matcher names `Task`
/// fires for a typed spawn through the server, and reads it as Claude
/// Code's Agent call with its `subagent_type`.
#[test]
fn a_settings_hook_matching_task_sees_a_typed_spawn_as_agent() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        json!({"hooks": {"PreToolUse": [{"matcher": "Task", "hooks": [
            {"type": "command", "command": "cat > \"$CLAUDE_PROJECT_DIR/hook-in.json\"; exit 2"}
        ]}]}})
        .to_string(),
    )
    .unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": "CHILD_TASK_HOOKED", "subagent_type": "reviewer"}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "spawn a reviewer"}),
    );
    assert_eq!(status, 202);
    let items = wait_for_turn_done(addr, &id, &token);
    let stdin: Value = serde_json::from_str(
        &std::fs::read_to_string(cwd.path().join("hook-in.json"))
            .unwrap_or_else(|_| panic!("the Task hook never ran: {items:?}")),
    )
    .unwrap();
    assert_eq!(stdin["tool_name"], "Agent", "{stdin}");
    assert_eq!(stdin["tool_input"]["subagent_type"], "reviewer", "{stdin}");
    assert_eq!(
        stdin["tool_input"]["prompt"], "CHILD_TASK_HOOKED",
        "{stdin}"
    );
    assert_eq!(spawn_result(&items)["is_error"], true);
}

/// A typed child whose call parks keeps its agent across the decision: the
/// resumed request still carries the agent's prompt, runs on its model and
/// offers only its tools.
#[test]
fn a_typed_child_keeps_its_agent_across_an_approval() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: note.txt\n+hi\n*** End Patch";
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_EDIT")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("c1", "apply_patch", &json!({"patch": patch})));
    });
    let resumed = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_EDIT")
            .body_includes("\"role\":\"tool\"")
            .body_includes("EDITOR_SYSTEM_PROMPT")
            .body_includes("claude-haiku-test")
            .body_includes("\"apply_patch\"")
            .body_excludes("\"read_file\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("edited"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    std::fs::write(
        cwd.path().join(".claude").join("agents").join("editor.md"),
        "---\nname: editor\ndescription: Edits files\nmodel: haiku\ntools: Edit\n---\nEDITOR_SYSTEM_PROMPT You edit.\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_EDIT", "subagent_type": "editor", "background": true}),
    );
    let result = spawn_result(&items);
    let child_id = result["content"]["child_id"].as_str().unwrap().to_string();
    let tool_call_id = wait_for_approval(addr, &child_id, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{child_id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    let child_items = wait_for_turn_done(addr, &child_id, &token);
    assert_eq!(
        resumed.calls(),
        1,
        "the resumed child lost its agent: {child_items:?}"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("note.txt")).unwrap(),
        "hi"
    );
}

/// An agent's `effort` reaches each fallback at a level its provider takes:
/// the hinted candidate cannot answer, and the `openai` one behind it gets
/// `high` for the agent's Claude Code `max`, which it would refuse, instead
/// of failing the child's turn.
#[test]
fn an_agents_effort_is_clamped_for_a_fallback_that_does_not_take_it() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let refused = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("\"effort\":\"max\"");
        then.status(400)
            .json_body(json!({"error": {"message": "unsupported reasoning effort max"}}));
    });
    let sse = concat!(
        "event: response.output_text.delta\ndata: {\"delta\":\"deep answer\"}\n\n",
        "event: response.output_item.done\ndata: {\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"deep answer\"}]}}\n\n",
        "event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n",
    );
    let answered = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("CHILD_TASK_DEEP")
            .body_includes("\"effort\":\"high\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse);
    });
    let extra = format!(
        "\n[providers.openai]\nbase_url = \"{}\"\n\n[routes.deep]\ncandidates = [\n    {{ provider = \"codex\", model = \"claude-opus-test\" }},\n    {{ provider = \"openai\", model = \"gpt-test\" }},\n]\n",
        mock_server.base_url()
    );
    let (_guard, port, token) =
        start_server_with_agents_and(&mock_server.base_url(), cwd.path(), AGENTS_ROUTE, &extra);
    std::fs::write(
        cwd.path().join(".claude").join("agents").join("deep.md"),
        "---\nname: deep\ndescription: Thinks hard\nmodel: opus\neffort: max\n---\nDEEP_PROMPT\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_DEEP", "subagent_type": "deep", "capability": "deep"}),
    );
    let result = spawn_result(&items);
    assert_eq!(result["is_error"], false, "{result:?}");
    assert!(
        result["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("deep answer")),
        "{result:?}"
    );
    assert_eq!(answered.calls(), 1, "{items:?}");
    assert_eq!(refused.calls(), 0, "{items:?}");
}

/// A turn posted to a typed child with a `model` and no `effort` is pinned
/// to that candidate and still takes the agent's effort, at the level the
/// candidate's provider takes: the agent's `max` reaches `openai` as `high`,
/// which a pinned turn, unable to fall over, would otherwise fail on.
#[test]
fn a_pinned_turn_on_a_typed_child_clamps_the_agents_effort() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let refused = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("\"effort\":\"max\"");
        then.status(400)
            .json_body(json!({"error": {"message": "unsupported reasoning effort max"}}));
    });
    let sse = |text: &str| {
        format!(
            "event: response.output_text.delta\ndata: {{\"delta\":\"{text}\"}}\n\nevent: response.output_item.done\ndata: {{\"item\":{{\"type\":\"message\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\nevent: response.completed\ndata: {{\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":2}}}}}}\n\n"
        )
    };
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("CHILD_TASK_PIN")
            .body_excludes("SECOND_PIN")
            .body_includes("\"effort\":\"high\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse("first answer"));
    });
    let pinned = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("SECOND_PIN")
            .body_includes("\"effort\":\"high\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse("pinned answer"));
    });
    let extra = format!(
        "\n[providers.openai]\nbase_url = \"{}\"\n\n[routes.deep]\ncandidates = [\n    {{ provider = \"openai\", model = \"gpt-test\" }},\n]\n",
        mock_server.base_url()
    );
    let (_guard, port, token) =
        start_server_with_agents_and(&mock_server.base_url(), cwd.path(), AGENTS_ROUTE, &extra);
    std::fs::write(
        cwd.path().join(".claude").join("agents").join("deep.md"),
        "---\nname: deep\ndescription: Thinks hard\neffort: max\n---\nDEEP_PROMPT\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_PIN", "subagent_type": "deep", "capability": "deep"}),
    );
    let child_id = spawned_child(&items);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{child_id}/turns"),
        &token,
        &json!({"text": "SECOND_PIN", "model": "gpt-test"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    let child_items = loop {
        let (_, _, body) = get(addr, &format!("/sessions/{child_id}"), &token);
        let items: Vec<Value> = serde_json::from_str(&body).unwrap();
        if items.iter().filter(|i| i["item"] == "turn.done").count() == 2 {
            break items;
        }
        assert!(
            start.elapsed() < POLL_BOUND,
            "the pinned turn never finished: {items:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(pinned.calls(), 1, "{child_items:?}");
    assert_eq!(refused.calls(), 0, "{child_items:?}");
    let planned = child_items
        .iter()
        .rfind(|i| i["item"] == "route" && i["data"]["planned"] == true)
        .unwrap();
    assert_eq!(planned["data"]["pinned"], true, "{planned}");
    assert_eq!(planned["data"]["effort"], "high", "{planned}");
}

/// A turn posted to a typed child with an `effort` and no `model` stays on
/// the candidate the agent's hint picked: only a turn's own `model` wins
/// over the hint. Both its planned and its settled route items name the
/// hinted candidate, so an `inherit` grandchild inherits it too.
#[test]
fn an_effort_only_turn_on_a_typed_child_keeps_the_hinted_candidate() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let sse = |text: &str| {
        format!(
            "event: response.output_text.delta\ndata: {{\"delta\":\"{text}\"}}\n\nevent: response.output_item.done\ndata: {{\"item\":{{\"type\":\"message\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\nevent: response.completed\ndata: {{\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":2}}}}}}\n\n"
        )
    };
    let default = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("\"model\":\"gpt-sonnet-test\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse("default answer"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("\"model\":\"gpt-haiku-test\"")
            .body_includes("CHILD_TASK_HINT")
            .body_excludes("EFFORT_ONLY");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse("first answer"));
    });
    let effort_only = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/responses")
            .body_includes("\"model\":\"gpt-haiku-test\"")
            .body_includes("EFFORT_ONLY")
            .body_includes("\"effort\":\"low\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse("hinted answer"));
    });
    let extra = format!(
        "\n[providers.openai]\nbase_url = \"{}\"\n\n[routes.hinted]\ncandidates = [\n    {{ provider = \"openai\", model = \"gpt-sonnet-test\" }},\n    {{ provider = \"openai\", model = \"gpt-haiku-test\" }},\n]\n",
        mock_server.base_url()
    );
    let (_guard, port, token) =
        start_server_with_agents_and(&mock_server.base_url(), cwd.path(), AGENTS_ROUTE, &extra);
    std::fs::write(
        cwd.path().join(".claude").join("agents").join("quick.md"),
        "---\nname: quick\ndescription: Answers fast\nmodel: haiku\n---\nQUICK_PROMPT\n",
    )
    .unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_HINT", "subagent_type": "quick", "capability": "hinted", "description": "Answer fast"}),
    );
    let child_id = spawned_child(&items);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{child_id}/turns"),
        &token,
        &json!({"text": "EFFORT_ONLY", "effort": "low"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    let child_items = loop {
        let (_, _, body) = get(addr, &format!("/sessions/{child_id}"), &token);
        let items: Vec<Value> = serde_json::from_str(&body).unwrap();
        if items.iter().filter(|i| i["item"] == "turn.done").count() == 2 {
            break items;
        }
        assert!(
            start.elapsed() < POLL_BOUND,
            "the effort-only turn never finished: {items:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(effort_only.calls(), 1, "{child_items:?}");
    assert_eq!(default.calls(), 0, "{child_items:?}");
    let routes: Vec<&Value> = child_items
        .iter()
        .filter(|i| i["item"] == "route")
        .collect();
    let [.., planned, settled] = routes[..] else {
        panic!("no route items: {child_items:?}");
    };
    assert_eq!(planned["data"]["planned"], true, "{planned}");
    assert_eq!(planned["data"]["pinned"], true, "{planned}");
    assert_eq!(planned["data"]["model"], "gpt-haiku-test", "{planned}");
    assert_eq!(planned["data"]["effort"], "low", "{planned}");
    assert_eq!(settled["data"]["model"], "gpt-haiku-test", "{settled}");
    assert!(settled["data"].get("planned").is_none(), "{settled}");
}

/// On a route whose one candidate is the claude CLI on a Sonnet model, an
/// agent asking for `opus` runs on that candidate with `--model opus`,
/// which the CLI resolves itself, as Claude Code runs an opus agent on the
/// same subscription, instead of falling back to Sonnet with a note.
#[cfg(unix)]
#[test]
fn an_opus_agent_on_a_claude_code_sonnet_route_runs_the_cli_on_opus() {
    use std::os::unix::fs::PermissionsExt;
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let argv_log = bin_dir.path().join("argv.log");
    let transcript = bin_dir.path().join("out.ndjson");
    std::fs::write(
        &transcript,
        concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"cli-1\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"opus mapped it\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"cli-1\",\"result\":\"opus mapped it\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}\n",
        ),
    )
    .unwrap();
    let fake = bin_dir.path().join("claude");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
            argv_log.display(),
            transcript.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let extra = format!(
        "\n[providers.claude_code]\nbinary = '{}'\n\n[routes.cli]\ncandidates = [\n    {{ provider = \"claude_code\", model = \"claude-sonnet-test\" }},\n]\n",
        fake.display()
    );
    let (_guard, port, token) =
        start_server_with_agents_and(&mock_server.base_url(), cwd.path(), AGENTS_ROUTE, &extra);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_OPUS", "subagent_type": "scout", "capability": "cli", "description": "Map it"}),
    );
    let result = spawn_result(&items);
    assert!(
        result["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("opus mapped it")),
        "{result:?}"
    );
    let argv: Vec<String> = std::fs::read_to_string(&argv_log)
        .expect("the claude CLI never ran")
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        argv.windows(2).any(|w| w[0] == "--model" && w[1] == "opus"),
        "{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--agent" && w[1] == "scout"),
        "{argv:?}"
    );
    let child_id = spawned_child(&items);
    let agent = child_agent_item(addr, &child_id, &token);
    assert_eq!(agent["resolved_model"], "opus", "{agent}");
    assert!(agent.get("note").is_none(), "{agent}");
}

/// A spawn's `description` is the child's title, as Claude Code heads a
/// subagent with it, not the task text.
#[test]
fn a_spawns_description_titles_the_child() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_TITLED")
            .body_excludes("please spawn");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("mapped"));
    });
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, items) = spawn_from_a_parent(
        &mock_server,
        addr,
        &token,
        cwd.path(),
        &json!({"task": "CHILD_TASK_TITLED: walk every folder", "description": "Map the repo"}),
    );
    let child_id = spawned_child(&items);
    let (_, _, rows) = get(addr, "/sessions", &token);
    let rows: Value = serde_json::from_str(&rows).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == child_id.as_str())
        .unwrap();
    assert_eq!(row["title"], "Map the repo", "{row}");
}

/// A child is offered no `spawn_agent`, typed or not, unless its agent's
/// `tools` names `Agent`: a Claude Code subagent spawns none, and the
/// user's agents have no `tools` line or none naming it.
#[test]
fn a_child_whose_agent_names_no_agent_tool_is_offered_no_spawn() {
    for (task, input) in [
        ("CHILD_TASK_UNTYPED", json!({"task": "CHILD_TASK_UNTYPED"})),
        (
            "CHILD_TASK_SCOUT",
            json!({"task": "CHILD_TASK_SCOUT", "subagent_type": "scout"}),
        ),
    ] {
        let mock_server = MockServer::start();
        let cwd = tempfile::tempdir().unwrap();
        let spawnless = mock_server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .body_includes(task)
                .body_excludes("please spawn")
                .body_excludes("spawn_agent");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(text_sse("no spawn here"));
        });
        let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let (_, items) = spawn_from_a_parent(&mock_server, addr, &token, cwd.path(), &input);
        assert_eq!(spawnless.calls(), 1, "{task} saw spawn_agent: {items:?}");
    }
}

/// A child with no `model` line, spawned while its parent's turn pinned
/// to a model is still running, runs on that model: the planned `route`
/// item `drive` records for a pinned turn carries `pinned: true`, so
/// `inherited_model` takes it though no turn has settled yet.
#[test]
fn a_child_spawned_mid_turn_inherits_the_parents_pinned_model() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let (_guard, port, token) = start_server_with_agents(&mock_server.base_url(), cwd.path());
    std::fs::write(
        cwd.path().join(".claude").join("agents").join("plain.md"),
        "---\nname: plain\ndescription: Does plain work\n---\nPLAIN_PROMPT\n",
    )
    .unwrap();
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        r#"{"permissions": {"allow": ["Agent"]}}"#,
    )
    .unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn pinned")
            .body_excludes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": "CHILD_TASK_INHERIT", "subagent_type": "plain"}),
            ));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("please spawn pinned")
            .body_includes("\"role\":\"tool\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let on_haiku = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("CHILD_TASK_INHERIT")
            .body_excludes("please spawn pinned")
            .body_includes("\"model\":\"claude-haiku-test\"");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("inherited"));
    });
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let parent_id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent_id}/turns"),
        &token,
        &json!({"text": "please spawn pinned", "model": "claude-haiku-test"}),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turn_done(addr, &parent_id, &token);
    let result = spawn_result(&items);
    assert_eq!(result["is_error"], false, "{result:?}");
    assert_eq!(on_haiku.calls(), 1, "{items:?}");
}

// Steering: `POST /sessions/{id}/steer {text, expected_turn?}`
// adds a user message to the turn that is running. It lands at the next
// model step boundary, after the current tool batch and never inside a
// streamed reply, logged as a `user` item with `steer: true`; 409 when no
// turn runs or `expected_turn` names another turn. On `claude_code`, whose
// whole CLI run is one step, it is queued as the next turn, started the
// moment the running one ends.

fn steer(addr: std::net::SocketAddr, id: &str, token: &str, body: &Value) -> (u16, String) {
    let (status, _, body) = post(addr, &format!("/sessions/{id}/steer"), token, body);
    (status, body)
}

/// Every `(position, item)` of the log whose kind is `kind`.
fn positions<'a>(items: &'a [Value], kind: &str) -> Vec<(usize, &'a Value)> {
    items
        .iter()
        .enumerate()
        .filter(|(_, it)| it["item"] == kind)
        .collect()
}

/// Whether `needles` occur in `hay` in this order.
fn in_order(hay: &str, needles: &[&str]) -> bool {
    let mut from = 0;
    needles.iter().all(|n| match hay[from..].find(n) {
        Some(at) => {
            from += at + n.len();
            true
        }
        None => false,
    })
}

/// A steer posted while the model is still streaming a tool call is not
/// taken mid-stream: the call runs, and the next request carries the tool
/// result and then the steer as a user message, in the same turn. The log
/// holds it in that place, a replay of `/events` sends it there, and the
/// next turn's rebuilt transcript keeps it between the result and the
/// answer it got.
#[test]
fn a_steer_lands_after_the_current_tool_batch_and_replays_in_place() {
    const STEER: &str = "also check b.txt";
    // The first reply is held until the steer is in, so the steer always
    // arrives while that call is in flight.
    let model = HeldModel::start(|body| {
        let rebuilt = [
            "list the directory",
            "\"role\":\"tool\"",
            STEER,
            "checked both",
            "next question",
        ];
        if body.contains("next question") {
            if in_order(body, &rebuilt) {
                ("rebuilt", text_sse("next answer"), false)
            } else {
                ("out_of_order", text_sse("out of order"), false)
            }
        } else if !body.contains("\"role\":\"tool\"") {
            ("first", tool_call_sse("t1", "list_dir", &json!({})), true)
        } else if in_order(body, &["\"role\":\"tool\"", STEER]) {
            ("steered", text_sse("checked both"), false)
        } else {
            ("missed", text_sse("never saw the steer"), false)
        }
    });
    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "a").unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the directory"}),
    );
    assert_eq!(status, 202, "{body}");
    let running = serde_json::from_str::<Value>(&body).unwrap()["turn"].clone();
    model.wait_held(1);
    let (status, body) = steer(
        addr,
        &id,
        &token,
        &json!({"text": STEER, "expected_turn": running}),
    );
    assert_eq!(status, 202, "{body}");
    model.release();

    let items = wait_for_turns(addr, &id, &token, 1);
    assert_eq!(model.calls_to("first"), 1);
    assert_eq!(model.calls_to("steered"), 1);
    assert_eq!(model.calls_to("missed"), 0);
    assert_eq!(positions(&items, "turn.done").len(), 1, "{items:?}");
    let users = positions(&items, "user");
    assert_eq!(users.len(), 2, "{items:?}");
    let (asked, _) = users[0];
    let (steer_at, steer_item) = users[1];
    assert_eq!(steer_item["data"]["text"], STEER);
    assert_eq!(steer_item["data"]["steer"], true, "{steer_item}");
    assert_eq!(users[0].1["data"].get("steer"), None, "{items:?}");
    let call = positions(&items, "tool.call")[0].0;
    let result = positions(&items, "tool.result")[0].0;
    let answer = items
        .iter()
        .position(|it| it["item"] == "assistant" && it.to_string().contains("checked both"))
        .expect("the steered answer is logged");
    assert!(
        asked < call && call < result && result < steer_at && steer_at < answer,
        "user, tool.call, tool.result, steer, answer: {items:?}"
    );

    // A fresh `/events` connection replays the steer in the same place.
    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    events
        .write_all(
            format!(
                "GET /sessions/{id}/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        match events.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let frames = sse_frames(&String::from_utf8_lossy(&buf));
    let kinds: Vec<&str> = frames
        .iter()
        .filter(|(k, _)| ["user", "tool.result", "turn.done"].contains(&k.as_str()))
        .map(|(k, d)| {
            if d["steer"] == true {
                "steer"
            } else {
                k.as_str()
            }
        })
        .collect();
    assert_eq!(
        kinds,
        ["user", "tool.result", "steer", "turn.done"],
        "{frames:?}"
    );

    // The next turn's transcript holds the steer between the result and
    // the answer it got.
    turn(addr, &id, &token, "next question", 2);
    assert_eq!(model.calls_to("out_of_order"), 0);
    assert_eq!(model.calls_to("rebuilt"), 1);
}

/// A steer that arrives while the model streams its final reply, no tool
/// call in it, is still answered in the same turn: the reply is logged
/// whole, then the steer, then one more model step answers it, and the
/// turn ends once.
#[test]
fn a_steer_during_the_final_reply_gets_one_more_step_in_the_same_turn() {
    const STEER: &str = "and say it in French";
    // The first reply is held until the steer is in.
    let model = HeldModel::start(|body| {
        if !body.contains(STEER) {
            ("first", text_sse("hello"), true)
        } else if in_order(body, &["greet me", "hello", STEER]) {
            ("steered", text_sse("bonjour"), false)
        } else {
            ("unexpected", text_sse("out of order"), false)
        }
    });
    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "greet me"}),
    );
    assert_eq!(status, 202, "{body}");
    model.wait_held(1);
    let (status, body) = steer(addr, &id, &token, &json!({"text": STEER}));
    assert_eq!(status, 202, "{body}");
    model.release();

    wait_for_turns(addr, &id, &token, 1);
    // A steer wrongly run as a turn of its own would log a second
    // `turn.done` a moment later.
    std::thread::sleep(Duration::from_millis(300));
    let items = log_items(addr, &id, &token);
    assert_eq!(model.calls_to("first"), 1);
    assert_eq!(model.calls_to("steered"), 1);
    assert_eq!(positions(&items, "turn.done").len(), 1, "{items:?}");
    let kinds: Vec<String> = items
        .iter()
        .filter(|it| {
            ["user", "assistant", "turn.done"].contains(&it["item"].as_str().unwrap_or(""))
        })
        .map(|it| match it["item"].as_str().unwrap() {
            "user" if it["data"]["steer"] == true => "steer".to_string(),
            "assistant" => format!(
                "assistant:{}",
                it["data"]["content"][0]["text"].as_str().unwrap_or("")
            ),
            k => k.to_string(),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "assistant:hello",
            "steer",
            "assistant:bonjour",
            "turn.done"
        ],
        "{items:?}"
    );
}

/// A steer needs a running turn: 409 on a session that never ran one and
/// on one whose turn has ended, and 409 while one runs when
/// `expected_turn` names another turn, logging nothing. The same steer
/// naming the running turn is taken; a body with no text is 400, an
/// unknown session 404.
#[test]
fn a_steer_with_no_running_turn_or_another_expected_turn_is_409() {
    // The slow question's reply is held until the right steer is in, so
    // its turn runs through every check in between.
    let model = HeldModel::start(|body| {
        if body.contains("slow question") {
            (
                "slow",
                text_sse("slow answer"),
                !body.contains("right turn"),
            )
        } else {
            ("quick", text_sse("quick answer"), false)
        }
    });
    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let (status, body) = steer(addr, &id, &token, &json!({"text": "too early"}));
    assert_eq!(status, 409, "no turn ever ran: {body}");
    turn(addr, &id, &token, "quick question", 1);
    let (status, body) = steer(addr, &id, &token, &json!({"text": "too late"}));
    assert_eq!(status, 409, "the turn has ended: {body}");

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "slow question"}),
    );
    assert_eq!(status, 202, "{body}");
    let running = serde_json::from_str::<Value>(&body).unwrap()["turn"]
        .as_str()
        .unwrap()
        .to_string();
    model.wait_held(1);
    let (status, body) = steer(
        addr,
        &id,
        &token,
        &json!({"text": "wrong turn", "expected_turn": format!("{running}-other")}),
    );
    assert_eq!(status, 409, "another turn was expected: {body}");
    let (status, body) = steer(addr, &id, &token, &json!({}));
    assert_eq!(status, 400, "no text: {body}");
    for bad in [json!(7), json!({"turn": running})] {
        let (status, body) = steer(
            addr,
            &id,
            &token,
            &json!({"text": "bad turn", "expected_turn": bad}),
        );
        assert_eq!(status, 400, "a non-string expected_turn: {body}");
    }
    let (status, body) = steer(addr, "no-such-session", &token, &json!({"text": "x"}));
    assert_eq!(status, 404, "{body}");
    let (status, body) = steer(
        addr,
        &id,
        &token,
        &json!({"text": "right turn", "expected_turn": running}),
    );
    assert_eq!(status, 202, "{body}");
    model.release();

    let items = wait_for_turns(addr, &id, &token, 2);
    let text = Value::Array(items.clone()).to_string();
    for refused in ["too early", "too late", "wrong turn", "bad turn"] {
        assert!(!text.contains(refused), "{refused} was logged: {items:?}");
    }
    assert!(
        items.iter().any(|it| it["item"] == "user"
            && it["data"]["text"] == "right turn"
            && it["data"]["steer"] == true),
        "{items:?}"
    );
}

/// On `claude_code` a steer is written into the running CLI's stream-json
/// input, and the CLI echoes it back when it takes it into the run, after
/// the tool result it was working on: the steer is logged there, flagged,
/// and the answer after it ends the same turn, once.
#[cfg(unix)]
#[test]
fn a_claude_code_steer_reaches_the_running_cli_and_is_logged_where_it_took_it() {
    const STEER: &str = "and count them";
    let (_guard, port, token, log) = start_server_with_fake_claude();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "STEERABLE list the files"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    while !log_items(addr, &id, &token)
        .iter()
        .any(|it| it["item"] == "tool.result")
    {
        assert!(start.elapsed() < POLL_BOUND, "the CLI never ran its call");
        std::thread::sleep(POLL_EVERY);
    }
    let (status, body) = steer(addr, &id, &token, &json!({"text": STEER}));
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turns(addr, &id, &token, 1);
    std::thread::sleep(Duration::from_millis(300));
    let items_later = log_items(addr, &id, &token);
    assert_eq!(
        items.len(),
        items_later.len(),
        "no second turn: {items_later:?}"
    );
    assert_eq!(cli_calls(&log).len(), 1, "one CLI run");
    let kinds: Vec<&str> = items
        .iter()
        .filter_map(|it| match it["item"].as_str()? {
            "user" if it["data"]["steer"] == true => Some("steer"),
            k @ ("user" | "tool.call" | "tool.result" | "assistant" | "turn.done") => Some(k),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "tool.call",
            "tool.result",
            "steer",
            "assistant",
            "turn.done"
        ],
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|it| it["item"] == "user" && it["data"]["text"] == STEER),
        "{items:?}"
    );
}

/// A steer the CLI never takes (it answered without reading more of its
/// input, or ended first) is not lost: it comes back from the provider, and
/// the moment that turn ends it starts the next one, resuming the same CLI
/// session with the steer as its prompt. It is logged, flagged, when that
/// turn starts, after the first `turn.done`; the first run never answered
/// it. The same queue takes a steer on `codex`, whose `exec` reads no input
/// once started.
#[cfg(unix)]
#[test]
fn a_claude_code_steer_is_queued_as_the_next_turn() {
    const STEER: &str = "then run the tests";
    let (_guard, port, token, log) = start_server_with_fake_claude();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "SLOWLY fix the bug"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    while !std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("SLOWLY")
    {
        assert!(start.elapsed() < POLL_BOUND, "the CLI never started");
        std::thread::sleep(POLL_EVERY);
    }
    let (status, body) = steer(addr, &id, &token, &json!({"text": STEER}));
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turns(addr, &id, &token, 2);
    let calls = cli_calls(&log);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!prompt(&calls[0]).contains(STEER), "{calls:?}");
    assert_eq!(resumed(&calls[1]), Some("cli-1"), "{calls:?}");
    assert!(prompt(&calls[1]).contains(STEER), "{calls:?}");

    let done = positions(&items, "turn.done");
    let users = positions(&items, "user");
    assert_eq!(users.len(), 2, "{items:?}");
    let (steer_at, steer_item) = users[1];
    assert_eq!(steer_item["data"]["text"], STEER);
    assert_eq!(steer_item["data"]["steer"], true, "{steer_item}");
    assert!(
        done[0].0 < steer_at && steer_at < done[1].0,
        "the steer opens the second turn: {items:?}"
    );
}

/// A fork of a running turn finds the turn's start past a steer inside it:
/// with the steer logged and the next step in flight, a cut at the tool
/// result before the steer is still inside the running turn and refused,
/// while a cut before the turn's own message is taken.
#[test]
fn a_fork_between_a_running_turns_message_and_its_steer_is_409() {
    const STEER: &str = "look again";
    // Both replies are held: the first until the steer is in, the second
    // until the forks are checked, so the turn runs through both.
    let model = HeldModel::start(|body| {
        if body.contains(STEER) {
            ("second", text_sse("looked"), true)
        } else {
            ("first", tool_call_sse("t1", "list_dir", &json!({})), true)
        }
    });
    let (_guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the directory"}),
    );
    assert_eq!(status, 202, "{body}");
    model.wait_held(1);
    let (status, body) = steer(addr, &id, &token, &json!({"text": STEER}));
    assert_eq!(status, 202, "{body}");
    model.release();
    model.wait_held(2);

    let items = log_items(addr, &id, &token);
    let users = positions(&items, "user");
    assert_eq!(users.len(), 2, "the steer is logged: {items:?}");
    assert_eq!(users[1].1["data"]["steer"], true, "{items:?}");
    let result = positions(&items, "tool.result")[0].0;
    assert!(users[0].0 < result && result < users[1].0, "{items:?}");
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/fork"),
        &token,
        &json!({"at_item": result}),
    );
    assert_eq!(status, 409, "a cut inside the running turn: {body}");
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/fork"),
        &token,
        &json!({"at_item": users[0].0 - 1}),
    );
    assert_eq!(status, 200, "a cut before the turn's message: {body}");
    model.release();
    wait_for_turns(addr, &id, &token, 1);
}

/// A turn parked on an approval is not running: a steer is 409 and logs
/// nothing.
#[test]
fn a_steer_while_the_turn_is_parked_on_an_approval_is_409() {
    let mock_server = MockServer::start();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_approval(addr, &id, &token);
    let start = Instant::now();
    while session_row(addr, &id, &token)["running"] != false {
        assert!(start.elapsed() < POLL_BOUND, "never parked");
        std::thread::sleep(POLL_EVERY);
    }
    let (status, body) = steer(addr, &id, &token, &json!({"text": "parked steer"}));
    assert_eq!(status, 409, "{body}");
    let items = log_items(addr, &id, &token);
    assert!(
        !Value::Array(items.clone())
            .to_string()
            .contains("parked steer"),
        "{items:?}"
    );
}

/// On `codex`, whose `exec` reads no input once started, a steer is queued
/// and starts the next turn when the running one ends: that turn resumes
/// the same thread with the steer as its prompt, its `user` item flagged,
/// after the first `turn.done`.
#[cfg(unix)]
#[test]
fn a_codex_steer_is_queued_as_the_next_turn() {
    use std::os::unix::fs::PermissionsExt;
    const STEER: &str = "then run the tests";
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    let log = home.path().join("codex.log");
    let script = home.path().join("fake_codex.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
echo '---CALL---' >> 'LOG'
echo "$@" >> 'LOG'
cat > 'LOG.in'
cat 'LOG.in' >> 'LOG'
echo >> 'LOG'
if grep -q SLOWLY 'LOG.in'; then sleep 1; fi
printf '{"type":"thread.started","thread_id":"thread-1"}\n'
printf '{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}\n'
printf '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}\n'
"#
        .replace("LOG", &log.display().to_string()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.codex]
            binary = "{}"

            [routes.default]
            candidates = [{{ provider = "codex", model = "gpt-test" }}]
            "#,
            script.display()
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    let _guard = ServerGuard { child, home };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "SLOWLY fix the bug"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    while !std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("SLOWLY")
    {
        assert!(start.elapsed() < POLL_BOUND, "codex never started");
        std::thread::sleep(POLL_EVERY);
    }
    let (status, body) = steer(addr, &id, &token, &json!({"text": STEER}));
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turns(addr, &id, &token, 2);
    let text = std::fs::read_to_string(&log).unwrap();
    let calls: Vec<&str> = text.split("---CALL---\n").skip(1).collect();
    assert_eq!(calls.len(), 2, "{text}");
    assert!(!calls[0].contains(STEER), "{text}");
    let argv = calls[1].lines().next().unwrap_or("");
    assert!(
        argv.split_whitespace().any(|a| a == "resume")
            && argv.split_whitespace().any(|a| a == "thread-1"),
        "{text}"
    );
    assert!(calls[1].contains(STEER), "{text}");

    let done = positions(&items, "turn.done");
    let users = positions(&items, "user");
    assert_eq!(users.len(), 2, "{items:?}");
    let (steer_at, steer_item) = users[1];
    assert_eq!(steer_item["data"]["text"], STEER);
    assert_eq!(steer_item["data"]["steer"], true, "{steer_item}");
    assert!(
        done[0].0 < steer_at && steer_at < done[1].0,
        "the steer opens the second turn: {items:?}"
    );
}

// Rate limits and the account. Every rate-limit signal a provider
// gives is logged as a `rate_limit` item `{provider, window?, resets_at?,
// remaining?, utilization?, status}`: `status` is `allowed`, `warning` (near
// the limit) or `rejected` (hit), `resets_at` unix seconds, `window` the
// provider's own name for the limit (`five_hour`, `seven_day`, `requests`,
// `tokens`). Each `GET /sessions` row carries `rate_limits`, an object of
// provider id to the latest such item's data from that session's own log
// (`{}` before any). `GET /account` lists what each configured provider's
// own CLI or configuration reports, never reading a credential file:
// `{providers: [{id, kind: plan|api|local, plan?, logged_in}]}`.

/// A server home with `config` as its config.toml, started with `env` on
/// top of an environment that holds no API key, and `HOME`/`USERPROFILE`
/// pointed at the home itself, so a credential file a test plants there is
/// the only one the server could find.
fn serve_in(
    home: tempfile::TempDir,
    config: &str,
    env: &[(&str, &str)],
) -> (ServerGuard, std::net::SocketAddr, String) {
    isolate_user_home(home.path());
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let mut cmd = Command::new(omnix_bin());
    cmd.args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("OMNIX_ANTHROPIC_API_KEY")
        .env_remove("OMNIX_OPENAI_API_KEY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().unwrap();
    let (port, token) = wait_for_boot(home.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    (ServerGuard { child, home }, addr, token)
}

/// An executable shell script named `name` in `home` running `body`.
#[cfg(unix)]
fn script(home: &Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = home.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The real `rate_limit_event` line Claude Code 2.1 wrote on a claude-sonnet-5
/// turn on a Max plan, ids dropped.
#[cfg(unix)]
const CLI_WARNING_LINE: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1790592000,"rateLimitType":"five_hour","utilization":0.98,"isUsingOverage":false,"surpassedThreshold":0.9,"unifiedWindows":{"five_hour":{"utilization":0.98,"resetsAt":1790592000},"seven_day":{"utilization":0.26,"resetsAt":1790870400}}},"session_id":"cli-1"}"#;

/// The real line and result claude 2.1.274 wrote on a hit session limit
/// ids dropped; the line carries utilization only in
/// `unifiedWindows`.
#[cfg(unix)]
const CLI_REJECTED_LINE: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1790592000,"rateLimitType":"five_hour","overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":1.05,"resetsAt":1790592000},"seven_day":{"utilization":0.28,"resetsAt":1790870400}}},"session_id":"cli-1"}"#;
#[cfg(unix)]
const CLI_REJECTED_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"session_id":"cli-1","result":"You\u0027ve hit your session limit \u00b7 resets 12:40pm (Europe/Paris)","usage":{"input_tokens":0,"output_tokens":0}}"#;

/// A fake `claude` whose turn prints, after its init line, the rate-limit
/// line named by the first word of the prompt (`WARN`, `ALLOWED`,
/// `REJECTED`, `BARE`, `LEGACY`, `ECHO`), then answers `ok`; `REJECTED`
/// and `LEGACY` answer as the CLI does once the plan's limit is hit
/// instead, and `ECHO` is a normal reply that only quotes the old notice.
/// `claude auth status` prints `auth_json`.
#[cfg(unix)]
fn start_server_with_rate_limited_claude(
    auth_json: &str,
) -> (ServerGuard, std::net::SocketAddr, String) {
    start_server_with_rate_limited_claude_then(auth_json, None)
}

/// [`start_server_with_rate_limited_claude`], with a `local` candidate at
/// `fallback` after the CLI's on the route. `LEGACY`'s text
/// names a reset an hour ahead, [`legacy_reset`].
#[cfg(unix)]
fn start_server_with_rate_limited_claude_then(
    auth_json: &str,
    fallback: Option<&str>,
) -> (ServerGuard, std::net::SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let legacy = legacy_reset();
    let body = format!(
        r#"if [ "$1" = auth ] && [ "$2" = status ]; then
  printf '%s\n' '{auth_json}'
  exit 0
fi
IFS= read -r line
printf '{{"type":"system","subtype":"init","session_id":"cli-1"}}\n'
case "$line" in
  *WARN*) printf '%s\n' '{CLI_WARNING_LINE}' ;;
  *ALLOWED*) printf '%s\n' '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":1790610000,"rateLimitType":"five_hour","utilization":0.12}},"session_id":"cli-1"}}' ;;
  *REJECTED*)
    printf '%s\n' '{CLI_REJECTED_LINE}'
    printf '%s\n' '{CLI_REJECTED_RESULT}'
    exit 1 ;;
  *ECHO*)
    printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Claude AI usage limit reached|1790592000"}}]}}}}'
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"Claude AI usage limit reached|1790592000","usage":{{"input_tokens":1,"output_tokens":1}}}}'
    exit 0 ;;
  *BARE*) printf '%s\n' '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed"}},"session_id":"cli-1"}}' ;;
  *STEERLIMIT*)
    IFS= read -r steer
    printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"first answer"}}]}}}}'
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"first answer","usage":{{"input_tokens":1,"output_tokens":1}}}}'
    echo "$steer" | sed 's/}}$/,"isReplay":true}}/'
    printf '%s\n' '{CLI_REJECTED_RESULT}'
    exit 1 ;;
  *TOOLLIMIT*)
    printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"tu1","name":"Bash","input":{{"command":"git commit -m wip"}}}}]}}}}'
    printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"tu1","content":"committed"}}]}}}}'
    printf '%s\n' '{CLI_REJECTED_RESULT}'
    exit 1 ;;
  *LEGACY*)
    printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Claude AI usage limit reached|{legacy}"}}]}}}}'
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":true,"session_id":"cli-1","result":"Claude AI usage limit reached|{legacy}","usage":{{"input_tokens":0,"output_tokens":0}}}}'
    exit 1 ;;
esac
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}\n'
"#
    );
    let claude = script(home.path(), "fake_claude.sh", &body);
    let config = match fallback {
        None => format!(
            r#"
            [providers.claude_code]
            binary = "{}"

            [routes.default]
            candidates = [{{ provider = "claude_code", model = "claude-test" }}]
            "#,
            claude.display()
        ),
        Some(base_url) => format!(
            r#"
            [providers.claude_code]
            binary = "{}"

            [providers.local]
            base_url = "{base_url}"

            [routes.default]
            candidates = [{{ provider = "claude_code", model = "claude-test" }}, {{ provider = "local", model = "test-model" }}]
            "#,
            claude.display()
        ),
    };
    serve_in(home, &config, &[])
}

/// The reset `LEGACY`'s text names: the next whole hour ahead, so the
/// router's park reads it rather than its own span.
#[cfg(unix)]
fn legacy_reset() -> i64 {
    (now_secs() / 3600 + 2) * 3600
}

#[cfg(unix)]
const MAX_PLAN: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","email":"someone@example.com","orgId":"org-1","orgName":"Example Org","subscriptionType":"max"}"#;

/// Every `rate_limit` item's data, in log order.
fn rate_limits(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|it| it["item"] == "rate_limit")
        .map(|it| it["data"].clone())
        .collect()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The CLI's own warning line becomes one `rate_limit` item for the window
/// it names, logged before the turn ends, and the row keeps it; a later
/// turn's line replaces it on the row.
#[cfg(unix)]
#[test]
fn a_claude_rate_limit_event_is_logged_and_the_row_keeps_the_latest() {
    let (_guard, addr, token) = start_server_with_rate_limited_claude(MAX_PLAN);
    let id = new_session(addr, &token);
    assert_eq!(session_row(addr, &id, &token)["rate_limits"], json!({}));

    let items = turn(addr, &id, &token, "WARN say hi", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    let limit = &limits[0];
    assert_eq!(limit["provider"], "claude_code");
    assert_eq!(limit["window"], "five_hour");
    assert_eq!(limit["resets_at"], 1790592000);
    assert_eq!(limit["utilization"], 0.98);
    assert_eq!(limit["status"], "warning");
    let at = items
        .iter()
        .position(|it| it["item"] == "rate_limit")
        .unwrap();
    let done = items
        .iter()
        .position(|it| it["item"] == "turn.done")
        .unwrap();
    assert!(at < done, "{items:?}");
    assert_eq!(
        session_row(addr, &id, &token)["rate_limits"]["claude_code"],
        *limit
    );

    let items = turn(addr, &id, &token, "ALLOWED again", 2);
    assert_eq!(rate_limits(&items).len(), 2, "{items:?}");
    let row = session_row(addr, &id, &token)["rate_limits"]["claude_code"].clone();
    assert_eq!(row["status"], "allowed", "{row}");
    assert_eq!(row["resets_at"], 1790610000);
    assert_eq!(row["utilization"], 0.12);
}

/// A hit limit reads `rejected` with its reset, and the turn still ends.
/// The CLI's limit text is a usage limit, so the router's own
/// `rejected` item for the parked provider follows the CLI's window line.
#[cfg(unix)]
#[test]
fn a_claude_rejected_line_logs_the_limit_as_hit_and_the_turn_ends() {
    let (_guard, addr, token) = start_server_with_rate_limited_claude(MAX_PLAN);
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "REJECTED say hi", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 2, "{items:?}");
    assert_eq!(limits[1]["provider"], "claude_code");
    assert_eq!(limits[1]["status"], "rejected");
    assert!(limits[1]["window"].is_null(), "{}", limits[1]);
    assert!(
        limits[1]["resets_at"].as_i64() > Some(now_secs()),
        "a reset already past parks for the cooldown's span: {}",
        limits[1]
    );
    assert_eq!(limits[0]["provider"], "claude_code");
    assert_eq!(limits[0]["status"], "rejected");
    assert_eq!(limits[0]["window"], "five_hour");
    assert_eq!(limits[0]["resets_at"], 1790592000);
    assert_eq!(limits[0]["utilization"], 1.05);
    let row = session_row(addr, &id, &token);
    assert_eq!(row["rate_limits"]["claude_code"]["status"], "rejected");
    assert_eq!(row["running"], false, "{row}");
}

/// An older CLI announced a hit limit only in its reply text,
/// `Claude AI usage limit reached|<unix seconds>`: that too is a
/// `rejected` item with its reset, the router's, since the
/// text is a usage limit that parks the provider until then.
#[cfg(unix)]
#[test]
fn a_claude_usage_limit_reply_is_read_as_a_hit_limit() {
    let (_guard, addr, token) = start_server_with_rate_limited_claude(MAX_PLAN);
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "LEGACY say hi", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    assert_eq!(limits[0]["provider"], "claude_code");
    assert_eq!(limits[0]["status"], "rejected");
    let reset = limits[0]["resets_at"].as_i64().unwrap();
    assert!((reset - legacy_reset()).abs() <= 1, "{}", limits[0]);
}

/// A plan limit the CLI hits after its run already
/// ran a tool never fails over, since the next candidate would run that
/// work again: the turn ends on the CLI's own error, the tool's call and
/// result logged once, and `claude_code` reads parked all the same.
#[cfg(unix)]
#[test]
fn a_claude_plan_limit_after_a_tool_step_ends_the_turn_and_still_parks_the_cli() {
    let fallback = MockServer::start();
    let reached = fallback.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("from the fallback"));
    });
    let (_guard, addr, token) =
        start_server_with_rate_limited_claude_then(MAX_PLAN, Some(&fallback.base_url()));
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "TOOLLIMIT say hi", 1);
    assert_eq!(reached.calls(), 0, "the next candidate ran: {items:?}");
    let error = items
        .iter()
        .find(|i| i["item"] == "error")
        .unwrap_or_else(|| panic!("no error ends the turn: {items:?}"));
    assert!(
        error["data"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("session limit")),
        "{error}"
    );
    let results = items
        .iter()
        .filter(|i| i["item"] == "tool.result" && i["data"]["id"] == "tu1")
        .count();
    assert_eq!(results, 1, "{items:?}");
    // The router's one `rejected` item for the park
    // (`docs/omnix.md` 4.10's Loop row).
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    assert_eq!(limits[0]["provider"], "claude_code");
    assert_eq!(limits[0]["status"], "rejected");
    let (status, _, body) = get(addr, "/routes", &token);
    assert_eq!(status, 200);
    let routes: Value = serde_json::from_str(&body).unwrap();
    let cli = routes
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["candidates"].as_array().cloned().unwrap_or_default())
        .find(|c| c["provider"] == "claude_code")
        .unwrap();
    assert_ne!(cli["cooldown"], "ok", "{cli}");
}

/// A plan limit hit in the further run a steer
/// started, after a finished first reply, never fails over either: the
/// steer is logged as the person's message and the first reply kept, the
/// turn ends on the CLI's error, `claude_code` parked.
#[cfg(unix)]
#[test]
fn a_claude_plan_limit_after_a_steer_keeps_the_first_reply_and_parks_the_cli() {
    let fallback = MockServer::start();
    let reached = fallback.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("from the fallback"));
    });
    let (_guard, addr, token) =
        start_server_with_rate_limited_claude_then(MAX_PLAN, Some(&fallback.base_url()));
    let id = new_session(addr, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "STEERLIMIT say hi"}),
    );
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    loop {
        let (status, _, _) = post(
            addr,
            &format!("/sessions/{id}/steer"),
            &token,
            &json!({"text": "and the tests too"}),
        );
        if status == 202 {
            break;
        }
        assert!(start.elapsed() < POLL_BOUND, "the turn never took a steer");
        std::thread::sleep(POLL_EVERY);
    }
    let items = wait_for_turn_done(addr, &id, &token);
    assert_eq!(reached.calls(), 0, "the next candidate ran: {items:?}");
    assert!(
        items
            .iter()
            .any(|i| i["item"] == "user" && i["data"]["text"] == "and the tests too"),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["item"] == "assistant" && i["data"].to_string().contains("first answer")),
        "the first reply is kept: {items:?}"
    );
    assert!(items.iter().any(|i| i["item"] == "error"), "{items:?}");
    let (status, _, body) = get(addr, "/routes", &token);
    assert_eq!(status, 200);
    let routes: Value = serde_json::from_str(&body).unwrap();
    let cli = routes
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["candidates"].as_array().cloned().unwrap_or_default())
        .find(|c| c["provider"] == "claude_code")
        .unwrap();
    assert_ne!(cli["cooldown"], "ok", "{cli}");
}

/// The CLI's plan limit text is a usage limit, never the
/// CLI's own error: the router parks `claude_code` until its reset, as
/// `GET /routes` reads it, and the turn fails over to the next candidate
/// and ends done with its reply.
#[cfg(unix)]
#[test]
fn a_claude_plan_limit_fails_over_to_the_next_candidate_and_parks_the_cli() {
    let fallback = MockServer::start();
    fallback.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("from the fallback"));
    });
    let (_guard, addr, token) =
        start_server_with_rate_limited_claude_then(MAX_PLAN, Some(&fallback.base_url()));
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "LEGACY say hi", 1);
    let done = items
        .iter()
        .rev()
        .find(|i| i["item"] == "turn.done")
        .unwrap();
    assert_eq!(done["data"]["stop"]["type"], "end_turn", "{items:?}");
    assert!(
        !items.iter().any(|i| i["item"] == "error"),
        "no CLI error ends the turn: {items:?}"
    );
    let text: String = items
        .iter()
        .filter(|i| i["item"] == "text.delta")
        .filter_map(|i| i["data"]["text"].as_str())
        .collect();
    assert!(text.contains("from the fallback"), "{items:?}");
    let (status, _, body) = get(addr, "/routes", &token);
    assert_eq!(status, 200);
    let routes: Value = serde_json::from_str(&body).unwrap();
    let cli = routes
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["candidates"].as_array().cloned().unwrap_or_default())
        .find(|c| c["provider"] == "claude_code")
        .unwrap();
    assert_ne!(cli["cooldown"], "ok", "{cli}");
}

/// A normal reply that quotes the old limit notice is the model's text, not
/// the CLI's: it logs no `rate_limit` item.
#[cfg(unix)]
#[test]
fn a_normal_reply_quoting_the_limit_notice_logs_no_limit() {
    let (_guard, addr, token) = start_server_with_rate_limited_claude(MAX_PLAN);
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "ECHO say hi", 1);
    assert!(rate_limits(&items).is_empty(), "{items:?}");
}

/// A line with a status and nothing else still logs that status, and leaves
/// every other field out rather than inventing one.
#[cfg(unix)]
#[test]
fn a_bare_claude_rate_limit_line_logs_only_its_status() {
    let (_guard, addr, token) = start_server_with_rate_limited_claude(MAX_PLAN);
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "BARE say hi", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    assert_eq!(limits[0]["status"], "allowed");
    for field in ["window", "resets_at", "remaining", "utilization"] {
        assert!(limits[0][field].is_null(), "{field}: {}", limits[0]);
    }
}

/// A route with no rate-limit signal logs no item and its row keeps `{}`.
#[test]
fn a_turn_with_no_rate_limit_signal_logs_none() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("hi"));
    });
    let (_guard, port, token) = start_server(&server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "hello", 1);
    assert!(rate_limits(&items).is_empty(), "{items:?}");
    assert_eq!(session_row(addr, &id, &token)["rate_limits"], json!({}));
}

/// OpenAI-style `x-ratelimit-*` headers: one item per response, for the
/// window with the least left, its reset a duration from now; under a tenth
/// left reads `warning`.
#[test]
fn x_ratelimit_headers_log_the_tightest_window() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .header("x-ratelimit-limit-requests", "600")
            .header("x-ratelimit-remaining-requests", "599")
            .header("x-ratelimit-reset-requests", "100ms")
            .header("x-ratelimit-limit-tokens", "100000")
            .header("x-ratelimit-remaining-tokens", "5000")
            .header("x-ratelimit-reset-tokens", "6m0s")
            .body(text_sse("hi"));
    });
    let (_guard, port, token) = start_server(&server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let before = now_secs();
    let items = turn(addr, &id, &token, "hello", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    let limit = &limits[0];
    assert_eq!(limit["provider"], "local");
    assert_eq!(limit["window"], "tokens");
    assert_eq!(limit["remaining"], 5000);
    assert_eq!(limit["status"], "warning");
    let resets = limit["resets_at"].as_i64().expect("resets_at");
    assert!(
        (before + 360 - 5..=now_secs() + 360 + 5).contains(&resets),
        "{limit}"
    );
    assert_eq!(
        session_row(addr, &id, &token)["rate_limits"]["local"],
        *limit
    );
}

/// Anthropic's `anthropic-ratelimit-*` headers, their resets RFC 3339 times.
#[test]
fn anthropic_ratelimit_headers_log_the_tightest_window() {
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200)
            .header("content-type", "text/event-stream")
            .header("anthropic-ratelimit-requests-limit", "1000")
            .header("anthropic-ratelimit-requests-remaining", "999")
            .header("anthropic-ratelimit-requests-reset", "2030-01-01T00:00:01Z")
            .header("anthropic-ratelimit-tokens-limit", "50000")
            .header("anthropic-ratelimit-tokens-remaining", "20000")
            .header("anthropic-ratelimit-tokens-reset", "2030-01-01T14:30:00Z")
            .body(sse);
    });
    let config = format!(
        r#"
        [providers.anthropic]
        base_url = "{}"

        [routes.default]
        candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
        "#,
        server.base_url()
    );
    let (_guard, addr, token) = serve_in(
        tempfile::tempdir().unwrap(),
        &config,
        &[("OMNIX_ANTHROPIC_API_KEY", "test-key")],
    );
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "hello", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    let limit = &limits[0];
    assert_eq!(limit["provider"], "anthropic");
    assert_eq!(limit["window"], "tokens");
    assert_eq!(limit["remaining"], 20000);
    assert_eq!(limit["resets_at"], 1893508200);
    assert_eq!(limit["status"], "allowed");
}

/// A 429 is a hit limit: `rejected`, reset from `retry-after`, logged
/// before the turn ends on the error.
#[test]
fn a_429_logs_the_limit_as_hit() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(429)
            .header("retry-after", "30")
            .header("x-ratelimit-limit-requests", "600")
            .header("x-ratelimit-remaining-requests", "0")
            .json_body(json!({"error": {"message": "rate limited"}}));
    });
    let (_guard, port, token) = start_server(&server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let before = now_secs();
    let items = turn(addr, &id, &token, "hello", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    let limit = &limits[0];
    assert_eq!(limit["provider"], "local");
    assert_eq!(limit["status"], "rejected");
    assert_eq!(limit["window"], "requests");
    assert_eq!(limit["remaining"], 0);
    let resets = limit["resets_at"].as_i64().expect("resets_at");
    assert!((before + 25..=now_secs() + 35).contains(&resets), "{limit}");
    let at = items
        .iter()
        .position(|it| it["item"] == "rate_limit")
        .unwrap();
    let done = items
        .iter()
        .position(|it| it["item"] == "turn.done")
        .unwrap();
    assert!(at < done, "{items:?}");
}

/// A 429 naming no reset still says when it lifts: the time the router's
/// cooldown unparks the provider, so the client's banner never reads hit
/// for good.
#[test]
fn a_429_with_no_reset_says_when_the_cooldown_lifts() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(429)
            .json_body(json!({"error": {"message": "rate limited"}}));
    });
    let (_guard, port, token) = start_server(&server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let before = now_secs();
    let items = turn(addr, &id, &token, "hello", 1);
    let limits = rate_limits(&items);
    assert_eq!(limits.len(), 1, "{items:?}");
    assert_eq!(limits[0]["status"], "rejected");
    let resets = limits[0]["resets_at"].as_i64().expect("resets_at");
    assert!(resets > before, "{}", limits[0]);
}

/// An own-loop turn logs the limit once, not once per request, though each
/// response counts `remaining` down and re-bases its duration reset on its
/// own arrival, as a real API's headers do.
#[test]
fn a_turns_requests_counting_down_log_one_item() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .header("x-ratelimit-limit-tokens", "100000")
            .header("x-ratelimit-remaining-tokens", "50000")
            .header("x-ratelimit-reset-tokens", "6m0s")
            .body(tool_call_sse("t1", "list_dir", &json!({})));
    });
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .header("x-ratelimit-limit-tokens", "100000")
            .header("x-ratelimit-remaining-tokens", "49800")
            .header("x-ratelimit-reset-tokens", "5m58.2s")
            .body(text_sse("done"));
    });
    let (_guard, port, token) = start_server(&server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "hello", 1);
    assert!(
        items.iter().any(|it| it["item"] == "tool.result"),
        "{items:?}"
    );
    assert_eq!(rate_limits(&items).len(), 1, "{items:?}");
}

#[cfg(unix)]
fn account(addr: std::net::SocketAddr, token: &str) -> (Value, String) {
    let (status, _, body) = get(addr, "/account", token);
    assert_eq!(status, 200, "{body}");
    (serde_json::from_str(&body).unwrap(), body)
}

#[cfg(unix)]
fn provider<'a>(account: &'a Value, id: &str) -> &'a Value {
    account["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {account}"))
}

/// The plan comes from `claude auth status`, never from the credential
/// file (planted here with another plan), and nothing personal the CLI
/// printed (email, org) reaches the route; an API key route reads `api`
/// with no plan and the local server `local`. 401 without the token.
#[cfg(unix)]
#[test]
fn account_reports_the_claude_plan_from_the_cli_and_each_providers_kind() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"secret","subscriptionType":"pro"}}"#,
    )
    .unwrap();
    let claude = script(
        home.path(),
        "fake_claude.sh",
        &format!(
            "if [ \"$1\" = auth ] && [ \"$2\" = status ]; then printf '%s\\n' '{MAX_PLAN}'; fi\n"
        ),
    );
    let config = format!(
        r#"
        [providers.claude_code]
        binary = "{}"

        [routes.default]
        candidates = [{{ provider = "claude_code", model = "claude-test" }}]
        "#,
        claude.display()
    );
    let (_guard, addr, token) = serve_in(home, &config, &[("OMNIX_ANTHROPIC_API_KEY", "test-key")]);
    assert_eq!(get(addr, "/account", "").0, 401);

    let (account, body) = account(addr, &token);
    let cc = provider(&account, "claude_code");
    assert_eq!(cc["kind"], "plan", "{cc}");
    assert_eq!(cc["plan"], "max", "{cc}");
    assert_eq!(cc["logged_in"], true, "{cc}");
    let api = provider(&account, "anthropic");
    assert_eq!(api["kind"], "api", "{api}");
    assert_eq!(api["logged_in"], true, "{api}");
    assert!(api["plan"].is_null(), "{api}");
    assert_eq!(provider(&account, "local")["kind"], "local");
    for secret in ["someone@example.com", "org-1", "Example Org", "secret"] {
        assert!(!body.contains(secret), "{secret} leaked: {body}");
    }
}

/// A CLI that says it is logged out, or prints nothing it can parse, is a
/// plan provider with `logged_in: false` and no plan.
#[cfg(unix)]
#[test]
fn account_reads_a_logged_out_or_unreadable_claude_as_logged_out() {
    for status in [r#"{"loggedIn":false}"#, "not json at all"] {
        let home = tempfile::tempdir().unwrap();
        let claude = script(
            home.path(),
            "fake_claude.sh",
            &format!("printf '%s\\n' '{status}'\nexit 1\n"),
        );
        let config = format!(
            "[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
            claude.display()
        );
        let (_guard, addr, token) = serve_in(home, &config, &[]);
        let (account, _) = account(addr, &token);
        let cc = provider(&account, "claude_code");
        assert_eq!(cc["kind"], "plan", "{status}: {cc}");
        assert_eq!(cc["logged_in"], false, "{status}: {cc}");
        assert!(cc["plan"].is_null(), "{status}: {cc}");
    }
}

/// `codex login status` names how it is logged in, on stderr, and no plan:
/// a ChatGPT login is `plan` with no plan name, an API key login is `api`.
#[cfg(unix)]
#[test]
fn account_reads_codex_login_status() {
    for (said, kind) in [
        ("Logged in using ChatGPT", "plan"),
        ("Logged in using an API key - sk-proj-***ABCD", "api"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let codex = script(
            home.path(),
            "fake_codex.sh",
            &format!("if [ \"$1\" = login ] && [ \"$2\" = status ]; then echo '{said}' >&2; fi\n"),
        );
        let config = format!(
            "[providers.codex]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"codex\", model = \"gpt-test\" }}]\n",
            codex.display()
        );
        let (_guard, addr, token) = serve_in(home, &config, &[]);
        let (account, body) = account(addr, &token);
        let codex = provider(&account, "codex");
        assert_eq!(codex["kind"], kind, "{said}: {codex}");
        assert_eq!(codex["logged_in"], true, "{said}: {codex}");
        assert!(codex["plan"].is_null(), "{said}: {codex}");
        assert!(!body.contains("ABCD"), "{body}");
    }
}

/// A fake `claude` that answers its prompt with one `Bash` call, `b1`, then
/// waits. A child it starts in a session of its own, which a Stop's group
/// kill never reaches, holds its stdout open until the returned `go` file
/// exists, then prints `reply`: the CLI's own reply to a park, written after
/// the Stop answered it and before its output ends, whether or not a kill
/// took the CLI meanwhile. A CLI still alive then ends its run.
#[cfg(target_os = "linux")]
fn start_parking_claude(
    reply: &str,
) -> (
    ServerGuard,
    std::net::SocketAddr,
    String,
    std::path::PathBuf,
) {
    let home = tempfile::tempdir().unwrap();
    let go = home.path().join("go");
    let reply_file = home.path().join("reply.jsonl");
    std::fs::write(&reply_file, reply).unwrap();
    let body = format!(
        r#"IFS= read -r line
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cli-1"}}'
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"b1","name":"Bash","input":{{"command":"rm -rf build"}}}}]}}}}'
setsid sh -c 'while [ ! -f "{go}" ]; do sleep 0.02; done; cat "{reply}"; touch "{go}.done"' &
while [ ! -f "{go}.done" ]; do sleep 0.02; done
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"stopped","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
        go = go.display(),
        reply = reply_file.display()
    );
    let claude = script(home.path(), "fake_claude.sh", &body);
    let config = format!(
        "[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
        claude.display()
    );
    let (guard, addr, token) = serve_in(home, &config, &[]);
    (guard, addr, token, go)
}

/// Starts a turn on `start_parking_claude`'s CLI, parks a bridge request
/// (`route`, `body`) on it as the session's `omnix mcp` child would, then
/// Stops the turn and lets the CLI's reply through. Returns the bridge
/// request's answer and the log once the turn ended.
#[cfg(target_os = "linux")]
fn stop_a_bridge_park(reply: &str, route: &str, body: Value) -> (Value, Vec<Value>) {
    let (_guard, addr, token, go) = start_parking_claude(reply);
    let id = new_session(addr, &token);
    let (status, _, text) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go"}),
    );
    assert_eq!(status, 202, "{text}");
    let start = Instant::now();
    while !log_items(addr, &id, &token)
        .iter()
        .any(|it| it["item"] == "tool.call" && it["data"]["id"] == "b1")
    {
        assert!(start.elapsed() < POLL_BOUND, "the CLI never called b1");
        std::thread::sleep(POLL_EVERY);
    }
    let bridge = {
        let (path, token) = (format!("/sessions/{id}/{route}"), token.clone());
        std::thread::spawn(move || post(addr, &path, &token, &body))
    };
    let start = Instant::now();
    while session_row(addr, &id, &token)["awaiting"] != true {
        assert!(
            start.elapsed() < POLL_BOUND,
            "the bridge request never parked"
        );
        std::thread::sleep(POLL_EVERY);
    }
    let (status, _, text) = post(addr, &format!("/sessions/{id}/abort"), &token, &json!({}));
    assert_eq!(status, 204, "{text}");
    let (status, _, answer) = bridge.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    std::fs::write(&go, "").unwrap();
    let items = wait_for_turn_done(addr, &id, &token);
    (serde_json::from_str(&answer).unwrap(), items)
}

/// Every `tool.result` logged for `id`.
#[cfg(target_os = "linux")]
fn results_for<'a>(items: &'a [Value], id: &str) -> Vec<&'a Value> {
    items
        .iter()
        .filter(|it| it["item"] == "tool.result" && it["data"]["id"] == id)
        .collect()
}

/// A Stop answers a CLI call parked on its permission prompt as
/// an `aborted` denial, and the CLI may print its own reply before the kill
/// lands. That reply is the server's close, `closed: "aborted"`, as the
/// kill's would be, so a client reads the card as interrupted, never as the
/// CLI's own failure; and it is the call's one result.
#[cfg(target_os = "linux")]
#[test]
fn a_stop_on_a_parked_bridge_permission_closes_the_call_even_when_the_cli_answers_first() {
    let reply = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b1","is_error":true,"content":"aborted"}]}}"#;
    let (answer, items) = stop_a_bridge_park(
        &format!("{reply}\n"),
        "permission",
        json!({"tool": "Bash", "input": {"command": "rm -rf build"}, "tool_call_id": "b1"}),
    );
    assert_eq!(answer["allow"], false, "{answer}");
    assert_eq!(answer["reason"], "aborted", "{answer}");
    let results = results_for(&items, "b1");
    assert_eq!(results.len(), 1, "one result for the call: {items:?}");
    assert_eq!(results[0]["data"]["closed"], "aborted", "{items:?}");
    assert_eq!(results[0]["data"]["is_error"], true, "{items:?}");
}

/// The same Stop on an Omnix tool the CLI called through the bridge: the
/// bridge's own call is closed by the server before the CLI hears the
/// answer, and the CLI's call, which its CLI never answered, is closed on
/// the CLI's exit path.
#[cfg(target_os = "linux")]
#[test]
fn a_stop_on_a_parked_bridge_tool_closes_the_bridges_own_call() {
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hi\n*** End Patch";
    let (answer, items) = stop_a_bridge_park(
        "",
        "tool",
        json!({"name": "apply_patch", "input": {"patch": patch}}),
    );
    assert_eq!(answer["is_error"], true, "{answer}");
    let own = items
        .iter()
        .find(|it| it["item"] == "tool.call" && it["data"]["name"] == "apply_patch")
        .unwrap_or_else(|| panic!("the bridge logged no call: {items:?}"));
    let own_id = own["data"]["id"].as_str().unwrap();
    let results = results_for(&items, own_id);
    assert_eq!(results.len(), 1, "{items:?}");
    assert_eq!(results[0]["data"]["closed"], "aborted", "{items:?}");
    let cli = results_for(&items, "b1");
    assert_eq!(cli.len(), 1, "{items:?}");
    assert!(cli[0]["data"]["closed"].is_string(), "{items:?}");
}

// Per-turn file checkpoints and undo.
//
// Before a turn's first file write in a git tree the server snapshots the
// tree with `git stash create` plus the untracked files through a temporary
// index, and logs a `checkpoint` item `{turn, snapshot, repo}`; outside git
// it copies the prior contents into the run folder (`repo` null).
// `POST /sessions/{id}/turns/{turn}/undo` restores exactly the files that
// turn changed, never another file and never `.git`, answering 200
// `{files}` (paths relative to the session's cwd) and logging an `undo`
// item `{turn, files}`; 409 `{error}` naming a file that changed again since
// the turn, touching nothing. `POST /sessions/{id}/turns/{turn}/redo`
// reverses one undo the same way and logs a `redo` item `{turn, files}`.
// Each can be taken once: a second undo or a second redo is 409, and a
// turn with no checkpoint is 404.

/// Runs `git` in `dir` with a throwaway identity and returns its stdout.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A git repo holding `files`, all committed once.
fn committed_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git_in(dir.path(), &["init", "-q"]);
    // The server commits a worktree's changes as the repository's user, so
    // the repository names one: a machine with no git identity of its own
    // (a CI runner) refuses a commit otherwise.
    git_in(dir.path(), &["config", "user.name", "t"]);
    git_in(dir.path(), &["config", "user.email", "t@t"]);
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    git_in(dir.path(), &["add", "-A"]);
    git_in(dir.path(), &["commit", "-q", "-m", "base"]);
    dir
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

/// One `acceptEdits` turn in a new session on `cwd` whose model, served by
/// `mock_server`, applies `patch` once, then answers. Returns the server,
/// its address and token, the session id and the turn id `POST /turns`
/// answered, once the turn is done.
fn patch_turn(
    cwd: &Path,
    patch: &str,
) -> (ServerGuard, std::net::SocketAddr, String, String, String) {
    let (guard, addr, token, id, turn, _) = start_tool_turn(
        cwd,
        ("apply_patch", json!({"patch": patch})),
        "acceptEdits",
        false,
    );
    let items = wait_for_turn_done(addr, &id, &token);
    let result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert_eq!(result["data"]["is_error"], false, "{result}");
    (guard, addr, token, id, turn)
}

/// Starts a turn in `mode` on a new session on `cwd`, offered
/// `apply_patch` and `run_command`, whose model calls `call` once, then
/// answers after the call's result, holding that answer until the
/// returned model's `release` when `hold` is set. Returns as `patch_turn`
/// does, plus the model, without waiting for the turn.
fn start_tool_turn(
    cwd: &Path,
    call: (&str, Value),
    mode: &str,
    hold: bool,
) -> (
    ServerGuard,
    std::net::SocketAddr,
    String,
    String,
    String,
    HeldModel,
) {
    let first = tool_call_sse("p1", call.0, &call.1);
    let model = HeldModel::start(move |body| {
        if body.contains("\"role\":\"tool\"") {
            ("answer", text_sse("done"), hold)
        } else {
            ("call", first.clone(), false)
        }
    });
    let (guard, port, token) = start_server(&model.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({
            "capability": "default",
            "cwd": cwd.to_str().unwrap(),
            "tools": ["apply_patch", "run_command"],
        }),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "change the files", "mode": mode}),
    );
    assert_eq!(status, 202, "{body}");
    let turn = serde_json::from_str::<Value>(&body).unwrap()["turn"]
        .as_str()
        .unwrap()
        .to_string();
    (guard, addr, token, id, turn, model)
}

/// A turn whose model runs `argv` through `run_command` and then answers;
/// `during` runs once the command's result is logged, while the model's
/// answer is held, so the turn is still going. Returns once the turn is
/// done.
fn command_turn(
    cwd: &Path,
    argv: &[&str],
    during: impl FnOnce(),
) -> (ServerGuard, std::net::SocketAddr, String, String, String) {
    let (guard, addr, token, id, turn, model) = start_tool_turn(
        cwd,
        ("run_command", json!({"command": argv})),
        "bypassPermissions",
        true,
    );
    let start = Instant::now();
    let result = loop {
        let items = log_items(addr, &id, &token);
        if let Some(result) = items.iter().find(|it| it["item"] == "tool.result") {
            break result.clone();
        }
        assert!(start.elapsed() < POLL_BOUND, "{items:?}");
        std::thread::sleep(POLL_EVERY);
    };
    assert_eq!(result["data"]["is_error"], false, "{result}");
    during();
    model.release();
    wait_for_turn_done(addr, &id, &token);
    (guard, addr, token, id, turn)
}

/// The files the turn's `checkpoint.files` item lists.
fn checkpoint_files(addr: std::net::SocketAddr, token: &str, id: &str) -> Vec<String> {
    let items = log_items(addr, id, token);
    let item = items
        .iter()
        .rfind(|it| it["item"] == "checkpoint.files")
        .unwrap_or_else(|| panic!("a checkpoint.files item: {items:?}"));
    let done = items
        .iter()
        .rposition(|it| it["item"] == "turn.done")
        .unwrap();
    let at = items
        .iter()
        .rposition(|it| it["item"] == "checkpoint.files")
        .unwrap();
    assert!(at < done, "logged ahead of turn.done");
    sorted_files(&item["data"]["files"])
}

fn undo(addr: std::net::SocketAddr, token: &str, id: &str, turn: &str, verb: &str) -> (u16, Value) {
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns/{turn}/{verb}"),
        token,
        &json!({}),
    );
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

fn sorted_files(v: &Value) -> Vec<String> {
    let mut files: Vec<String> = v
        .as_array()
        .unwrap_or_else(|| panic!("no files array: {v}"))
        .iter()
        .map(|f| f.as_str().unwrap().replace('\\', "/"))
        .collect();
    files.sort();
    files
}

/// `apply_patch` keeps an updated file's last newline
/// and writes a new file with none, so the turn leaves `a.txt` as `ONE`
/// and a line end, and `new.txt` as `fresh`.
const EDIT_ADD_DELETE: &str = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Add File: new.txt\n+fresh\n*** Delete File: c.txt\n*** End Patch\n";

#[test]
fn an_undo_restores_the_turns_edits_adds_and_deletes_and_leaves_every_other_file_and_git_alone() {
    let repo = committed_repo(&[
        ("a.txt", "one\n"),
        ("c.txt", "gone\n"),
        ("dirty.txt", "base\n"),
        ("later.txt", "base\n"),
    ]);
    let cwd = repo.path();
    // An uncommitted edit of the user's own, older than the turn: the
    // snapshot must not bake it in or wipe it out.
    std::fs::write(cwd.join("dirty.txt"), "users own edit\n").unwrap();
    let head = git_in(cwd, &["rev-parse", "HEAD"]);
    let status_before = git_in(cwd, &["status", "--porcelain"]);

    let (_guard, addr, token, id, turn) = patch_turn(cwd, EDIT_ADD_DELETE);
    assert_eq!(
        read(cwd, "a.txt"),
        "ONE
"
    );
    assert!(cwd.join("new.txt").exists() && !cwd.join("c.txt").exists());

    let items = log_items(addr, &id, &token);
    let checkpoint = items
        .iter()
        .find(|it| it["item"] == "checkpoint")
        .unwrap_or_else(|| panic!("the turn's first write logs a checkpoint: {items:?}"));
    assert_eq!(checkpoint["data"]["turn"], turn.as_str(), "{checkpoint}");
    assert!(checkpoint["data"]["repo"].is_string(), "{checkpoint}");
    let snapshot = checkpoint["data"]["snapshot"].as_str().unwrap();
    assert_eq!(
        git_in(cwd, &["cat-file", "-t", snapshot]).trim(),
        "commit",
        "{checkpoint}"
    );
    let first_call = items
        .iter()
        .position(|it| it["item"] == "tool.result")
        .unwrap();
    let at = items
        .iter()
        .position(|it| it["item"] == "checkpoint")
        .unwrap();
    assert!(
        at < first_call,
        "the checkpoint precedes the write it guards"
    );

    // A file the turn never touched, changed by the user after the turn.
    std::fs::write(cwd.join("later.txt"), "changed after the turn\n").unwrap();

    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        sorted_files(&body["files"]),
        ["a.txt", "c.txt", "new.txt"],
        "{body}"
    );
    assert_eq!(read(cwd, "a.txt"), "one\n");
    assert_eq!(read(cwd, "c.txt"), "gone\n");
    assert!(
        !cwd.join("new.txt").exists(),
        "an added file is removed again"
    );
    assert_eq!(
        read(cwd, "dirty.txt"),
        "users own edit\n",
        "never another file"
    );
    assert_eq!(
        read(cwd, "later.txt"),
        "changed after the turn\n",
        "never another file"
    );

    assert_eq!(
        git_in(cwd, &["rev-parse", "HEAD"]),
        head,
        "HEAD never moves"
    );
    assert_eq!(
        git_in(cwd, &["stash", "list"]),
        "",
        "git stash create leaves no stash entry"
    );
    let status_after = git_in(cwd, &["status", "--porcelain"]);
    let expected: Vec<&str> = status_before
        .lines()
        .chain([" M later.txt"])
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let got: Vec<&str> = status_after
        .lines()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        got, expected,
        "the index and every other path read as before the turn"
    );

    let undo_item = log_items(addr, &id, &token)
        .into_iter()
        .find(|it| it["item"] == "undo")
        .expect("an undo logs an undo item");
    assert_eq!(undo_item["data"]["turn"], turn.as_str(), "{undo_item}");
    assert_eq!(
        sorted_files(&undo_item["data"]["files"]),
        ["a.txt", "c.txt", "new.txt"]
    );

    let (status, body) = undo(addr, &token, &id, "no-such-turn", "undo");
    assert_eq!(status, 404, "a turn with no checkpoint: {body}");
}

#[test]
fn an_undo_is_409_and_touches_nothing_when_a_file_the_turn_changed_changed_again() {
    let repo = committed_repo(&[("a.txt", "one\n"), ("c.txt", "gone\n")]);
    let cwd = repo.path();
    let (_guard, addr, token, id, turn) = patch_turn(cwd, EDIT_ADD_DELETE);

    std::fs::write(cwd.join("a.txt"), "ONE\nand the users line\n").unwrap();
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("a.txt"),
        "the refusal names the file that changed: {body}"
    );
    assert_eq!(read(cwd, "a.txt"), "ONE\nand the users line\n");
    assert_eq!(
        read(cwd, "new.txt"),
        "fresh",
        "a refused undo restores nothing at all"
    );
    assert!(
        !cwd.join("c.txt").exists(),
        "a refused undo restores nothing at all"
    );
    assert!(
        !log_items(addr, &id, &token)
            .iter()
            .any(|it| it["item"] == "undo"),
        "a refused undo logs nothing"
    );
}

#[test]
fn an_undo_restores_untracked_files_the_turn_edited_or_deleted() {
    let repo = committed_repo(&[("tracked.txt", "t\n")]);
    let cwd = repo.path();
    std::fs::write(cwd.join("u.txt"), "mine\n").unwrap();
    std::fs::write(cwd.join("v.txt"), "also mine\n").unwrap();
    let patch = "*** Begin Patch\n*** Update File: u.txt\n@@\n-mine\n+rewritten\n*** Delete File: v.txt\n*** End Patch\n";
    let (_guard, addr, token, id, turn) = patch_turn(cwd, patch);
    assert!(!cwd.join("v.txt").exists());

    // Untracked, created by the user after the turn: not the turn's.
    std::fs::write(cwd.join("w.txt"), "new of mine\n").unwrap();
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(sorted_files(&body["files"]), ["u.txt", "v.txt"], "{body}");
    assert_eq!(read(cwd, "u.txt"), "mine\n");
    assert_eq!(read(cwd, "v.txt"), "also mine\n");
    assert_eq!(read(cwd, "w.txt"), "new of mine\n", "never another file");
    assert_eq!(git_in(cwd, &["stash", "list"]), "");
}

#[test]
fn an_undo_outside_git_restores_from_the_snapshot_in_the_run_folder() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
    std::fs::write(cwd.join("c.txt"), "gone\n").unwrap();
    std::fs::write(cwd.join("other.txt"), "other\n").unwrap();
    let (_guard, addr, token, id, turn) = patch_turn(cwd, EDIT_ADD_DELETE);

    let items = log_items(addr, &id, &token);
    let checkpoint = items.iter().find(|it| it["item"] == "checkpoint").unwrap();
    assert!(checkpoint["data"]["repo"].is_null(), "{checkpoint}");
    assert_eq!(checkpoint["data"]["turn"], turn.as_str(), "{checkpoint}");
    assert!(
        !cwd.join(".git").exists(),
        "no repo is made in the user's folder"
    );

    std::fs::write(cwd.join("other.txt"), "changed after\n").unwrap();
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        sorted_files(&body["files"]),
        ["a.txt", "c.txt", "new.txt"],
        "{body}"
    );
    assert_eq!(read(cwd, "a.txt"), "one\n");
    assert_eq!(read(cwd, "c.txt"), "gone\n");
    assert!(!cwd.join("new.txt").exists());
    assert_eq!(
        read(cwd, "other.txt"),
        "changed after\n",
        "never another file"
    );
}

#[test]
fn a_redo_reapplies_the_turn_once_and_a_second_undo_or_redo_is_409() {
    let repo = committed_repo(&[("a.txt", "one\n"), ("c.txt", "gone\n")]);
    let cwd = repo.path();
    let (_guard, addr, token, id, turn) = patch_turn(cwd, EDIT_ADD_DELETE);

    assert_eq!(
        undo(addr, &token, &id, &turn, "redo").0,
        409,
        "nothing to redo before an undo"
    );
    assert_eq!(undo(addr, &token, &id, &turn, "undo").0, 200);
    assert_eq!(
        undo(addr, &token, &id, &turn, "undo").0,
        409,
        "an undo is taken once"
    );

    let (status, body) = undo(addr, &token, &id, &turn, "redo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        sorted_files(&body["files"]),
        ["a.txt", "c.txt", "new.txt"],
        "{body}"
    );
    assert_eq!(
        read(cwd, "a.txt"),
        "ONE
"
    );
    assert_eq!(read(cwd, "new.txt"), "fresh");
    assert!(!cwd.join("c.txt").exists());
    assert_eq!(
        undo(addr, &token, &id, &turn, "redo").0,
        409,
        "a redo is taken once"
    );

    let kinds: Vec<String> = log_items(addr, &id, &token)
        .iter()
        .filter(|it| it["item"] == "undo" || it["item"] == "redo")
        .map(|it| it["item"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["undo", "redo"], "refusals log nothing");
}

#[test]
fn an_undone_turn_reads_as_undone_after_a_restart_and_redoes_from_the_run_folder() {
    let repo = committed_repo(&[("a.txt", "one\n"), ("c.txt", "gone\n")]);
    let cwd = repo.path();
    let (mut guard, addr, token, id, turn) = patch_turn(cwd, EDIT_ADD_DELETE);
    assert_eq!(undo(addr, &token, &id, &turn, "undo").0, 200);

    // A fresh server on the same home: the undo is read back off the log.
    let _ = guard.child.kill();
    let _ = guard.child.wait();
    std::fs::remove_file(guard.home.path().join("serve.json")).unwrap();
    guard.child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", guard.home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(guard.home.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 409, "still undone after the restart: {body}");
    let (status, body) = undo(addr, &token, &id, &turn, "redo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        read(cwd, "a.txt"),
        "ONE
"
    );
    assert_eq!(read(cwd, "new.txt"), "fresh");
    assert!(!cwd.join("c.txt").exists());
}

/// A turn's files are the ones its own steps wrote: a file a command
/// wrote is one, logged in `checkpoint.files`; a file the user saved in
/// an editor while the turn ran (between the command and the answer) is
/// never one, tracked or not.
#[test]
fn an_undo_takes_back_what_a_command_wrote_but_never_a_file_the_user_saved_mid_turn() {
    let repo = committed_repo(&[("notes.md", "base\n")]);
    let cwd = repo.path().to_path_buf();
    let editor = cwd.clone();
    let (_guard, addr, token, id, turn) =
        command_turn(&cwd, &["sh", "-c", "echo made > cmd.txt"], move || {
            std::fs::write(editor.join("notes.md"), "saved mid turn\n").unwrap();
            std::fs::write(editor.join("scratch.txt"), "mine\n").unwrap();
        });
    assert_eq!(read(&cwd, "cmd.txt"), "made\n");
    assert!(
        log_items(addr, &id, &token)
            .iter()
            .any(|it| it["item"] == "checkpoint" && it["data"]["turn"] == turn.as_str()),
        "a command-only turn logs its checkpoint as it ends"
    );
    assert_eq!(checkpoint_files(addr, &token, &id), ["cmd.txt"]);

    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(sorted_files(&body["files"]), ["cmd.txt"], "{body}");
    assert!(!cwd.join("cmd.txt").exists());
    assert_eq!(
        read(&cwd, "notes.md"),
        "saved mid turn\n",
        "never the user's"
    );
    assert_eq!(read(&cwd, "scratch.txt"), "mine\n", "never the user's");
}

/// A nested repository the outer one does not ignore is a gitlink in the
/// snapshot; a command committing inside it moves that gitlink, which no
/// undo can write back, so it is left out and the turn's outer file still
/// comes back.
#[test]
fn an_undo_restores_the_outer_file_when_the_turn_also_committed_in_a_nested_repo() {
    let repo = committed_repo(&[("a.txt", "base\n")]);
    let cwd = repo.path().to_path_buf();
    let sub = cwd.join("sub");
    std::fs::create_dir(&sub).unwrap();
    git_in(&sub, &["init", "-q"]);
    git_in(&sub, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let (_guard, addr, token, id, turn) = command_turn(
        &cwd,
        &[
            "sh",
            "-c",
            "echo more >> a.txt && git -C sub -c user.name=t -c user.email=t@t commit -q --allow-empty -m two",
        ],
        || {},
    );
    assert_eq!(read(&cwd, "a.txt"), "base\nmore\n");
    assert_eq!(checkpoint_files(addr, &token, &id), ["a.txt"]);

    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(sorted_files(&body["files"]), ["a.txt"], "{body}");
    assert_eq!(read(&cwd, "a.txt"), "base\n");
}

/// A turn that swaps a file for a folder of the same name (or back)
/// changes both `x` and `x/y` in git's eyes; undo and redo each bring the
/// other shape back, in both directions.
#[test]
fn an_undo_and_redo_swap_a_file_and_a_folder_of_the_same_name() {
    let repo = committed_repo(&[("x", "was x\n")]);
    let cwd = repo.path();
    let (_guard, addr, token, id, turn) =
        command_turn(cwd, &["sh", "-c", "rm x && mkdir x && echo y > x/y"], || {});
    assert_eq!(checkpoint_files(addr, &token, &id), ["x", "x/y"]);
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(read(cwd, "x"), "was x\n");
    let (status, body) = undo(addr, &token, &id, &turn, "redo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(read(cwd, "x/y"), "y\n");

    std::fs::create_dir(cwd.join("d")).unwrap();
    std::fs::write(cwd.join("d/e"), "was e\n").unwrap();
    git_in(cwd, &["add", "-A"]);
    git_in(cwd, &["commit", "-q", "-m", "folder"]);
    let (_guard, addr, token, id, turn) =
        command_turn(cwd, &["sh", "-c", "rm -r d && echo d > d"], || {});
    assert_eq!(checkpoint_files(addr, &token, &id), ["d", "d/e"]);
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(read(cwd, "d/e"), "was e\n");
    let (status, body) = undo(addr, &token, &id, &turn, "redo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(read(cwd, "d"), "d\n");
}

/// A deleted symlink comes back as the same symlink and a deleted script
/// with its executable bit, so git reads the tree as clean again; a redo
/// compares the link itself, not the file it points at.
#[cfg(unix)]
#[test]
fn an_undo_brings_back_a_deleted_symlink_and_an_executables_mode() {
    use std::os::unix::fs::PermissionsExt;
    let repo = committed_repo(&[("a.txt", "a\n"), ("run.sh", "#!/bin/sh\n")]);
    let cwd = repo.path();
    std::fs::set_permissions(cwd.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a.txt", cwd.join("link")).unwrap();
    git_in(cwd, &["add", "-A"]);
    git_in(cwd, &["commit", "-q", "-m", "modes"]);
    let (_guard, addr, token, id, turn) = command_turn(cwd, &["rm", "run.sh", "link"], || {});
    assert!(!cwd.join("run.sh").exists());

    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(sorted_files(&body["files"]), ["link", "run.sh"], "{body}");
    assert_eq!(
        std::fs::read_link(cwd.join("link")).unwrap(),
        Path::new("a.txt")
    );
    let mode = std::fs::metadata(cwd.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "the script is executable again");
    assert_eq!(git_in(cwd, &["status", "--porcelain"]), "");

    let (status, body) = undo(addr, &token, &id, &turn, "redo");
    assert_eq!(status, 200, "{body}");
    assert!(std::fs::symlink_metadata(cwd.join("link")).is_err());
    assert!(!cwd.join("run.sh").exists());
}

/// A folder the turn wrote into and a later change swapped for a symlink
/// to a folder outside holding the same bytes: the undo refuses, so it
/// never deletes the file outside nor the folder that would leave empty.
#[cfg(unix)]
#[test]
fn an_undo_refuses_a_path_whose_folder_is_now_a_symlink() {
    let repo = committed_repo(&[("a.txt", "a\n")]);
    let cwd = repo.path();
    let (_guard, addr, token, id, turn) =
        command_turn(cwd, &["sh", "-c", "mkdir sub && echo x > sub/a.txt"], || {});
    assert_eq!(checkpoint_files(addr, &token, &id), ["sub/a.txt"]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("a.txt"), "x\n").unwrap();
    std::fs::remove_dir_all(cwd.join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.path(), cwd.join("sub")).unwrap();
    let (status, body) = undo(addr, &token, &id, &turn, "undo");
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("symlink"),
        "{body}"
    );
    assert_eq!(read(outside.path(), "a.txt"), "x\n");
}

/// An untracked file over the size cap is never hashed into the user's
/// object store: the snapshot leaves it out and keeps every other file.
#[test]
fn an_untracked_file_over_the_cap_is_never_snapshotted() {
    let repo = committed_repo(&[("a.txt", "one\n"), ("c.txt", "gone\n")]);
    let cwd = repo.path();
    std::fs::write(cwd.join("big.bin"), vec![7u8; 17 << 20]).unwrap();
    std::fs::write(cwd.join("small.txt"), "s\n").unwrap();
    let (_guard, addr, token, id, _turn) = patch_turn(cwd, EDIT_ADD_DELETE);
    let items = log_items(addr, &id, &token);
    let checkpoint = items.iter().find(|it| it["item"] == "checkpoint").unwrap();
    let snapshot = checkpoint["data"]["snapshot"].as_str().unwrap();
    let listed = git_in(cwd, &["ls-tree", "-r", "--name-only", snapshot]);
    let listed: Vec<&str> = listed.lines().collect();
    assert!(listed.contains(&"small.txt"), "{listed:?}");
    assert!(!listed.contains(&"big.bin"), "{listed:?}");
    assert_eq!(
        checkpoint_files(addr, &token, &id),
        ["a.txt", "c.txt", "new.txt"]
    );
}

/// A file an earlier turn snapshotted under the cap and the user then grew
/// past it is dropped from the session's index, so the next turn's snapshot
/// holds no stale bytes for it, and a turn that rewrites it under the cap
/// does not own it: its undo leaves the file as the turn wrote it.
#[test]
fn a_file_grown_past_the_cap_between_turns_is_never_the_next_turns() {
    let repo = committed_repo(&[("a.txt", "one\n")]);
    let cwd = repo.path();
    std::fs::write(cwd.join("data.txt"), "small\n").unwrap();
    let mock = MockServer::start();
    let tool_role = "\"role\":\"tool\"";
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                !body.contains(tool_role) && body.contains("turn two")
            });
        let argv = [
            "sh",
            "-c",
            "printf rewritten > data.txt; printf made > cmd.txt",
        ];
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "p1",
                "run_command",
                &json!({"command": argv}),
            ));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                body.contains(tool_role) || !body.contains("turn two")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({
            "capability": "default",
            "cwd": cwd.to_str().unwrap(),
            "tools": ["apply_patch", "run_command"],
        }),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let turn = |text: &str, done: usize| {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/turns"),
            &token,
            &json!({"text": text, "mode": "bypassPermissions"}),
        );
        assert_eq!(status, 202, "{body}");
        let start = Instant::now();
        loop {
            let items = log_items(addr, &id, &token);
            let count = items.iter().filter(|it| it["item"] == "turn.done").count();
            if count == done
                && !session_row(addr, &id, &token)["running"]
                    .as_bool()
                    .unwrap_or(false)
            {
                break;
            }
            assert!(start.elapsed() < POLL_BOUND, "{items:?}");
            std::thread::sleep(POLL_EVERY);
        }
        serde_json::from_str::<Value>(&body).unwrap()["turn"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Turn one only chats, but its snapshot still reads data.txt as small.
    turn("turn one", 1);
    std::fs::write(cwd.join("data.txt"), vec![b'x'; 17 << 20]).unwrap();
    let second = turn("turn two", 2);
    assert_eq!(read(cwd, "data.txt"), "rewritten");

    let items = log_items(addr, &id, &token);
    let checkpoint = items
        .iter()
        .find(|it| it["item"] == "checkpoint" && it["data"]["turn"] == second.as_str())
        .unwrap_or_else(|| panic!("turn two's checkpoint: {items:?}"));
    let snapshot = checkpoint["data"]["snapshot"].as_str().unwrap();
    let listed = git_in(cwd, &["ls-tree", "-r", "--name-only", snapshot]);
    assert!(
        !listed.lines().any(|l| l == "data.txt"),
        "no stale bytes for an over-cap file: {listed}"
    );
    assert_eq!(checkpoint_files(addr, &token, &id), ["cmd.txt"]);

    let (status, body) = undo(addr, &token, &id, &second, "undo");
    assert_eq!(status, 200, "{body}");
    assert_eq!(sorted_files(&body["files"]), ["cmd.txt"], "{body}");
    assert!(!cwd.join("cmd.txt").exists());
    assert_eq!(read(cwd, "data.txt"), "rewritten", "never turn one's bytes");
}

// A refusal ends the turn as an error
// on both lanes, one `error` item `{message, kind: "refusal"}` then
// `turn.done` with reason `refusal`.

/// The refusal's error item and the turn's end, asserted in that order.
fn assert_refused(items: &[Value]) {
    let errors = positions(items, "error");
    assert_eq!(errors.len(), 1, "{items:?}");
    let (at, error) = errors[0];
    assert_eq!(error["data"]["kind"], "refusal", "{error}");
    assert!(
        error["data"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{error}"
    );
    assert!(error["data"]["hook"].is_null() && error["data"]["notice"].is_null());
    let done = positions(items, "turn.done");
    assert_eq!(done.len(), 1, "{items:?}");
    assert!(at < done[0].0, "{items:?}");
    assert_eq!(done[0].1["data"]["stop"]["reason"], "refusal", "{items:?}");
}

/// A policy refusal from the claude CLI exits 0 with `is_error: false`.
#[cfg(unix)]
#[test]
fn a_claude_cli_refusal_logs_one_refusal_error_then_turn_done_refusal() {
    let home = tempfile::tempdir().unwrap();
    let claude = script(
        home.path(),
        "fake_claude.sh",
        r#"IFS= read -r line
printf '%s\n' '{"type":"system","subtype":"init","session_id":"cli-1"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"I cannot help with that."}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"stop_reason":"refusal","session_id":"cli-1","result":"I cannot help with that.","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    );
    let config = format!(
        r#"
        [providers.claude_code]
        binary = "{}"

        [routes.default]
        candidates = [{{ provider = "claude_code", model = "claude-test" }}]
        "#,
        claude.display()
    );
    let (_guard, addr, token) = serve_in(home, &config, &[]);
    let id = new_session(addr, &token);
    assert_refused(&turn(addr, &id, &token, "do the thing", 1));
}

/// An API-key route's `stop_reason: refusal` takes the same path.
#[test]
fn an_api_refusal_logs_one_refusal_error_then_turn_done_refusal() {
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"no\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse);
    });
    let config = format!(
        r#"
        [providers.anthropic]
        base_url = "{}"

        [routes.default]
        candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
        "#,
        server.base_url()
    );
    let (_guard, addr, token) = serve_in(
        tempfile::tempdir().unwrap(),
        &config,
        &[("OMNIX_ANTHROPIC_API_KEY", "test-key")],
    );
    let id = new_session(addr, &token);
    assert_refused(&turn(addr, &id, &token, "do the thing", 1));
    assert_eq!(session_row(addr, &id, &token)["state"], "error");
}

/// A refusal that names its category says so in the turn's
/// `error` item, still one item of kind `refusal`.
#[test]
fn an_api_refusal_with_a_category_names_it_in_the_error() {
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"cyber\",\"explanation\":\"exploit work\"}},\"usage\":{\"output_tokens\":0}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(sse);
    });
    let config = format!(
        r#"
        [providers.anthropic]
        base_url = "{}"

        [routes.default]
        candidates = [{{ provider = "anthropic", model = "claude-fable-5-2" }}]
        "#,
        server.base_url()
    );
    let (_guard, addr, token) = serve_in(
        tempfile::tempdir().unwrap(),
        &config,
        &[("OMNIX_ANTHROPIC_API_KEY", "test-key")],
    );
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "do the thing", 1);
    assert_refused(&items);
    let (_, error) = positions(&items, "error")[0];
    assert_eq!(
        error["data"]["message"],
        "the model refused (category cyber: exploit work)"
    );
}

// A CLI's own failure is one `error` item with its `kind`,
// then `turn.done` with reason `error`; never an `assistant` item or a
// `text.delta` holding the CLI's message.

/// The failed turn's error item, after asserting the shape around it.
#[cfg(unix)]
fn assert_cli_failed(items: &[Value], kind: &str) -> Value {
    assert!(positions(items, "assistant").is_empty(), "{items:?}");
    assert!(positions(items, "text.delta").is_empty(), "{items:?}");
    let errors = positions(items, "error");
    assert_eq!(errors.len(), 1, "{items:?}");
    let (at, error) = errors[0];
    assert_eq!(error["data"]["kind"], kind, "{error}");
    let done = positions(items, "turn.done");
    assert_eq!(done.len(), 1, "{items:?}");
    assert!(at < done[0].0, "{items:?}");
    assert_eq!(done[0].1["data"]["stop"]["reason"], "error", "{items:?}");
    error["data"].clone()
}

#[cfg(unix)]
fn serve_with_cli(provider: &str, body: &str) -> (ServerGuard, std::net::SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let cli = script(home.path(), "fake_cli.sh", body);
    let config = format!(
        "[providers.{provider}]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"{provider}\", model = \"m-test\" }}]\n",
        cli.display()
    );
    serve_in(home, &config, &[])
}

/// The lines the installed claude CLI printed with its OAuth session
/// expired: an `assistant` line holding the message, then an `is_error`
/// result under a `success` subtype, and exit 1.
#[cfg(unix)]
#[test]
fn an_expired_claude_login_logs_an_auth_error_with_its_fix_never_a_reply() {
    let (_guard, addr, token) = serve_with_cli(
        "claude_code",
        r#"IFS= read -r line
printf '%s\n' '{"type":"system","subtype":"init","session_id":"cli-1"}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Failed to authenticate: OAuth session expired and could not be refreshed"}]},"session_id":"cli-1","error":"authentication_failed","is_api_error_message":true}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error","session_id":"cli-1","result":"Failed to authenticate: OAuth session expired and could not be refreshed","usage":{"input_tokens":0,"output_tokens":0}}'
exit 1
"#,
    );
    let id = new_session(addr, &token);
    let error = assert_cli_failed(&turn(addr, &id, &token, "hi", 1), "auth");
    assert_eq!(
        error["message"],
        "Failed to authenticate: OAuth session expired and could not be refreshed\nrun claude login in a terminal, then send again"
    );
    assert_eq!(session_row(addr, &id, &token)["state"], "error");
}

/// A CLI that fails after real work keeps it: its reply is the turn's
/// `assistant` item before the error, and its usage is the turn's.
#[cfg(unix)]
#[test]
fn a_claude_cli_failing_after_work_logs_its_reply_and_usage_then_the_error() {
    let (_guard, addr, token) = serve_with_cli(
        "claude_code",
        r#"IFS= read -r line
printf '%s\n' '{"type":"system","subtype":"init","session_id":"cli-1"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"halfway there"}]}}'
printf '%s\n' '{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"cli-1","usage":{"input_tokens":7,"output_tokens":3}}'
exit 1
"#,
    );
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "hi", 1);
    let assistant = positions(&items, "assistant");
    assert_eq!(assistant.len(), 1, "{items:?}");
    assert_eq!(
        assistant[0].1["data"]["content"][0]["text"], "halfway there",
        "{items:?}"
    );
    let errors = positions(&items, "error");
    assert_eq!(errors.len(), 1, "{items:?}");
    assert!(assistant[0].0 < errors[0].0, "{items:?}");
    assert_eq!(errors[0].1["data"]["kind"], "cli", "{items:?}");
    let usage = positions(&items, "usage");
    assert_eq!(usage.len(), 1, "{items:?}");
    assert_eq!(usage[0].1["data"]["input"], 7, "{items:?}");
    assert_eq!(usage[0].1["data"]["output"], 3, "{items:?}");
}

#[cfg(unix)]
#[test]
fn a_claude_cli_that_exits_1_with_no_result_logs_a_cli_error() {
    let (_guard, addr, token) = serve_with_cli(
        "claude_code",
        "IFS= read -r line\necho 'something broke' >&2\nexit 1\n",
    );
    let id = new_session(addr, &token);
    let error = assert_cli_failed(&turn(addr, &id, &token, "hi", 1), "cli");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("something broke")),
        "{error}"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_codex_turn_logs_its_error_never_a_reply() {
    let (_guard, addr, token) = serve_with_cli(
        "codex",
        r#"cat > /dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"t-1"}'
printf '%s\n' '{"type":"turn.failed","error":{"message":"You have hit your usage limit."}}'
exit 1
"#,
    );
    let id = new_session(addr, &token);
    let error = assert_cli_failed(&turn(addr, &id, &token, "hi", 1), "rate_limit");
    assert_eq!(error["message"], "You have hit your usage limit.");
}

// The silence watchdog on CLI turns.
// `[server] stall_warn_secs` logs `turn.stalled {silent_secs}` while the
// turn runs; `stall_kill_secs` stops the CLI and frees the session.

/// A server whose fake `claude` goes silent: for 3 s on `NAP`, for 30 s on
/// `HANG`, before it answers `ok`; any other prompt answers at once.
#[cfg(unix)]
fn start_server_with_silent_claude(server: &str) -> (ServerGuard, std::net::SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let claude = script(
        home.path(),
        "fake_claude.sh",
        r#"IFS= read -r line
printf '%s\n' '{"type":"system","subtype":"init","session_id":"cli-1"}'
case "$line" in
  *NAP*) sleep 3 ;;
  *HANG*) sleep 30 ;;
esac
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"ok","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    );
    let config = format!(
        r#"
        [server]
        {server}

        [providers.claude_code]
        binary = "{}"

        [routes.default]
        candidates = [{{ provider = "claude_code", model = "claude-test" }}]
        "#,
        claude.display()
    );
    serve_in(home, &config, &[])
}

#[cfg(unix)]
#[test]
fn a_silent_cli_turn_logs_turn_stalled_before_it_ends() {
    let (_guard, addr, token) = start_server_with_silent_claude("stall_warn_secs = 1");
    let id = new_session(addr, &token);
    let items = turn(addr, &id, &token, "NAP then answer", 1);
    let stalled = positions(&items, "turn.stalled");
    assert_eq!(stalled.len(), 1, "{items:?}");
    assert_eq!(stalled[0].1["data"]["silent_secs"], 1, "{items:?}");
    let done = positions(&items, "turn.done");
    assert!(stalled[0].0 < done[0].0, "{items:?}");
    assert_eq!(done[0].1["data"]["stop"]["type"], "end_turn", "{items:?}");
}

#[cfg(unix)]
#[test]
fn a_cli_killed_for_silence_fails_its_turn_and_the_session_takes_the_next() {
    let (_guard, addr, token) = start_server_with_silent_claude("stall_kill_secs = 2");
    let id = new_session(addr, &token);
    let begun = Instant::now();
    let items = turn(addr, &id, &token, "HANG forever", 1);
    assert!(begun.elapsed() < Duration::from_secs(10), "{items:?}");
    let errors = positions(&items, "error");
    assert_eq!(errors.len(), 1, "{items:?}");
    assert_eq!(
        errors[0].1["data"]["message"],
        "the CLI went silent for 2s and was stopped"
    );
    let done = positions(&items, "turn.done");
    assert_eq!(done[0].1["data"]["stop"]["reason"], "error", "{items:?}");
    let items = turn(addr, &id, &token, "answer now", 2);
    let done = positions(&items, "turn.done");
    assert_eq!(done[1].1["data"]["stop"]["type"], "end_turn", "{items:?}");
}

/// A CLI waiting on a bridge decision is silent on purpose: a park longer
/// than `stall_kill_secs` neither warns nor kills, and the turn ends as the
/// CLI answers once the decision lands.
#[cfg(unix)]
#[test]
fn a_bridge_park_longer_than_the_stall_kill_neither_warns_nor_kills() {
    park_through_the_bridge(false);
}

/// The park's Notification hook runs on the user's wait, not the CLI's
/// silence: a hook slower than `stall_kill_secs` neither warns nor kills.
#[cfg(unix)]
#[test]
fn a_slow_notification_hook_on_a_bridge_park_is_not_silence() {
    park_through_the_bridge(true);
}

/// Drives one claude turn parked through the bridge's permission route and
/// allows it once the park outlasted the watchdog's kill (warn 1 s, kill
/// 2 s), asserting it neither warned nor killed. With `hook`, the session
/// cwd's Notification hook sleeps 3 s, then writes `hook.done`, and the
/// decision waits for that file, so the whole hook ran inside the park.
#[cfg(unix)]
fn park_through_the_bridge(hook: bool) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let hook_done = cwd.path().join("hook.done");
    if hook {
        let command = format!("sleep 3; touch '{}'", hook_done.display());
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude").join("settings.json"),
            json!({"hooks": {"Notification": [{"hooks": [{"type": "command", "command": command}]}]}})
                .to_string(),
        )
        .unwrap();
    }
    let go = home.path().join("go");
    let body = format!(
        r#"IFS= read -r line
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cli-1"}}'
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"b1","name":"Bash","input":{{"command":"rm -rf build"}}}}]}}}}'
while [ ! -f "{go}" ]; do sleep 0.02; done
printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"b1","content":"done"}}]}}}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
        go = go.display()
    );
    let claude = script(home.path(), "fake_claude.sh", &body);
    let config = format!(
        "[server]\nstall_warn_secs = 1\nstall_kill_secs = 2\n\n[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
        claude.display()
    );
    let (_guard, addr, token) = serve_in(home, &config, &[]);
    let (status, _, text) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{text}");
    let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, text) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go"}),
    );
    assert_eq!(status, 202, "{text}");
    let start = Instant::now();
    while !log_items(addr, &id, &token)
        .iter()
        .any(|it| it["item"] == "tool.call" && it["data"]["id"] == "b1")
    {
        assert!(start.elapsed() < POLL_BOUND, "no b1");
        std::thread::sleep(POLL_EVERY);
    }
    let bridge = {
        let (path, token) = (format!("/sessions/{id}/permission"), token.clone());
        std::thread::spawn(move || {
            post(
                addr,
                &path,
                &token,
                &json!({"tool": "Bash", "input": {"command": "rm -rf build"}, "tool_call_id": "b1"}),
            )
        })
    };
    let tool_call_id = wait_for_approval(addr, &id, &token);
    if hook {
        let start = Instant::now();
        while !hook_done.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the hook never ran"
            );
            std::thread::sleep(POLL_EVERY);
        }
    } else {
        // The park itself is what is held: longer than the 2 s kill.
        std::thread::sleep(Duration::from_secs(4));
    }
    let (status, _, text) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{text}");
    let (status, _, answer) = bridge.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    std::fs::write(&go, "").unwrap();
    let items = wait_for_turns(addr, &id, &token, 1);
    assert!(positions(&items, "turn.stalled").is_empty(), "{items:?}");
    assert!(positions(&items, "error").is_empty(), "{items:?}");
    let done = positions(&items, "turn.done");
    assert_eq!(done[0].1["data"]["stop"]["type"], "end_turn", "{items:?}");
}

/// A background child that ended while its
/// parent's turn waited on a decision, and whose hand back the stopped
/// server held only in memory, gets its `agent_done` back after a restart.
/// It is not written into the parked turn; it lands ahead of the parent's
/// next `user` item.
#[test]
fn a_handback_waiting_on_a_parked_parent_survives_a_restart() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent goes on"));
    });
    let (mut guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(addr, "/sessions", &token, &json!({"capability": "default"}));
    assert_eq!(status, 200, "{body}");
    let parent = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = guard.child.kill();
    let _ = guard.child.wait();
    std::fs::remove_file(guard.home.path().join("serve.json")).unwrap();

    // The parent spawned a background child, then parked on a patch; the
    // child ended while it waited, and the server stopped before the hand
    // back could land.
    let runs = guard.home.path().join("runs");
    let append = |id: &str, lines: &[Value]| {
        let path = runs.join(id).join("log.jsonl");
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(path, text).unwrap();
    };
    let child = "ffffffff00000001";
    // A second child whose hand back already landed before the park.
    let delivered = "ffffffff00000002";
    append(
        &parent,
        &[
            json!({"item": "user", "data": {"text": "spawn a helper, then patch"}}),
            json!({"item": "assistant", "data": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "s1", "name": "spawn_agent", "input": {"task": "look", "description": "Look", "background": true}},
                {"type": "tool_use", "id": "x1", "name": "apply_patch", "input": {"patch": "p"}}]}}),
            json!({"item": "tool.call", "data": {"id": "s1", "name": "spawn_agent", "input": {"task": "look", "description": "Look", "background": true}}}),
            json!({"item": "tool.result", "data": {"id": "s1", "name": "spawn_agent", "is_error": false, "content": {"child_id": child, "text": null}}}),
            json!({"item": "tool.call", "data": {"id": "s2", "name": "spawn_agent", "input": {"task": "peek", "description": "Peek", "background": true}}}),
            json!({"item": "tool.result", "data": {"id": "s2", "name": "spawn_agent", "is_error": false, "content": {"child_id": delivered, "text": null}}}),
            json!({"item": "tool.call", "data": {"id": "d2", "name": "agent_done", "input": {"child_id": delivered}}}),
            json!({"item": "tool.result", "data": {"id": "d2", "name": "agent_done", "is_error": false, "content": {"child_id": delivered, "text": "peeked", "aborted": false}}}),
            json!({"item": "tool.call", "data": {"id": "x1", "name": "apply_patch", "input": {"patch": "p"}}}),
            json!({"item": "approval.needed", "data": {"approval_id": "a1", "tool_call_id": "x1", "name": "apply_patch", "input": {"patch": "p"}}}),
        ],
    );
    let header = std::fs::read_to_string(runs.join(&parent).join("log.jsonl"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    for (id, says) in [(child, "child found it"), (delivered, "peeked")] {
        std::fs::create_dir_all(runs.join(id)).unwrap();
        let own = header.replace(&parent, id);
        std::fs::write(runs.join(id).join("log.jsonl"), format!("{own}\n")).unwrap();
        append(
            id,
            &[
                json!({"item": "session", "data": {"parent": parent, "kind": "agent", "tools": []}}),
                json!({"item": "user", "data": {"text": "look"}}),
                json!({"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": says}]}}),
                json!({"item": "turn.done", "data": {"stop": {"type": "end_turn"}}}),
            ],
        );
    }

    guard.child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", guard.home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(guard.home.path());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let is_done = |i: &Value| i["item"] == "tool.call" && i["data"]["name"] == "agent_done";
    assert!(
        !log_items(addr, &parent, &token)
            .iter()
            .any(|i| is_done(i) && i["data"]["input"]["child_id"] == child),
        "never written into the parked turn"
    );

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent}/turns"),
        &token,
        &json!({"text": "go on"}),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turn_done(addr, &parent, &token);
    let landed = items
        .iter()
        .position(|i| is_done(i) && i["data"]["input"]["child_id"] == child)
        .expect("the hand back came back after the restart");
    let prompt = items
        .iter()
        .position(|i| i["item"] == "user" && i["data"]["text"] == "go on")
        .unwrap();
    assert!(landed < prompt, "{items:#?}");
    let result = items
        .iter()
        .find(|i| {
            i["item"] == "tool.result"
                && i["data"]["name"] == "agent_done"
                && i["data"]["content"]["child_id"] == child
        })
        .unwrap();
    assert_eq!(result["data"]["content"]["text"], "child found it");
    assert_eq!(result["data"]["content"]["aborted"], false);
    // The hand back delivered before the park is never sent again.
    let sent = items
        .iter()
        .filter(|i| is_done(i) && i["data"]["input"]["child_id"] == delivered)
        .count();
    assert_eq!(sent, 1, "{items:#?}");
}

/// `POST /sessions/{id}/compact` runs the own summariser out of
/// turn and logs one `compaction` item; an unknown session is a 404.
#[test]
fn a_compact_post_logs_one_compaction_item_out_of_turn() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| body_str(r).contains("\"stream\":true"));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| !body_str(r).contains("\"stream\":true"));
        then.status(200).json_body(json!({
            "choices": [{"message": {"content": "the gist"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    for n in 1..=4 {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/turns"),
            &token,
            &json!({"text": format!("message {n}")}),
        );
        assert_eq!(status, 202, "{body}");
        let start = Instant::now();
        loop {
            let items = wait_for_turn_done(addr, &id, &token);
            if items.iter().filter(|i| i["item"] == "turn.done").count() == n
                && !session_row(addr, &id, &token)["running"]
                    .as_bool()
                    .unwrap_or(false)
            {
                break;
            }
            assert!(start.elapsed() < POLL_BOUND, "turn {n} never ended");
            std::thread::sleep(POLL_EVERY);
        }
    }

    let (status, _, body) = post(addr, &format!("/sessions/{id}/compact"), &token, &json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["compacted"],
        true
    );
    let items = wait_for_turn_done(addr, &id, &token);
    let compactions: Vec<&Value> = items.iter().filter(|i| i["item"] == "compaction").collect();
    assert_eq!(compactions.len(), 1, "{items:?}");
    assert_eq!(compactions[0]["data"]["content"], "the gist");

    let (status, _, _) = post(addr, "/sessions/nope/compact", &token, &json!({}));
    assert_eq!(status, 404);
}

/// `POST /sessions/{id}/handoff` on the anthropic
/// fixture drafts a prompt for a fresh session through the summariser.
/// It answers 409 while a turn runs, logs one priced
/// `usage` item of kind `handoff`, and answers 429 within 30 s of the last
/// one; 409 before any message and 404 for no session.
#[test]
fn a_handoff_post_drafts_a_prompt_logs_its_usage_and_waits_between_drafts() {
    let sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":1}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"working on it"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|event| format!("{event}\n\n"))
    .concat();
    let sections = [
        "## What was being done\nFixing the parser.",
        "## What is done\nNothing yet.",
        "## What is next\nThe lexer.",
        "## Open questions\nNone.",
    ]
    .join("\n\n");
    // The turn's reply is held while a handoff is asked for mid turn.
    let model = HeldModel::start(move |body| {
        if body.contains("\"stream\":true") {
            ("turn", sse.clone(), true)
        } else if body.contains("handoff note")
            // The user's turn, as the handoff's fenced record heads it
            // (`[<delimiter> user]`, a JSON escaped newline, the text).
            && body.contains(" user]\\nfix the parser")
        {
            let summary = json!({
                "content": [{"type": "text", "text": sections}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1000, "output_tokens": 100}
            });
            ("summary", summary.to_string(), false)
        } else {
            ("unexpected", String::new(), false)
        }
    });
    let config = format!(
        r#"
        [providers.anthropic]
        base_url = "{}"

        [routes.default]
        candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
        "#,
        model.base_url()
    );
    let (_guard, addr, token) = serve_in(
        tempfile::tempdir().unwrap(),
        &config,
        &[("OMNIX_ANTHROPIC_API_KEY", "test-key")],
    );
    let id = new_session(addr, &token);
    let handoff = || {
        let (status, _, body) = post(addr, &format!("/sessions/{id}/handoff"), &token, &json!({}));
        (
            status,
            serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        )
    };
    let (status, body) = handoff();
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "The session has nothing to hand off yet.");

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "fix the parser"}),
    );
    assert_eq!(status, 202, "{body}");
    let (status, body) = handoff();
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["error"],
        "A turn is running; ask for a handoff once it ends."
    );
    model.release();
    let before = wait_for_turns(addr, &id, &token, 1).len();

    let (status, body) = handoff();
    assert_eq!(status, 200, "{body}");
    assert_eq!(model.calls_to("summary"), 1);
    let want = [
        "Continue this work from an earlier session.",
        "## What was being done\nFixing the parser.",
        "## What is done\nNothing yet.",
        "## What is next\nThe lexer.",
        "## Files read and changed\n- none",
        "## Open questions\nNone.",
    ]
    .join("\n\n");
    assert_eq!(body["text"], want);
    let items = log_items(addr, &id, &token);
    assert_eq!(items.len(), before + 1, "one usage item");
    let usage = &items[before]["data"];
    assert_eq!(items[before]["item"], "usage");
    assert_eq!(usage["kind"], "handoff");
    assert_eq!(
        (usage["input"].as_u64(), usage["output"].as_u64()),
        (Some(1000), Some(100))
    );
    assert!(
        usage["cost_usd"].as_f64().is_some_and(|c| c > 0.0),
        "{usage}"
    );
    assert!(usage["drafted_at"].as_u64().is_some(), "{usage}");

    let (status, body) = handoff();
    assert_eq!(status, 429, "{body}");
    let said = body["error"].as_str().unwrap();
    assert!(said.starts_with("A handoff was drafted "), "{said}");
    assert_eq!(log_items(addr, &id, &token).len(), before + 1);

    let (status, _, _) = post(addr, "/sessions/nope/handoff", &token, &json!({}));
    assert_eq!(status, 404);
}

/// Two handoffs of one session posted together draft once;
/// the other answers 409 while the first drafts, so one completion is spent.
#[test]
fn two_handoffs_posted_together_draft_once() {
    let sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":1}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|event| format!("{event}\n\n"))
    .concat();
    // The summary is held until one of the two posts has answered, so the
    // other always arrives while the first drafts.
    let model = HeldModel::start(move |body| {
        if body.contains("\"stream\":true") {
            ("turn", sse.clone(), false)
        } else {
            let summary = json!({
                "content": [{"type": "text", "text": "## Open questions\nNone."}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            });
            ("summary", summary.to_string(), true)
        }
    });
    let config = format!(
        r#"
        [providers.anthropic]
        base_url = "{}"

        [routes.default]
        candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
        "#,
        model.base_url()
    );
    let (_guard, addr, token) = serve_in(
        tempfile::tempdir().unwrap(),
        &config,
        &[("OMNIX_ANTHROPIC_API_KEY", "test-key")],
    );
    let id = new_session(addr, &token);
    turn(addr, &id, &token, "fix the parser", 1);
    let posts: Vec<_> = (0..2)
        .map(|_| {
            let (id, token) = (id.clone(), token.clone());
            std::thread::spawn(move || {
                post(addr, &format!("/sessions/{id}/handoff"), &token, &json!({}))
            })
        })
        .collect();
    model.wait_held(1);
    let start = Instant::now();
    while !posts.iter().any(|p| p.is_finished()) {
        assert!(start.elapsed() < POLL_BOUND, "neither handoff answered");
        std::thread::sleep(POLL_EVERY);
    }
    model.release();
    let mut answers: Vec<(u16, String)> = posts
        .into_iter()
        .map(|p| {
            let (status, _, body) = p.join().unwrap();
            (status, body)
        })
        .collect();
    answers.sort();
    assert_eq!(answers[0].0, 200, "{answers:?}");
    assert_eq!(answers[1].0, 409, "{answers:?}");
    assert_eq!(
        serde_json::from_str::<Value>(&answers[1].1).unwrap()["error"],
        "A handoff of this session is already being drafted."
    );
    assert_eq!(model.calls_to("summary"), 1);
    let usages = log_items(addr, &id, &token)
        .into_iter()
        .filter(|i| i["item"] == "usage" && i["data"]["kind"] == "handoff")
        .count();
    assert_eq!(usages, 1);
}

/// A settings file that does not parse is refused
/// loudly and safely. The first turn logs one `error` item with `kind:
/// "settings"` naming the file, once per session, and every call parks,
/// a reader on a `bypassPermissions` turn included, since the broken
/// file's own deny rules (a `Read(.env)`) cannot be read.
#[test]
fn a_refused_settings_file_logs_one_settings_error_and_parks_even_a_reader() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        r#"{"permissions": {"deny": ["Read(.env)"],"#,
    )
    .unwrap();
    std::fs::write(cwd.path().join(".env"), "SECRET=1\n").unwrap();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "read_file", &json!({"path": ".env"})));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });

    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "read the env file", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &id, &token);
    let deadline = Instant::now() + POLL_BOUND;
    while session_row(addr, &id, &token)["running"] != false && Instant::now() < deadline {
        std::thread::sleep(POLL_EVERY);
    }
    let items = log_items(addr, &id, &token);
    assert!(
        !items
            .iter()
            .any(|it| it["item"] == "tool.result" && it["data"].to_string().contains("SECRET")),
        "a reader on a refused settings file must wait for approval: {items:?}"
    );
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": false, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    wait_for_turns(addr, &id, &token, 1);
    let items = turn(addr, &id, &token, "and now?", 2);

    let settings: Vec<&Value> = items
        .iter()
        .filter(|it| it["item"] == "error" && it["data"]["kind"] == "settings")
        .collect();
    assert_eq!(settings.len(), 1, "{items:?}");
    let message = settings[0]["data"]["message"].as_str().unwrap();
    assert!(message.contains("settings.json"), "{message}");
    let user = items.iter().position(|it| it["item"] == "user").unwrap();
    let error = items
        .iter()
        .position(|it| it["data"]["kind"] == "settings")
        .unwrap();
    assert!(user < error, "logged after the first user item: {items:?}");
}

/// On the claude_code route a refused settings file
/// reaches the CLI as `--permission-mode dontAsk`, every built-in that is
/// not a reader in `--disallowedTools` and `--strict-mcp-config`, so the
/// CLI's own allow rules cannot run anything but a read.
#[cfg(unix)]
#[test]
fn a_refused_settings_file_leaves_the_claude_cli_only_reads() {
    let (_guard, port, token, log) = start_server_with_fake_claude();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(cwd.path().join(".claude").join("settings.json"), "not json").unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202);
    wait_for_turns(addr, &id, &token, 1);

    let calls = cli_calls(&log);
    let argv = argv(&calls[0]);
    let value = |flag: &str| {
        let at = argv
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("no {flag}: {argv:?}"));
        argv[at + 1].clone()
    };
    assert_eq!(value("--permission-mode"), "dontAsk", "{argv:?}");
    let refused = value("--disallowedTools");
    let refused: Vec<&str> = refused.split(',').collect();
    for tool in [
        "Bash",
        "Edit",
        "Write",
        "MultiEdit",
        "NotebookEdit",
        "WebFetch",
        "WebSearch",
        "Agent",
        "Task",
        "Skill",
        "SlashCommand",
        "ExitPlanMode",
        "EnterPlanMode",
        "KillShell",
        "BashOutput",
        "TodoWrite",
    ] {
        assert!(refused.contains(&tool), "{tool} not refused: {argv:?}");
    }
    assert!(!refused.contains(&"Read"), "{argv:?}");
    assert!(argv.iter().any(|a| a == "--strict-mcp-config"), "{argv:?}");
}

/// The once per session `settings` items are keyed on
/// their message, so a notice (a project's `disableAllHooks`) logged on the
/// first turn never hides a refusal (a local file broken later), and each
/// shows once.
#[test]
fn a_settings_notice_and_a_refusal_both_show_once() {
    let mock_server = MockServer::start();
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        r#"{"disableAllHooks": true}"#,
    )
    .unwrap();
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    turn(addr, &id, &token, "one", 1);
    // The local file breaks after the notice was logged: its refusal
    // must still show on the next turn.
    std::fs::write(
        cwd.path().join(".claude").join("settings.local.json"),
        "not json",
    )
    .unwrap();
    turn(addr, &id, &token, "two", 2);
    let items = turn(addr, &id, &token, "three", 3);

    let settings: Vec<&Value> = items
        .iter()
        .filter(|it| it["item"] == "error" && it["data"]["kind"] == "settings")
        .collect();
    assert_eq!(settings.len(), 2, "{items:?}");
    assert!(
        settings.iter().any(|it| it["data"]["notice"] == true
            && it["data"]["message"]
                .as_str()
                .unwrap()
                .contains("disableAllHooks")),
        "{settings:?}"
    );
    assert!(
        settings.iter().any(|it| it["data"]["notice"] != true
            && it["data"]["message"]
                .as_str()
                .unwrap()
                .contains("settings.local.json")),
        "{settings:?}"
    );
}

/// A server whose `classify` route names its own priced
/// model, so a turn in `auto` reaches the classifier on the same fake.
fn start_server_with_classifier(local_base_url: &str) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]

            [routes.classify]
            candidates = [{{ provider = "local", model = "judge-model" }}]

            [prices.judge-model]
            input = 1.0
            output = 1.0
            cache_read = 0.0
            cache_write = 0.0
            "#
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

/// Auto mode, through the real server: a turn in `auto` whose write
/// the classifier allows runs it unasked; the log reads `tool.call`, then
/// `auto.decision` naming the classifier's model, then `tool.result`; and
/// the classifier's cost is in the turn's `usage` item.
#[test]
fn an_auto_turn_logs_the_classifiers_decision_and_counts_its_cost() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let judged = |req: &HttpMockRequest| body_str(req).contains("permission classifier");
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(judged);
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "{\"verdict\": \"allow\", \"reason\": \"a new file the user asked for\"}"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 20}
        }));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                !judged(req) && !body_str(req).contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                !judged(req) && body_str(req).contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("added it"));
    });

    let (_guard, port, token) = start_server_with_classifier(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file", "mode": "auto"}),
    );
    assert_eq!(status, 202, "{body}");

    let items = wait_for_turn_done(addr, &id, &token);
    assert!(cwd.path().join("new.txt").exists(), "{items:?}");
    let kinds: Vec<&str> = items
        .iter()
        .filter_map(|it| it["item"].as_str())
        .filter(|k| {
            matches!(
                *k,
                "tool.call" | "auto.decision" | "tool.result" | "approval.needed"
            )
        })
        .collect();
    assert_eq!(kinds, ["tool.call", "auto.decision", "tool.result"]);
    let decision = items
        .iter()
        .find(|it| it["item"] == "auto.decision")
        .unwrap();
    assert_eq!(
        decision["data"],
        json!({"call_id": "t1", "verdict": "allow", "reason": "a new file the user asked for", "model": "judge-model"})
    );
    let usage = items.iter().find(|it| it["item"] == "usage").unwrap();
    assert!(usage["data"]["input"].as_u64().unwrap() >= 1000, "{usage}");
    let cost = usage["data"]["cost_usd"].as_f64().unwrap();
    assert!(cost >= 0.00102 - 1e-9, "{usage}");
}

/// The `id:` and `event:` of every whole frame in a raw SSE buffer, in
/// order; a frame with no `id:` line reads `None`.
fn sse_ids(buf: &str) -> Vec<(Option<u64>, String)> {
    buf.split("\n\n")
        .filter_map(|frame| {
            let mut id = None;
            let mut kind = None;
            for line in frame.lines() {
                if let Some(v) = line.strip_prefix("id: ") {
                    id = v.trim().parse().ok();
                } else if let Some(k) = line.strip_prefix("event: ") {
                    kind = Some(k.to_string());
                }
            }
            Some((id, kind?))
        })
        .collect()
}

/// Reads a session stream from `after` (a `Last-Event-ID`, none for a
/// whole replay) until `turn.done` passes or 10 s go by.
fn read_session_stream(
    addr: std::net::SocketAddr,
    id: &str,
    token: &str,
    after: Option<u64>,
) -> String {
    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let resume = after
        .map(|s| format!("Last-Event-ID: {s}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET /sessions/{id}/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n{resume}\r\n"
    );
    events.write_all(req.as_bytes()).unwrap();
    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while !collected.contains("event: turn.done") && start.elapsed() < POLL_BOUND {
        match events.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(e) if is_wait(&e) => continue,
            Err(_) => break,
        }
    }
    collected
}

/// `tool.delta` is a log item like any other (`docs/omnix.md` 4.10): appended,
/// numbered, sent live with its `seq` as the frame's `id`, and replayed to
/// a stream that resumes past its `tool.call`.
#[test]
fn a_tool_delta_is_numbered_live_and_replayed_on_a_resume() {
    let cwd = tempfile::tempdir().unwrap();
    let (_guard, addr, token, id, _turn, _model) = start_tool_turn(
        cwd.path(),
        (
            "run_command",
            json!({"command": ["sh", "-c", "sleep 1; echo DELTA-MARK"]}),
        ),
        "bypassPermissions",
        false,
    );

    let live = read_session_stream(addr, &id, &token, None);
    let frames = sse_ids(&live);
    let delta = frames
        .iter()
        .find(|(_, kind)| kind == "tool.delta")
        .unwrap_or_else(|| panic!("no tool.delta frame: {live}"));
    let delta_seq = delta
        .0
        .unwrap_or_else(|| panic!("a tool.delta frame with no id: {live}"));
    wait_for_turn_done(addr, &id, &token);

    let (status, _, body) = get(addr, &format!("/sessions/{id}/log?after=0"), &token);
    assert_eq!(status, 200, "{body}");
    let items = serde_json::from_str::<Value>(&body).unwrap()["items"].clone();
    let items = items.as_array().unwrap();
    let logged = items
        .iter()
        .find(|i| i["item"] == "tool.delta")
        .unwrap_or_else(|| panic!("no tool.delta in the log: {items:?}"));
    assert_eq!(logged["seq"].as_u64(), Some(delta_seq), "{logged}");
    assert!(
        logged["data"]["text"]
            .as_str()
            .unwrap()
            .contains("DELTA-MARK")
    );
    let call_seq = items
        .iter()
        .find(|i| i["item"] == "tool.call")
        .and_then(|i| i["seq"].as_u64())
        .unwrap();

    let resumed = read_session_stream(addr, &id, &token, Some(call_seq));
    assert!(
        sse_ids(&resumed).contains(&(Some(delta_seq), "tool.delta".to_string())),
        "{resumed}"
    );
}

/// Polls until the session parks on the call `want`.
fn wait_for_approval_of(addr: std::net::SocketAddr, id: &str, token: &str, want: &str) -> Value {
    let start = Instant::now();
    loop {
        let (_, _, body) = get(addr, &format!("/sessions/{id}"), token);
        let items: Value = serde_json::from_str(&body).unwrap_or_default();
        let found = items.as_array().and_then(|arr| {
            arr.iter()
                .find(|it| it["item"] == "approval.needed" && it["data"]["tool_call_id"] == want)
                .cloned()
        });
        if let Some(item) = found
            && get(
                addr,
                &format!("/sessions/{id}/wait?until=parked&timeout=1"),
                token,
            )
            .0 == 200
        {
            return item;
        }
        if start.elapsed() > POLL_BOUND {
            panic!("the session never parked on {want}: last body {body}");
        }
        std::thread::sleep(POLL_EVERY);
    }
}

/// `POST /sessions/{id}/sandbox` sets the row's mode, keeps
/// it beside the log, answers a bad body 400 and an unknown session 404,
/// and a fork starts from the same choice.
#[test]
fn the_sandbox_route_sets_the_rows_mode_and_a_fork_keeps_it() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let (guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let row = session_row(addr, &id, &token);
    let sandbox = &row["sandbox"];
    assert!(sandbox["mode"].is_string(), "{row}");
    assert!(sandbox["enforcement"].is_string(), "{row}");

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/sandbox"),
        &token,
        &json!({"mode": "read-only"}),
    );
    assert_eq!(status, 200, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["id"], id.as_str());
    assert_eq!(answer["sandbox"]["mode"], "read-only");
    assert_ne!(answer["sandbox"]["enforcement"], "none");
    assert_eq!(
        session_row(addr, &id, &token)["sandbox"]["mode"],
        "read-only"
    );
    let file = guard
        .home
        .path()
        .join("runs")
        .join(&id)
        .join("sandbox.json");
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(stored["mode"], "read-only");

    for bad in [json!({"mode": "off"}), json!({"mode": 3}), json!({})] {
        let (status, _, body) = post(addr, &format!("/sessions/{id}/sandbox"), &token, &bad);
        assert_eq!(status, 400, "{bad}: {body}");
        assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string());
    }
    let (status, _, _) = post(
        addr,
        "/sessions/no-such-session/sandbox",
        &token,
        &json!({"mode": "read-only"}),
    );
    assert_eq!(status, 404);

    let (status, _, body) = post(addr, &format!("/sessions/{id}/fork"), &token, &json!({}));
    assert_eq!(status, 200, "{body}");
    let fork = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        session_row(addr, &fork, &token)["sandbox"]["mode"],
        "read-only"
    );

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/sandbox"),
        &token,
        &json!({"mode": "danger-full-access"}),
    );
    assert_eq!(status, 200, "{body}");
    let row = session_row(addr, &id, &token);
    assert_eq!(row["sandbox"]["mode"], "unconfined");
    assert_eq!(row["sandbox"]["enforcement"], "none");
    assert_eq!(row["sandbox"]["reason"], Value::Null);
}

/// The number of tool results a request's rebuilt transcript carries.
fn tool_results(req: &HttpMockRequest) -> usize {
    body_str(req).matches("\"role\":\"tool\"").count()
}

/// An escalation asks even after its tool was remembered,
/// its approval runs that one call wider and is never remembered, so the
/// next escalation asks again.
#[test]
fn an_escalation_always_asks_and_its_approval_is_never_remembered() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let add = |path: &str| format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch\n");
    let calls = [
        json!({"patch": add("plain.txt")}),
        json!({"patch": add(".claude/one.md"), "sandbox": "unconfined", "justification": "the user asked for the note"}),
        json!({"patch": add(".claude/two.md"), "sandbox": "unconfined", "justification": "a second note"}),
    ];
    for (n, input) in calls.iter().enumerate() {
        let input = input.clone();
        mock_server.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| tool_results(req) == n);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(tool_call_sse(&format!("t{n}"), "apply_patch", &input));
        });
    }
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| tool_results(req) == 3);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/sandbox"),
        &token,
        &json!({"mode": "workspace-write"}),
    );
    assert_eq!(status, 200);
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "write the notes"}),
    );
    assert_eq!(status, 202);
    let decide = |call: &str, allow: bool| {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/decisions"),
            &token,
            &json!({"turn": "", "tool_call_id": call, "allow": allow, "remember": true}),
        );
        assert_eq!(status, 204, "{body}");
    };

    // A plain patch, allowed and remembered.
    wait_for_approval_of(addr, &id, &token, "t0");
    decide("t0", true);
    // The escalation parks anyway, carrying its mode and justification.
    let asked = wait_for_approval_of(addr, &id, &token, "t1");
    assert_eq!(asked["data"]["input"]["sandbox"], "unconfined");
    assert_eq!(
        asked["data"]["input"]["justification"],
        "the user asked for the note"
    );
    decide("t1", true);
    // Ran wider: a protected folder written.
    wait_for_approval_of(addr, &id, &token, "t2");
    assert!(cwd.path().join(".claude").join("one.md").is_file());
    decide("t2", false);
    let items = wait_for_turn_done(addr, &id, &token);
    let decision = |call: &str| {
        items
            .iter()
            .find(|i| i["item"] == "decision" && i["data"]["tool_call_id"] == call)
            .cloned()
            .unwrap()
    };
    assert_eq!(decision("t0")["data"]["remember"], true);
    assert_eq!(
        decision("t1")["data"]["remember"],
        false,
        "an escalation's approval is never remembered"
    );
    assert!(!cwd.path().join(".claude").join("two.md").exists());
}

/// An escalation with no justification is refused before
/// anyone is asked, and the model reads why.
#[test]
fn an_unjustified_escalation_is_refused_without_a_park() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let input = json!({"patch": "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch\n", "sandbox": "unconfined"});
    mock_server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| tool_results(req) == 0);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t0", "apply_patch", &input));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| tool_results(req) == 1);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go"}),
    );
    assert_eq!(status, 202);
    let items = wait_for_turn_done(addr, &id, &token);
    assert!(
        !items.iter().any(|i| i["item"] == "approval.needed"),
        "never asked"
    );
    let result = items.iter().find(|i| i["item"] == "tool.result").unwrap();
    assert_eq!(result["data"]["is_error"], true);
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .contains("justification"),
        "{result}"
    );
}

/// On Windows a command under the restricted token is
/// refused by the server with 403, even holding the token.
#[cfg(windows)]
#[test]
fn a_confined_command_calling_the_server_is_refused_with_403() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let (_guard, port, token) = start_server(&mock_server.base_url());
    let curl = json!({"command": [
        "curl.exe", "-s", "-o", "NUL", "-w", "%{http_code}",
        "-H", format!("Authorization: Bearer {token}"),
        format!("http://127.0.0.1:{port}/sessions"),
    ]});
    mock_server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| tool_results(req) == 0);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t0", "run_command", &curl));
    });
    mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| tool_results(req) == 1);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (_, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap(), "tools": ["run_command"]}),
    );
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/sandbox"),
        &token,
        &json!({"mode": "workspace-write"}),
    );
    assert_eq!(status, 200);
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "list the sessions"}),
    );
    assert_eq!(status, 202);
    wait_for_approval_of(addr, &id, &token, "t0");
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": "t0", "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    let items = wait_for_turn_done(addr, &id, &token);
    let result = items.iter().find(|i| i["item"] == "tool.result").unwrap();
    assert_eq!(result["data"]["content"], "403", "{result}");
    // The same call from this test process, unconfined, is answered.
    assert_eq!(get(addr, "/sessions", &token).0, 200);
}

/// A route over `local` and `anthropic` whose local server
/// listed two models at setup (`<home>/local-models.json`).
fn start_server_with_catalog(local_base_url: &str) -> (ServerGuard, u16, String) {
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [
                {{ provider = "local", model = "test-model" }},
                {{ provider = "anthropic", model = "claude-sonnet-5-5", effort = "medium" }},
            ]
            "#
        ),
    )
    .unwrap();
    std::fs::write(
        home.path().join("local-models.json"),
        r#"["test-model","other-local"]"#,
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token)
}

#[test]
fn routes_carry_the_catalog_of_every_provider_the_route_uses_with_window_efforts_and_price() {
    let (_guard, port, token) = start_server_with_catalog("http://127.0.0.1:1");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

    let (status, _, body) = get(addr, "/routes", &token);
    assert_eq!(status, 200);
    let table: Value = serde_json::from_str(&body).unwrap();
    let models = table[0]["models"].as_array().expect("models");
    let ids: Vec<(&str, &str)> = models
        .iter()
        .map(|m| {
            (
                m["provider"].as_str().unwrap(),
                m["model"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        &ids[..2],
        [("local", "test-model"), ("local", "other-local")]
    );
    assert_eq!(
        ids[2],
        ("anthropic", "claude-sonnet-5-5"),
        "providers in candidate order"
    );
    assert!(ids.contains(&("anthropic", "claude-haiku-4-5")));
    assert!(
        !ids.iter().any(|(p, _)| *p == "openai"),
        "only the route's providers"
    );
    let opus = models
        .iter()
        .find(|m| m["model"] == "claude-opus-5-5")
        .unwrap();
    assert_eq!(opus["alias"], "opus");
    assert_eq!(opus["context_window"], 1_000_000);
    assert_eq!(
        opus["efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(opus["default_effort"], "medium");
    assert_eq!(opus["price"]["input"], 4.0);
    assert_eq!(opus["credits"], false, "an API key bills dollars");
    assert_eq!(models[1]["context_window"], Value::Null, "{body}");
    // A candidate's efforts are its model's own: Haiku 4.5 would take none.
    assert_eq!(
        table[0]["candidates"][1]["efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
}

#[test]
fn a_turn_may_name_any_catalog_model_of_its_routes_providers_and_runs_it_on_the_named_provider() {
    let mock_server = MockServer::start();
    let seen = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"model\":\"other-local\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("hi"));
    });
    let (_guard, port, token) = start_server_with_catalog(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "model": "gpt-6-luna"}),
    );
    assert_eq!(status, 400, "openai is no provider of this route: {body}");

    // A provider pins the pick: a model its provider does not offer, or a
    // provider no candidate uses, is a 400 rather than a run elsewhere.
    for (body, why) in [
        (
            json!({"text": "hello", "model": "claude-opus-5-5", "provider": "local"}),
            "local offers no Claude model",
        ),
        (
            json!({"text": "hello", "model": "other-local", "provider": "anthropic"}),
            "anthropic offers no local model",
        ),
        (
            json!({"text": "hello", "model": "gpt-6-luna", "provider": "openai"}),
            "openai is no provider of the route",
        ),
    ] {
        let (status, _, resp) = post(addr, &format!("/sessions/{id}/turns"), &token, &body);
        assert_eq!(status, 400, "{why}: {resp}");
    }

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "hello", "model": "other-local", "provider": "local"}),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turn_done(addr, &id, &token);
    seen.assert();
    let route = items.iter().find(|i| i["item"] == "route").unwrap();
    assert_eq!(route["data"]["provider"], "local");
    assert_eq!(route["data"]["model"], "other-local");
    assert_eq!(session_row(addr, &id, &token)["model"], "other-local");
}

/// A turn pinned to a model parks on an approval
/// and its resumed half runs on the same pin, never the route's first
/// candidate.
#[test]
fn a_pinned_turn_resumes_after_an_approval_on_the_same_model_and_provider() {
    let mock_server = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let mut first = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    let (_guard, port, token) = start_server_with_two_models(&mock_server.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "add a file", "model": "model-b", "provider": "local"}),
    );
    assert_eq!(status, 202, "{body}");
    let tool_call_id = wait_for_approval(addr, &id, &token);
    let deadline = Instant::now() + POLL_BOUND;
    while session_row(addr, &id, &token)["running"] != false && Instant::now() < deadline {
        std::thread::sleep(POLL_EVERY);
    }

    first.delete();
    let on_b = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"model\":\"model-b\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("added it"));
    });
    let on_a = mock_server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"model\":\"model-a\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("wrong model"));
    });
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    wait_for_turn_done(addr, &id, &token);
    assert_eq!(
        on_a.calls(),
        0,
        "the resumed half never runs on the route's first candidate"
    );
    assert!(
        on_b.calls() >= 1,
        "the resumed half runs on the pinned model"
    );
    let row = session_row(addr, &id, &token);
    assert_eq!(
        (row["model"].clone(), row["provider"].clone()),
        (json!("model-b"), json!("local"))
    );
}

/// A server whose `default` route runs a fake `codex`
/// that logs each call's argv, one line per argument, after a
/// `---CALL---` line, and answers one thread per call.
#[cfg(unix)]
fn start_server_with_fake_codex() -> (ServerGuard, u16, String, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    isolate_user_home(home.path());
    let log = home.path().join("codex-argv.log");
    let script = home.path().join("fake_codex.sh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
touch '{log}'
n=$(( $(grep -c '^---CALL---$' '{log}') + 1 ))
echo '---CALL---' >> '{log}'
for a in "$@"; do printf '%s\n' "$a" >> '{log}'; done
cat > /dev/null
printf '{{"type":"thread.started","thread_id":"thread-%s"}}\n' "$n"
printf '{{"type":"item.completed","item":{{"type":"agent_message","text":"ok"}}}}\n'
printf '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}\n'
"#,
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.codex]
            binary = "{}"

            [routes.default]
            candidates = [{{ provider = "codex", model = "gpt-6-astra" }}]
            "#,
            script.display()
        ),
    )
    .unwrap();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    (ServerGuard { child, home }, port, token, log)
}

/// Every fake `codex` call so far, its argv.
#[cfg(unix)]
fn codex_calls(log: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .split("---CALL---\n")
        .skip(1)
        .map(|call| call.lines().map(str::to_string).collect())
        .collect()
}

#[cfg(unix)]
fn codex_turn(addr: std::net::SocketAddr, id: &str, token: &str, mode: &str, n: usize) {
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        token,
        &json!({"text": "go", "mode": mode}),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_turns(addr, id, token, n);
}

/// On the codex route each turn's mode reaches `codex
/// exec` as its flags, before `resume` with every other flag; a
/// `bypassPermissions` turn is a 400 naming the sandbox until the session
/// runs unconfined, and then passes the dangerous flag.
#[cfg(unix)]
#[test]
fn the_codex_route_maps_each_turns_mode_onto_codex_exec_flags() {
    let (_guard, port, token, log) = start_server_with_fake_codex();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    // The session's own folder, never the server's, is the `-C` every
    // codex turn names, so its sandbox and reviewer scope to it.
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().display().to_string();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let names_cwd = |call: &[String]| call.windows(2).any(|w| w[0] == "-C" && w[1] == cwd);

    codex_turn(addr, &id, &token, "auto", 1);
    let first = &codex_calls(&log)[0];
    assert_eq!(&first[..2], ["exec", "--approve-for-me"], "{first:?}");
    assert!(names_cwd(first), "{first:?}");
    assert!(!first.iter().any(|a| a == "resume"), "{first:?}");

    codex_turn(addr, &id, &token, "plan", 2);
    let second = &codex_calls(&log)[1];
    assert_eq!(
        &second[..3],
        ["exec", "--sandbox", "read-only"],
        "{second:?}"
    );
    assert_eq!(
        &second[second.len() - 3..],
        ["resume", "thread-1", "-"],
        "{second:?}"
    );
    assert!(names_cwd(second), "{second:?}");
    let resume = second.iter().position(|a| a == "resume").unwrap();
    assert!(
        second.iter().position(|a| a == "-C").unwrap() < resume,
        "{second:?}"
    );

    codex_turn(addr, &id, &token, "acceptEdits", 3);
    let third = &codex_calls(&log)[2];
    assert_eq!(
        &third[..3],
        ["exec", "--sandbox", "workspace-write"],
        "{third:?}"
    );

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("sandbox must be unconfined"), "{body}");
    assert_eq!(codex_calls(&log).len(), 3, "a refused turn starts no CLI");

    // A codex catalog model that is no route candidate starts on codex too.
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go", "mode": "bypassPermissions", "model": "gpt-6.1-sol"}),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("sandbox must be unconfined"), "{body}");
    assert_eq!(codex_calls(&log).len(), 3, "a refused turn starts no CLI");

    // The cap runs first: under `disableBypassPermissionsMode` the turn is
    // `default`, so it runs read only instead of answering 400.
    let settings = work.path().join(".claude");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        r#"{"permissions": {"disableBypassPermissionsMode": "disable"}}"#,
    )
    .unwrap();
    codex_turn(addr, &id, &token, "bypassPermissions", 4);
    let capped = &codex_calls(&log)[3];
    assert_eq!(
        &capped[..3],
        ["exec", "--sandbox", "read-only"],
        "{capped:?}"
    );
    std::fs::remove_file(settings.join("settings.json")).unwrap();

    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/sandbox"),
        &token,
        &json!({"mode": "unconfined"}),
    );
    assert_eq!(status, 200, "{body}");
    codex_turn(addr, &id, &token, "bypassPermissions", 5);
    let fifth = &codex_calls(&log)[4];
    assert_eq!(
        &fifth[..2],
        ["exec", "--dangerously-bypass-approvals-and-sandbox"],
        "{fifth:?}"
    );
    assert!(
        fifth
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "approvals_reviewer=\"user\""),
        "{fifth:?}"
    );
}

/// Sign in over HTTP against a fake `claude`: a sign in waits with
/// the CLI's URL, refuses a second one, reaches done once `claude auth
/// status` exits 0, and `GET /account` then reads the fresh answer (the
/// cache was invalidated); a logout runs the CLI's own; any other provider
/// is a 400 and an unknown id a 404; a pasted token lands in config.toml.
#[cfg(unix)]
#[test]
fn login_routes_drive_a_fake_claude_from_waiting_to_done() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().to_path_buf();
    let marker = dir.join("signed-in");
    let claude = script(
        &dir,
        "fake_claude.sh",
        &format!(
            "case \"$1 $2\" in\n\
             'auth status') if [ -f {m} ]; then printf '%s\\n' '{MAX_PLAN}'; exit 0; fi; echo '{{\"loggedIn\":false}}'; exit 1;;\n\
             'auth logout') rm -f {m}; exit 0;;\n\
             'auth login') echo 'https://claude.ai/oauth/authorize?state=s1'; sleep 30;;\n\
             esac\n",
            m = marker.display()
        ),
    );
    let config = format!(
        "[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
        claude.display()
    );
    let (_guard, addr, token) = serve_in(home, &config, &[]);
    assert_eq!(
        provider(&account(addr, &token).0, "claude_code")["logged_in"],
        false
    );
    assert_eq!(post(addr, "/login/openai", &token, &json!({})).0, 400);
    assert_eq!(get(addr, "/login/login-nope", &token).0, 404);

    let (status, _, body) = post(addr, "/login/claude_code", &token, &json!({}));
    assert_eq!(status, 200, "{body}");
    let started: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(started["state"], "starting");
    let id = started["id"].as_str().unwrap().to_string();
    let poll = |want: &str| {
        let deadline = std::time::Instant::now() + POLL_BOUND;
        loop {
            let (_, _, body) = get(addr, &format!("/login/{id}"), &token);
            let v: Value = serde_json::from_str(&body).unwrap();
            if v["state"] == want {
                return v;
            }
            assert!(std::time::Instant::now() < deadline, "never {want}: {v}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let waiting = poll("waiting");
    assert_eq!(waiting["url"], "https://claude.ai/oauth/authorize?state=s1");
    let (status, _, body) = post(addr, "/login/claude_code", &token, &json!({}));
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(&id), "{body}");
    std::fs::write(&marker, "").unwrap();
    poll("done");
    let cc = account(addr, &token).0;
    assert_eq!(provider(&cc, "claude_code")["logged_in"], true, "{cc}");

    let (status, _, body) = post(addr, "/logout/claude_code", &token, &json!({}));
    assert_eq!(
        (status, body.contains("\"ok\":true")),
        (200, true),
        "{body}"
    );
    assert_eq!(
        provider(&account(addr, &token).0, "claude_code")["logged_in"],
        false
    );

    let (status, _, body) = post(
        addr,
        "/login/claude_code/token",
        &token,
        &json!({"token": "oat-123"}),
    );
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("oat-123"), "{body}");
    let written = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(
        written.contains("CLAUDE_CODE_OAUTH_TOKEN = \"oat-123\""),
        "{written}"
    );
}

/// The person's No on a call parked through the MCP
/// bridge's permission route fires PermissionDenied, as on the loop's own
/// card, and its `retry` reaches the CLI in the denial's reason.
#[cfg(target_os = "linux")]
#[test]
fn a_no_on_a_bridge_park_fires_permission_denied() {
    let (_guard, addr, token, go) = start_parking_claude("");
    let cwd = tempfile::tempdir().unwrap();
    let out = cwd.path().join("denied.json");
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude").join("settings.json"),
        json!({"hooks": {"PermissionDenied": [{"hooks": [{"type": "command", "command": format!(
            "cat > \"{}\"; printf '%s' '{{\"hookSpecificOutput\":{{\"hookEventName\":\"PermissionDenied\",\"retry\":true}}}}'",
            out.display()
        )}]}]}})
        .to_string(),
    )
    .unwrap();
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, text) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "go"}),
    );
    assert_eq!(status, 202, "{text}");
    let start = Instant::now();
    while !log_items(addr, &id, &token)
        .iter()
        .any(|it| it["item"] == "tool.call" && it["data"]["id"] == "b1")
    {
        assert!(start.elapsed() < POLL_BOUND, "the CLI never called b1");
        std::thread::sleep(POLL_EVERY);
    }
    let bridge = {
        let (path, token) = (format!("/sessions/{id}/permission"), token.clone());
        std::thread::spawn(move || {
            post(
                addr,
                &path,
                &token,
                &json!({"tool": "Bash", "input": {"command": "rm -rf build"}, "tool_call_id": "b1"}),
            )
        })
    };
    let start = Instant::now();
    while session_row(addr, &id, &token)["awaiting"] != true {
        assert!(
            start.elapsed() < POLL_BOUND,
            "the bridge request never parked"
        );
        std::thread::sleep(POLL_EVERY);
    }
    let (status, _, text) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": "b1", "allow": false, "remember": false}),
    );
    assert_eq!(status, 204, "{text}");
    let (status, _, answer) = bridge.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    std::fs::write(&go, "").unwrap();
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["allow"], false, "{answer}");
    assert!(
        answer["reason"]
            .as_str()
            .unwrap()
            .ends_with("A PermissionDenied hook says this call may be tried again."),
        "{answer}"
    );
    let input: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "PermissionDenied");
    assert_eq!(input["tool_name"], "Bash");
    assert_eq!(input["tool_use_id"], "b1");
    wait_for_turn_done(addr, &id, &token);
}

/// A finished session on `provider` whose last turn sent `input` cached
/// tokens, ended at unix second 1700000100.
fn idle_log(runs: &Path, id: &str, provider: &str, input: u64) {
    let dir = runs.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        json!({"v": 1, "id": id, "capability": "default", "provider": "", "model": "pending", "started_at": "1700000000"}),
        json!({"item": "session", "data": {"cwd": "/w", "tools": [], "parent": null, "kind": "session"}, "seq": 1}),
        json!({"item": "route", "data": {"provider": provider, "model": "m"}, "seq": 2}),
        json!({"item": "usage", "data": {"input": 10, "output": 5, "cache_read": input}, "seq": 3}),
        json!({"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1700000100"}, "seq": 4}),
    ];
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(
        dir.join("log.jsonl"),
        text.join(
            "
",
        ) + "
",
    )
    .unwrap();
}

/// An idle `claude_code` or `codex` session whose last
/// turn sent more than `resume_warn_tokens` reads `resume_warn_at`, the end
/// of that turn plus `resume_warn_mins`; a small one and a route with no
/// plan window read null.
#[test]
fn a_big_idle_plan_session_carries_its_resume_warn_time() {
    let mock = MockServer::start();
    let (guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let runs = guard.home.path().join("runs");
    for (id, provider, input) in [
        ("60000001a0000001", "claude_code", 80_000),
        ("60000001a0000002", "codex", 100),
        ("60000001a0000003", "local", 80_000),
    ] {
        idle_log(&runs, id, provider, input);
    }
    let at = |id: &str| session_row(addr, id, &token)["resume_warn_at"].clone();
    assert_eq!(at("60000001a0000001"), 1_700_000_100_i64 + 3600);
    assert!(at("60000001a0000002").is_null());
    assert!(at("60000001a0000003").is_null());
}

/// `resume_warn_mins = 0` turns the warning off whatever the size.
#[test]
fn resume_warn_mins_zero_reads_null_on_a_big_idle_session() {
    let mock = MockServer::start();
    let (guard, port, token) = start_server_with(
        &mock.base_url(),
        "[server]
resume_warn_mins = 0",
    );
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    idle_log(
        &guard.home.path().join("runs"),
        "60000001a0000004",
        "claude_code",
        80_000,
    );
    assert!(session_row(addr, "60000001a0000004", &token)["resume_warn_at"].is_null());
}

/// A mock whose streamed answer is a 400 KB text (about
/// 100k tokens, past 70 percent of the default 128k window) for a turn that
/// says `MAKEBIG` and `ok` for every other; `summary_mock` answers the
/// non streamed call, the summariser.
fn idle_mock() -> MockServer {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && b.contains("MAKEBIG")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse(&"x ".repeat(200_000)));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && !b.contains("MAKEBIG")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    mock
}

/// The summariser's mock, its hits the compactions asked for.
fn summary_mock(mock: &MockServer) -> httpmock::Mock<'_> {
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| !body_str(r).contains("\"stream\":true"));
        then.status(200).json_body(json!({
            "choices": [{"message": {"content": "the gist"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    })
}

/// Four turns, the fourth saying `last`: the idle pass needs a prefix to
/// summarise (a compaction keeps the last six messages).
fn four_turns(addr: std::net::SocketAddr, id: &str, token: &str, last: &str) {
    for (n, text) in ["one", "two", "three", last].iter().enumerate() {
        turn(addr, id, token, text, n + 1);
    }
}

/// Polls the log until `n` `compaction` items are in it.
fn wait_compactions(addr: std::net::SocketAddr, id: &str, token: &str, n: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let items = log_items(addr, id, token);
        if items.iter().filter(|i| i["item"] == "compaction").count() >= n {
            return items;
        }
        assert!(start.elapsed() < POLL_BOUND, "no compaction: {items:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An own-loop turn that ends past `compact_percent` of the window is
/// compacted once after it, with no request; one under it is not.
#[test]
fn an_own_loop_turn_ending_past_the_threshold_compacts_after_it_and_one_under_does_not() {
    let mock = idle_mock();
    let summary = summary_mock(&mock);
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let small = new_session(addr, &token);
    four_turns(addr, &small, &token, "five");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(summary.calls(), 0, "a small turn was compacted");
    assert!(
        !log_items(addr, &small, &token)
            .iter()
            .any(|i| i["item"] == "compaction")
    );

    let big = new_session(addr, &token);
    four_turns(addr, &big, &token, "MAKEBIG");
    let items = wait_compactions(addr, &big, &token, 1);
    // The turn's `usage` names its last request's prompt size.
    let usage = items.iter().rev().find(|i| i["item"] == "usage").unwrap();
    assert_eq!(usage["data"]["last_input"], 1, "{usage}");
    let at = items
        .iter()
        .position(|i| i["item"] == "compaction")
        .unwrap();
    let done = items
        .iter()
        .rposition(|i| i["item"] == "turn.done")
        .unwrap();
    assert!(
        at > done,
        "the compaction came before the turn's end: {items:?}"
    );
    assert_eq!(items[at]["data"]["content"], "the gist");
    std::thread::sleep(Duration::from_millis(1000));
    let count = |items: &[Value]| items.iter().filter(|i| i["item"] == "compaction").count();
    assert_eq!(
        count(&log_items(addr, &big, &token)),
        1,
        "once per turn end"
    );
    // The session is free again for the next turn.
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{big}/turns"),
        &token,
        &json!({"text": "after"}),
    );
    assert_eq!(status, 202, "{body}");
}

/// `[compact] idle = false` turns it off, and `POST
/// /settings/compact` writes the key (400 for a body with no boolean) so
/// the next turn end reads it with no restart.
#[test]
fn the_idle_switch_off_never_compacts_and_the_route_flips_it_live() {
    let mock = idle_mock();
    let summary = summary_mock(&mock);
    let (guard, port, token) = start_server_with(&mock.base_url(), "[compact]\nidle = false\n");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let doctor = |addr| {
        let (status, _, body) = get(addr, "/doctor", &token);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    assert_eq!(doctor(addr)["compact"], json!({"idle": false}));
    let off = new_session(addr, &token);
    four_turns(addr, &off, &token, "MAKEBIG");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(summary.calls(), 0, "idle compaction ran while off");

    for bad in [json!({}), json!({"idle": "yes"}), json!([1])] {
        let (status, _, _) = post(addr, "/settings/compact", &token, &bad);
        assert_eq!(status, 400, "{bad}");
    }
    let (status, _, body) = post(addr, "/settings/compact", &token, &json!({"idle": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(doctor(addr)["compact"], json!({"idle": true}));
    let written = std::fs::read_to_string(guard.home.path().join("config.toml")).unwrap();
    assert!(written.contains("idle = true"), "{written}");
    assert!(written.contains("[providers.local]"), "{written}");
    let on = new_session(addr, &token);
    four_turns(addr, &on, &token, "MAKEBIG");
    wait_compactions(addr, &on, &token, 1);
}

/// A `codex` session never idle compacts: its CLI holds its own context, so
/// the fake CLI is spawned once, for the turn, and not again for a summary.
#[cfg(unix)]
#[test]
fn a_codex_session_is_never_idle_compacted() {
    let (_guard, port, token, log) = start_server_with_fake_codex();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    for n in 1..=4 {
        let text = if n == 4 {
            format!("MAKEBIG {}", "x ".repeat(200_000))
        } else {
            "go".to_string()
        };
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/turns"),
            &token,
            &json!({"text": text}),
        );
        assert_eq!(status, 202, "{body}");
        wait_for_turns(addr, &id, &token, n);
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(codex_calls(&log).len(), 4, "a fifth spawn is a compaction");
    assert!(
        !log_items(addr, &id, &token)
            .iter()
            .any(|i| i["item"] == "compaction")
    );
}

/// A session with a goal still active is never idle compacted: the hold
/// reads as idle to the goal driver, which would judge the turn and meet the
/// hold's 409 on its next round. The same turn with no goal does compact.
#[test]
fn a_session_with_an_active_goal_is_not_idle_compacted() {
    let mock = idle_mock();
    let summary = summary_mock(&mock);
    let (guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    std::fs::write(
        guard.home.path().join("runs").join(&id).join("flags.json"),
        json!({"goal": {"state": "active"}}).to_string(),
    )
    .unwrap();
    four_turns(addr, &id, &token, "MAKEBIG");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(summary.calls(), 0, "a goal session was idle compacted");
}

/// A turn parked on an approval, allowed, and ended past the threshold is
/// compacted after it: the end is reached through the decision's resume
/// thread, not the send's.
#[test]
fn a_turn_ended_through_an_approval_idle_compacts_after_it() {
    let mock = MockServer::start();
    let cwd = tempfile::tempdir().unwrap();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let streamed = |b: &str| b.contains("\"stream\":true");
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |r| {
                let b = body_str(r);
                b.contains("\"stream\":true")
                    && b.contains("PARKME")
                    && !b.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && b.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse(&"x ".repeat(200_000)));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |r| {
                let b = body_str(r);
                streamed(&b) && !b.contains("PARKME") && !b.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let summary = summary_mock(&mock);
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (status, _, body) = post(
        addr,
        "/sessions",
        &token,
        &json!({"capability": "default", "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (n, text) in ["one", "two", "three"].iter().enumerate() {
        turn(addr, &id, &token, text, n + 1);
    }
    let (status, _, _) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "PARKME"}),
    );
    assert_eq!(status, 202);
    let tool_call_id = wait_for_approval(addr, &id, &token);
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/decisions"),
        &token,
        &json!({"turn": "", "tool_call_id": tool_call_id, "allow": true, "remember": false}),
    );
    assert_eq!(status, 204, "{body}");
    wait_compactions(addr, &id, &token, 1);
    assert_eq!(summary.calls(), 1);
}

/// The summariser's mock, slow: an idle pass is in flight for `secs`.
fn slow_summary_mock(mock: &MockServer, secs: u64) -> httpmock::Mock<'_> {
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| !body_str(r).contains("\"stream\":true"));
        then.status(200)
            .delay(Duration::from_secs(secs))
            .json_body(json!({
                "choices": [{"message": {"content": "the gist"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
    })
}

/// Waits until the idle pass has asked for its summary (the slow mock has
/// the call), so a send lands while the pass is in flight.
fn wait_summary_calls(summary: &httpmock::Mock<'_>, n: usize) {
    let start = Instant::now();
    while summary.calls() < n {
        assert!(start.elapsed() < POLL_BOUND, "the pass never asked");
        std::thread::sleep(POLL_EVERY);
    }
}

/// A send that lands while the idle pass summarises starts its turn at
/// once (202, no 409), and no `compaction` item stands between the turn the
/// pass followed and the new `user` item (the new turn's own loop and the
/// next pass log theirs after it).
#[test]
fn a_send_during_the_idle_pass_starts_at_once() {
    let mock = idle_mock();
    // In flight for 20 s: the send lands inside it even on a loaded machine.
    let summary = slow_summary_mock(&mock, 20);
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    four_turns(addr, &id, &token, "MAKEBIG");
    wait_summary_calls(&summary, 1);
    let began = Instant::now();
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{id}/turns"),
        &token,
        &json!({"text": "after"}),
    );
    assert_eq!(status, 202, "{body}");
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the send waited for the pass"
    );
    let items = wait_for_turns(addr, &id, &token, 5);
    let user = items
        .iter()
        .rposition(|i| i["item"] == "user" && i["data"]["text"] == "after")
        .unwrap();
    let before = items[..user]
        .iter()
        .filter(|i| i["item"] == "compaction")
        .count();
    assert_eq!(before, 0, "the cancelled pass logged: {items:?}");
}

/// A manual compact during the pass cancels it and runs, 200, not 409; the
/// log holds the one compaction.
#[test]
fn a_manual_compact_during_the_idle_pass_cancels_it_and_runs() {
    let mock = idle_mock();
    let summary = slow_summary_mock(&mock, 2);
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    four_turns(addr, &id, &token, "MAKEBIG");
    wait_summary_calls(&summary, 1);
    let (status, _, body) = post(addr, &format!("/sessions/{id}/compact"), &token, &json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["compacted"],
        true
    );
    std::thread::sleep(Duration::from_millis(2500));
    let items = log_items(addr, &id, &token);
    assert_eq!(
        items.iter().filter(|i| i["item"] == "compaction").count(),
        1,
        "{items:?}"
    );
}

/// Appends a `user` item to a session's log by hand, as a turn's start
/// would: the file is the server's own, whose writer catches up on it.
fn append_user_by_hand(home: &Path, id: &str, items: &[Value]) {
    use std::io::Write as _;
    let seq = items.last().and_then(|i| i["seq"].as_u64()).unwrap_or(0) + 1;
    let line = json!({"item": "user", "data": {"text": "by hand"}, "seq": seq});
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(home.join("runs").join(id).join("log.jsonl"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// A `user` item that lands between the pass's summary and its commit leaves
/// the log with no `compaction` item of the pass: it is written only while
/// no `user` item came after the pass began (a `compaction` item after the
/// new prompt would make a rebuilt transcript drop its oldest kept message
/// with no summary covering it).
#[test]
fn a_user_item_between_the_summary_and_the_commit_leaves_no_compaction() {
    let mock = idle_mock();
    let summary = slow_summary_mock(&mock, 2);
    let (guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = new_session(addr, &token);
    four_turns(addr, &id, &token, "MAKEBIG");
    wait_summary_calls(&summary, 1);
    append_user_by_hand(guard.home.path(), &id, &log_items(addr, &id, &token));
    std::thread::sleep(Duration::from_millis(3000));
    let items = log_items(addr, &id, &token);
    assert!(
        items
            .iter()
            .all(|i| i["item"] != "compaction" && i["item"] != "reminder"),
        "the pass committed over a new prompt"
    );
}

/// Runs `body` while an idle pass is in flight on
/// the session `session` makes: four turns, the last past the threshold,
/// and a summary that takes three seconds, already asked for.
fn with_a_pass_in_flight(
    session: impl FnOnce(std::net::SocketAddr, &str) -> String,
    body: impl FnOnce(&ServerGuard, std::net::SocketAddr, &str, &str),
) {
    let mock = idle_mock();
    let summary = slow_summary_mock(&mock, 3);
    let (guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let id = session(addr, &token);
    four_turns(addr, &id, &token, "MAKEBIG");
    wait_summary_calls(&summary, 1);
    body(&guard, addr, &id, &token);
}

/// Waits past the slow summary, then reads the log: the cancelled pass
/// wrote no `compaction` item.
fn assert_the_pass_logged_nothing(addr: std::net::SocketAddr, id: &str, token: &str) {
    std::thread::sleep(Duration::from_millis(3500));
    let items = log_items(addr, id, token);
    assert!(
        items.iter().all(|i| i["item"] != "compaction"),
        "the cancelled pass logged: {items:?}"
    );
}

/// A steer during the pass meets what it meets with no pass, `no turn is
/// running`, and the pass it cancelled logs nothing.
#[test]
fn a_steer_during_the_idle_pass_cancels_it() {
    with_a_pass_in_flight(new_session, |_, addr, id, token| {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/steer"),
            token,
            &json!({"text": "also this"}),
        );
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("no turn is running"), "{body}");
        assert_the_pass_logged_nothing(addr, id, token);
    });
}

/// A goal set during the pass starts its first round at once, and the
/// pass logs nothing ahead of that round's prompt.
#[test]
fn a_goal_set_during_the_idle_pass_cancels_it_and_starts_its_round() {
    with_a_pass_in_flight(new_session, |_, addr, id, token| {
        let (status, _, body) = post(
            addr,
            &format!("/sessions/{id}/goal"),
            token,
            &json!({"text": "finish the work", "max_rounds": 1}),
        );
        assert_eq!(status, 200, "{body}");
        std::thread::sleep(Duration::from_millis(3500));
        let items = log_items(addr, id, token);
        let round = items
            .iter()
            .enumerate()
            .filter(|(_, i)| i["item"] == "user")
            .nth(4)
            .map(|(at, _)| at)
            .expect("the goal's first round never started");
        assert!(
            items[..round].iter().all(|i| i["item"] != "compaction"),
            "the cancelled pass logged: {items:?}"
        );
    });
}

/// An undo and a redo during the pass take the session as they would with
/// no pass (a turn with no checkpoint is their 404), never the hold's 409.
#[test]
fn an_undo_or_a_redo_during_the_idle_pass_cancels_it() {
    for verb in ["undo", "redo"] {
        with_a_pass_in_flight(new_session, |_, addr, id, token| {
            let (status, _, body) = post(
                addr,
                &format!("/sessions/{id}/turns/no-such-turn/{verb}"),
                token,
                &json!({}),
            );
            assert_eq!(status, 404, "{verb}: {body}");
            assert_the_pass_logged_nothing(addr, id, token);
        });
    }
}

/// A delete during the pass goes through, and the pass writes nothing back
/// into the deleted session's folder.
#[test]
fn a_delete_during_the_idle_pass_cancels_it() {
    with_a_pass_in_flight(new_session, |guard, addr, id, token| {
        let (status, body) = delete(addr, &format!("/sessions/{id}"), token);
        assert_eq!(status, 200, "{body}");
        std::thread::sleep(Duration::from_millis(3500));
        assert!(
            !guard.home.path().join("runs").join(id).exists(),
            "the cancelled pass wrote the folder back"
        );
    });
}

/// A worktree apply during the pass applies, 200, not the hold's `busy`,
/// and the pass logs nothing.
#[test]
fn a_worktree_apply_during_the_idle_pass_cancels_it() {
    let repo = committed_repo(&[("a.txt", "a\n")]);
    let cwd = repo.path().to_path_buf();
    with_a_pass_in_flight(
        move |addr, token| {
            let (status, _, body) = post(
                addr,
                "/sessions",
                token,
                &json!({"capability": "default", "cwd": cwd.to_str().unwrap(), "worktree": true}),
            );
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        },
        |_, addr, id, token| {
            let path = session_row(addr, id, token)["worktree"]["path"]
                .as_str()
                .unwrap()
                .to_string();
            std::fs::write(Path::new(&path).join("new.txt"), "new\n").unwrap();
            let (status, _, body) = post(
                addr,
                &format!("/sessions/{id}/worktree/apply"),
                token,
                &json!({}),
            );
            assert_eq!(status, 200, "{body}");
            assert_the_pass_logged_nothing(addr, id, token);
        },
    );
}

/// Whether a request body opens the turn that says `word`: it carries the
/// word and not yet the call `call` the answer makes.
fn opens_on(body: &str, word: &str, call: &str) -> bool {
    body.contains(word) && !body.contains(&format!("\"{call}\""))
}

/// A child agent the person talked to
/// directly, whose parent is idle, is idle compacted; the parent's
/// `agent_send` during that pass resumes the child at once (no `has a turn
/// starting` refusal) and the pass logs nothing ahead of the message.
#[test]
fn a_parents_message_to_a_child_during_its_idle_pass_cancels_it() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && b.contains("MAKEBIG")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse(&"x ".repeat(200_000)));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && opens_on(&b, "SPAWNIT", "s1")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "s1",
                "spawn_agent",
                &json!({"task": "CHILDTASK", "description": "Helper"}),
            ));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true")
                    && !b.contains("MAKEBIG")
                    && !opens_on(&b, "SPAWNIT", "s1")
                    && !opens_on(&b, "SENDCHILD", "m1")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    // In flight for 20 s: the send lands inside it even on a loaded machine.
    let summary = slow_summary_mock(&mock, 20);
    let (_guard, port, token) = start_server(&mock.base_url());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let parent = new_session(addr, &token);
    let bypass = |text: &str| json!({"text": text, "mode": "bypassPermissions"});
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent}/turns"),
        &token,
        &bypass("SPAWNIT"),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_turn_done(addr, &parent, &token);
    let child = row_ids(addr, &token)
        .into_iter()
        .find(|r| r["parent"] == parent.as_str())
        .expect("a child row")["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (n, text) in ["two", "three", "MAKEBIG"].iter().enumerate() {
        turn(addr, &child, &token, text, n + 2);
    }
    wait_summary_calls(&summary, 1);
    let to = child.clone();
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|r| {
                let b = body_str(r);
                b.contains("\"stream\":true") && opens_on(&b, "SENDCHILD", "m1")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "m1",
                "agent_send",
                &json!({"id": to, "text": "and more"}),
            ));
    });
    let (status, _, body) = post(
        addr,
        &format!("/sessions/{parent}/turns"),
        &token,
        &bypass("SENDCHILD"),
    );
    assert_eq!(status, 202, "{body}");
    let items = wait_for_turns(addr, &parent, &token, 2);
    let sent = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["name"] == "agent_send")
        .unwrap_or_else(|| panic!("no agent_send result: {items:?}"));
    assert_eq!(sent["data"]["is_error"], false, "{sent}");
    let start = Instant::now();
    let (items, message) = loop {
        let items = log_items(addr, &child, &token);
        if let Some(at) = items
            .iter()
            .position(|i| i["item"] == "user" && i["data"]["text"] == "and more")
        {
            break (items, at);
        }
        assert!(
            start.elapsed() < POLL_BOUND,
            "the child never took the message"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        items[..message].iter().all(|i| i["item"] != "compaction"),
        "the cancelled pass logged: {items:?}"
    );
}

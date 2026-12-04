//! A server holds a project's hooks back until the user trusts
//! them (`docs/omnix.md` 4.8), driven through the real `omnix serve` binary
//! with a fake local provider.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::MockServer;
use serde_json::{Value, json};

/// How long a wait for a boot file, a log item or a stream event may take
/// before the test fails as hung. Every wait returns as soon as its item is
/// there; a loaded machine has run a turn with a project hook through `sh`
/// past 20 s, so the bound guards only a hang.
const WAIT_BOUND: Duration = Duration::from_secs(120);

struct Server {
    child: Child,
    _home: tempfile::TempDir,
    _user_home: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `omnix serve` on a fresh home whose default route is the fake local
/// provider at `base_url`, the user's `~/.claude` an empty folder, and
/// `OMNIX_TRUST_ALL` set only when `trust_all`.
fn start(base_url: &str, trust_all: bool) -> (Server, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{base_url}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n"
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_omnix"));
    command
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env_remove("OMNIX_TRUST_ALL")
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if trust_all {
        command.env("OMNIX_TRUST_ALL", "1");
    }
    let child = command.spawn().unwrap();
    let path = home.path().join("serve.json");
    let start = Instant::now();
    let (port, token) = loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break (
                v["port"].as_u64().unwrap() as u16,
                v["token"].as_str().unwrap().to_string(),
            );
        }
        assert!(start.elapsed() < WAIT_BOUND, "no serve.json");
        std::thread::sleep(Duration::from_millis(20));
    };
    let server = Server {
        child,
        _home: home,
        _user_home: user_home,
    };
    (server, SocketAddr::from(([127, 0, 0, 1], port)), token)
}

fn request(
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
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).ok();
    // Read on past a read timeout, up to 60 s in all: a loaded machine can
    // answer a request past one 10 s read, and only a hung server reaches
    // the bound.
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
    let buf = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

fn fake_model() -> MockServer {
    let model = MockServer::start();
    model.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    model
}

/// A project in its own folder whose UserPromptSubmit hook copies its input
/// to `out`.
fn project_with_hook(cwd: &Path, out: &Path) {
    std::fs::create_dir_all(cwd.join(".claude")).unwrap();
    let out = out.display().to_string().replace('\\', "/");
    std::fs::write(
        cwd.join(".claude").join("settings.json"),
        json!({"hooks": {"UserPromptSubmit": [{"hooks": [
            {"type": "command", "command": format!("cat > \"{out}\"")}
        ]}]}})
        .to_string(),
    )
    .unwrap();
}

fn session(addr: SocketAddr, token: &str, cwd: &Path) -> String {
    let (status, body) = request(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default", "cwd": cwd.to_str().unwrap()})),
    );
    assert_eq!(status, 200, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// Posts a turn. The log holds a turn's `turn.done` a moment before the
/// session stops running, so a 409 right after one is waited out, bounded.
fn turn(addr: SocketAddr, token: &str, id: &str) {
    let deadline = std::time::Instant::now() + WAIT_BOUND;
    loop {
        let (status, body) = request(
            addr,
            "POST",
            &format!("/sessions/{id}/turns"),
            token,
            Some(&json!({"text": "hello"})),
        );
        if status == 409 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        assert_eq!(status, 202, "{body}");
        return;
    }
}

fn items(addr: SocketAddr, token: &str, id: &str) -> Vec<Value> {
    let (_, body) = request(addr, "GET", &format!("/sessions/{id}"), token, None);
    body.as_array().cloned().unwrap_or_default()
}

/// The log once it holds `count` items of `kind`.
fn wait_for(addr: SocketAddr, token: &str, id: &str, kind: &str, count: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let log = items(addr, token, id);
        if log.iter().filter(|i| i["item"] == kind).count() >= count {
            return log;
        }
        assert!(
            start.elapsed() < WAIT_BOUND,
            "no {count} `{kind}` items: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The log's item kinds in order, the per step noise left out, and a
/// notice (`error` with `notice: true`, such as the env scrub's naming a
/// secret the test's own environment holds) too, so the order holds
/// whatever the environment holds.
fn kinds(log: &[Value]) -> Vec<String> {
    log.iter()
        .filter(|i| i["data"]["notice"] != true)
        .filter_map(|i| i["item"].as_str())
        .filter(|k| {
            !matches!(
                *k,
                "text.delta" | "usage" | "route" | "session" | "reminder" | "checkpoint.files"
            )
        })
        .map(str::to_string)
        .collect()
}

/// The `trust` proposal the log holds, the `nth` one.
fn proposal(log: &[Value], nth: usize) -> Value {
    log.iter()
        .filter(|i| i["item"] == "approval.needed" && i["data"]["kind"] == "trust")
        .nth(nth)
        .unwrap_or_else(|| panic!("no trust proposal {nth}: {log:?}"))["data"]
        .clone()
}

/// The log once it holds `count` `trust` proposals.
fn wait_for_proposal(addr: SocketAddr, token: &str, id: &str, count: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let log = items(addr, token, id);
        let held = log
            .iter()
            .filter(|i| i["item"] == "approval.needed" && i["data"]["kind"] == "trust")
            .count();
        if held >= count {
            return log;
        }
        assert!(
            start.elapsed() < WAIT_BOUND,
            "no {count} trust proposals: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The session's row once it reads `awaiting`.
fn wait_awaiting(addr: SocketAddr, token: &str, id: &str) -> Value {
    let start = Instant::now();
    loop {
        let (_, rows) = request(addr, "GET", "/sessions", token, None);
        if let Some(row) = rows
            .as_array()
            .and_then(|r| r.iter().find(|r| r["id"] == id))
            && row["awaiting"] == true
        {
            return row.clone();
        }
        assert!(
            start.elapsed() < WAIT_BOUND,
            "the row never read awaiting: {rows}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn decide(addr: SocketAddr, token: &str, id: &str, tool_call_id: &Value, allow: bool) {
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/decisions"),
        token,
        Some(&json!({"turn": "", "tool_call_id": tool_call_id, "allow": allow, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
}

/// An untrusted project's turn parks a `trust` proposal listing its hook
/// by hash, the row reads `awaiting` and nothing runs; an allow through the
/// decide route writes the store, runs the hook and the turn; the next turn
/// asks nothing; a changed hook file asks again.
#[test]
fn an_untrusted_projects_turn_parks_a_trust_proposal_then_runs_once_allowed() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), false);
    let cwd = tempfile::tempdir().unwrap();
    let out = cwd.path().join("prompted.json");
    project_with_hook(cwd.path(), &out);
    let id = session(addr, &token, cwd.path());

    turn(addr, &token, &id);
    let log = wait_for_proposal(addr, &token, &id, 1);
    let asked = proposal(&log, 0);
    assert_eq!(asked["name"], "trust");
    let input = &asked["input"];
    assert!(
        input["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("cat > "),
        "{asked}"
    );
    assert_eq!(input["hooks"][0]["event"], "UserPromptSubmit");
    assert_eq!(input["hooks"][0]["hash"].as_str().unwrap().len(), 64);
    wait_awaiting(addr, &token, &id);
    assert!(!out.exists(), "a hook ran before its project was trusted");
    assert!(!items(addr, &token, &id).iter().any(|i| i["item"] == "user"));
    let (_, state) = request(
        addr,
        "GET",
        &format!(
            "/trust?cwd={}",
            cwd.path().display().to_string().replace(' ', "%20")
        ),
        &token,
        None,
    );
    assert_eq!(state["trusted"], false);
    assert_eq!(state["hooks_hash"], input["hooks_hash"]);

    decide(addr, &token, &id, &asked["tool_call_id"], true);
    let log = wait_for(addr, &token, &id, "turn.done", 1);
    assert_eq!(
        kinds(&log),
        [
            "approval.needed",
            "decision",
            "trust.decided",
            "user",
            "assistant",
            "turn.done"
        ]
    );
    assert_eq!(
        log.iter().find(|i| i["item"] == "trust.decided").unwrap()["data"]["trusted"],
        true
    );
    let user = log.iter().find(|i| i["item"] == "user").unwrap();
    assert_eq!(user["data"]["text"], "hello", "the held turn ran as posted");
    assert!(out.exists(), "the trusted hook never ran");
    let (_, store) = request(addr, "GET", "/trust", &token, None);
    assert_eq!(
        store["projects"][input["root"].as_str().unwrap()]["hooks_hash"],
        input["hooks_hash"]
    );

    turn(addr, &token, &id);
    let log = wait_for(addr, &token, &id, "turn.done", 2);
    assert_eq!(
        log.iter()
            .filter(|i| i["item"] == "approval.needed")
            .count(),
        1
    );

    project_with_hook(cwd.path(), &cwd.path().join("changed.json"));
    turn(addr, &token, &id);
    let log = wait_for_proposal(addr, &token, &id, 2);
    assert_ne!(
        proposal(&log, 1)["input"]["hooks_hash"],
        input["hooks_hash"]
    );
}

/// A denial ends the held turn `untrusted`, its prompt never logged and
/// its hook never run.
#[test]
fn a_denied_trust_proposal_ends_the_turn_untrusted() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), false);
    let cwd = tempfile::tempdir().unwrap();
    let out = cwd.path().join("prompted.json");
    project_with_hook(cwd.path(), &out);
    let id = session(addr, &token, cwd.path());

    turn(addr, &token, &id);
    let log = wait_for_proposal(addr, &token, &id, 1);
    decide(addr, &token, &id, &proposal(&log, 0)["tool_call_id"], false);

    let log = wait_for(addr, &token, &id, "turn.done", 1);
    assert_eq!(
        kinds(&log),
        [
            "approval.needed",
            "decision",
            "trust.decided",
            "error",
            "turn.done"
        ]
    );
    let error = log.iter().find(|i| i["item"] == "error").unwrap();
    assert_eq!(error["data"]["kind"], "untrusted");
    let done = log.iter().find(|i| i["item"] == "turn.done").unwrap();
    assert_eq!(done["data"]["stop"]["reason"], "untrusted");
    assert!(!out.exists());
}

/// A Stop on the park ends the turn `aborted`, with no decision.
#[test]
fn a_stop_on_a_trust_proposal_ends_the_turn_aborted() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), false);
    let cwd = tempfile::tempdir().unwrap();
    project_with_hook(cwd.path(), &cwd.path().join("prompted.json"));
    let id = session(addr, &token, cwd.path());

    turn(addr, &token, &id);
    wait_for_proposal(addr, &token, &id, 1);
    wait_awaiting(addr, &token, &id);
    let (status, _) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/abort"),
        &token,
        Some(&json!({})),
    );
    assert_eq!(status, 204);

    let log = wait_for(addr, &token, &id, "turn.done", 1);
    assert_eq!(
        kinds(&log),
        ["approval.needed", "trust.decided", "turn.done"]
    );
    let done = log.iter().find(|i| i["item"] == "turn.done").unwrap();
    assert_eq!(done["data"]["stop"]["reason"], "aborted");
}

/// A project trusted out of band through `POST /trust` never parks.
#[test]
fn a_project_trusted_through_post_trust_never_parks() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), false);
    let cwd = tempfile::tempdir().unwrap();
    let out = cwd.path().join("prompted.json");
    project_with_hook(cwd.path(), &out);
    let (_, state) = request(
        addr,
        "GET",
        &format!(
            "/trust?cwd={}",
            cwd.path().display().to_string().replace(' ', "%20")
        ),
        &token,
        None,
    );
    let (status, _) = request(
        addr,
        "POST",
        "/trust",
        &token,
        Some(&json!({"root": state["root"], "hooks_hash": state["hooks_hash"], "trust": true})),
    );
    assert_eq!(status, 200);
    let id = session(addr, &token, cwd.path());

    turn(addr, &token, &id);
    let log = wait_for(addr, &token, &id, "turn.done", 1);
    assert!(!log.iter().any(|i| i["item"] == "approval.needed"));
    assert!(out.exists());
}

/// `OMNIX_TRUST_ALL=1` runs a project's hooks without asking.
#[test]
fn trust_all_runs_project_hooks_unasked() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), true);
    let cwd = tempfile::tempdir().unwrap();
    let out = cwd.path().join("prompted.json");
    project_with_hook(cwd.path(), &out);
    let id = session(addr, &token, cwd.path());

    turn(addr, &token, &id);
    let log = wait_for(addr, &token, &id, "turn.done", 1);
    assert!(!log.iter().any(|i| i["item"] == "approval.needed"));
    assert!(out.exists());
}

/// A session's event stream, read one item at a time.
struct Events {
    stream: TcpStream,
    text: String,
    started: bool,
}

impl Events {
    fn open(addr: SocketAddr, token: &str, id: &str) -> Events {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let req = format!(
            "GET /sessions/{id}/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        Events {
            stream,
            text: String::new(),
            started: false,
        }
    }

    /// The data of the next item of `kind` the stream sends.
    fn next(&mut self, kind: &str) -> Value {
        let start = Instant::now();
        let mut buf = [0u8; 8192];
        loop {
            if !self.started
                && let Some((_, body)) = self.text.split_once("\r\n\r\n")
            {
                self.text = body.to_string();
                self.started = true;
            }
            while self.started
                && let Some((frame, rest)) = self.text.split_once("\n\n")
            {
                let (frame, rest) = (frame.to_string(), rest.to_string());
                self.text = rest;
                let event = frame.lines().find_map(|l| l.strip_prefix("event: "));
                let data = frame.lines().find_map(|l| l.strip_prefix("data: "));
                if event == Some(kind)
                    && let Some(data) = data
                {
                    return serde_json::from_str(data).unwrap();
                }
            }
            assert!(
                start.elapsed() < WAIT_BOUND,
                "no `{kind}` on the stream: {}",
                self.text
            );
            if let Ok(n) = self.stream.read(&mut buf) {
                self.text.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
    }
}

/// The client contract's promise at both ends of a park (`docs/omnix.md` 4.10's
/// `turn.done` and decisions rows): a decision posted the instant its
/// `approval.needed` reaches the stream, and the next turn posted the
/// instant the last `turn.done` does, are each accepted, never a 409, a
/// hundred times over. Each turn asks anew: the next turn's hook is
/// written once this one's `user` item shows its hook already ran, so
/// nothing runs between a `turn.done` arriving and the next post.
#[test]
fn a_trust_decision_and_the_next_turn_posted_the_instant_they_arrive_are_accepted() {
    let model = fake_model();
    let (_server, addr, token) = start(&model.base_url(), false);
    let cwd = tempfile::tempdir().unwrap();
    let id = session(addr, &token, cwd.path());
    let mut events = Events::open(addr, &token, &id);
    let hook =
        |n: usize| project_with_hook(cwd.path(), &cwd.path().join(format!("prompted-{n}.json")));
    hook(0);
    for n in 0..100 {
        turn(addr, &token, &id);
        let asked = loop {
            let data = events.next("approval.needed");
            if data["kind"] == "trust" {
                break data;
            }
        };
        decide(addr, &token, &id, &asked["tool_call_id"], true);
        events.next("user");
        hook(n + 1);
        let done = events.next("turn.done");
        assert_eq!(done["stop"]["type"], "end_turn", "turn {n}: {done}");
    }
}

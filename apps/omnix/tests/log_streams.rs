//! Log streams against the real `omnix serve` binary: a session
//! stream resumed from `Last-Event-ID` or `?after=`, the paged log, and the
//! one server per home lock (`docs/omnix.md` 4.6 and 4.10).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server {
    child: Child,
    home: tempfile::TempDir,
    _user_home: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(home: &Path, user_home: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", user_home)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for_boot(home: &Path) -> (SocketAddr, String) {
    let path = home.join("serve.json");
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            let port = v["port"].as_u64().unwrap() as u16;
            return (
                SocketAddr::from(([127, 0, 0, 1], port)),
                v["token"].as_str().unwrap().to_string(),
            );
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "omnix serve never wrote {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start() -> (Server, SocketAddr, String) {
    start_with("[routes.default]\ncandidates = [{ provider = \"local\", model = \"m\" }]\n")
}

fn start_with(config: &str) -> (Server, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let child = spawn(home.path(), user_home.path());
    let (addr, token) = wait_for_boot(home.path());
    let server = Server {
        child,
        home,
        _user_home: user_home,
    };
    (server, addr, token)
}

fn request(addr: SocketAddr, raw: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    // The bound only guards a hang; a loaded machine answers well inside it.
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

fn get(addr: SocketAddr, path: &str, token: &str) -> (u16, String) {
    request(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"),
    )
}

/// A session whose log holds its `session` item (seq 1) and `n` more items
/// (seq 2 on), written straight to the log as another process would.
fn session_with(server: &Server, addr: SocketAddr, token: &str, n: u64) -> String {
    let body = json!({"capability": "default"}).to_string();
    let (status, answer) = request(
        addr,
        &format!(
            "POST /sessions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert_eq!(status, 200, "{answer}");
    let id = serde_json::from_str::<Value>(&answer).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let dir = server.home.path().join("runs").join(&id);
    for i in 0..n {
        let data = json!({"text": format!("t{i}")});
        omnix::log::append_item(&dir, "text.delta", data).unwrap();
    }
    id
}

/// `(id, event)` of each SSE frame a session stream sends within a second,
/// keep-alives left out.
fn stream_frames(
    addr: SocketAddr,
    path: &str,
    token: &str,
    extra: &str,
) -> Vec<(Option<u64>, String)> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let req =
        format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut text = String::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => {}
        }
    }
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    body.split("\n\n")
        .filter_map(|frame| {
            let mut id = None;
            let mut kind = None;
            for line in frame.lines() {
                if let Some(v) = line.strip_prefix("id: ") {
                    id = v.parse().ok();
                } else if let Some(v) = line.strip_prefix("event: ") {
                    kind = Some(v.to_string());
                }
            }
            Some((id, kind?))
        })
        .collect()
}

/// A client reconnecting with `Last-Event-ID` (or `?after=`) is sent only
/// the items after it, each numbered, and no header; a first connect still
/// gets the whole log, header first.
#[test]
fn a_reconnect_with_last_event_id_gets_only_the_tail() {
    let (server, addr, token) = start();
    let id = session_with(&server, addr, &token, 5);
    let path = format!("/sessions/{id}/events");

    // A whole replay merges the run of deltas into one
    // frame carrying the run's last `seq`; a resume below reads each row.
    let whole = stream_frames(addr, &path, &token, "");
    assert_eq!(
        whole,
        [
            (None, "header".to_string()),
            (Some(1), "session".to_string()),
            (Some(6), "text.delta".to_string())
        ]
    );

    let tail = stream_frames(addr, &path, &token, "Last-Event-ID: 4\r\n");
    assert_eq!(
        tail,
        [
            (Some(5), "text.delta".to_string()),
            (Some(6), "text.delta".to_string())
        ]
    );
    let tail = stream_frames(addr, &format!("{path}?after=4"), &token, "");
    assert_eq!(tail.len(), 2, "{tail:?}");
    let tail = stream_frames(
        addr,
        &format!("{path}?after=1"),
        &token,
        "Last-Event-ID: 5\r\n",
    );
    assert_eq!(
        tail,
        [(Some(6), "text.delta".to_string())],
        "the header wins"
    );

    let (status, _) = get(addr, &format!("{path}?after=x"), &token);
    assert_eq!(status, 400);
}

/// `GET /sessions/{id}/log` pages the log by `seq` under its bound, never
/// sending the header, and says whether more remain.
#[test]
fn the_paged_log_returns_the_items_after_a_seq_up_to_its_limit() {
    let (server, addr, token) = start();
    let id = session_with(&server, addr, &token, 12);
    let page = |query: &str| {
        let (status, body) = get(addr, &format!("/sessions/{id}/log{query}"), &token);
        (
            status,
            serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        )
    };
    let seqs = |v: &Value| -> Vec<u64> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["seq"].as_u64().unwrap())
            .collect()
    };

    let (status, body) = page("?after=3&limit=4");
    assert_eq!(status, 200, "{body}");
    assert_eq!(seqs(&body), [4, 5, 6, 7]);
    assert_eq!(body["more"], true);
    let (_, body) = page("?after=10&limit=5000");
    assert_eq!(seqs(&body), [11, 12, 13]);
    assert_eq!(body["more"], false);
    let (_, body) = page("");
    assert_eq!(
        seqs(&body),
        (1..=13).collect::<Vec<_>>(),
        "after=0 is the whole log"
    );
    assert_eq!(body["items"][0]["item"], "session", "never the header");

    assert_eq!(page("?limit=0").0, 400);
    assert_eq!(page("?after=-1").0, 400);
    let (status, _) = get(
        addr,
        "/sessions/0123456789abcdef0123456789abcdef/log",
        &token,
    );
    assert_eq!(status, 404);
}

/// The bound holds at 1001 items: a page never carries more than 1000, the
/// rest follows, and an `after` past the end is an empty last page.
#[test]
fn the_paged_log_stops_at_1000_and_is_empty_past_the_end() {
    let (server, addr, token) = start();
    let id = session_with(&server, addr, &token, 1000);
    let page = |query: &str| {
        let (status, body) = get(addr, &format!("/sessions/{id}/log{query}"), &token);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let first = page("?limit=1001");
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 1000);
    assert_eq!(items[999]["seq"], 1000);
    assert_eq!(first["more"], true);
    let rest = page("?after=1000&limit=1000");
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["items"][0]["seq"], 1001);
    assert_eq!(rest["more"], false);
    let past = page("?after=5000");
    assert_eq!(past["items"], json!([]));
    assert_eq!(past["more"], false);
}

/// One server per home: a second `omnix serve` on port 0 is refused with a
/// clear message naming the running one, and once the first is killed (its
/// lock file left behind) a new one takes the lock the OS let go.
#[test]
fn a_second_serve_on_the_same_home_is_refused_and_a_killed_ones_lock_is_taken() {
    let (mut server, _addr, _token) = start();
    let user_home = tempfile::tempdir().unwrap();
    let second = spawn(server.home.path(), user_home.path());
    let out = second.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("omnix serve is already running for"),
        "{said}"
    );
    let boot: Value =
        serde_json::from_slice(&std::fs::read(server.home.path().join("serve.json")).unwrap())
            .unwrap();
    assert!(
        said.contains(&format!("pid {}, port {}", server.child.id(), boot["port"])),
        "{said}"
    );

    // A kill leaves the file but the OS lets the lock go with the process.
    let _ = server.child.kill();
    let _ = server.child.wait();
    assert!(server.home.path().join("serve.lock").is_file());
    std::fs::remove_file(server.home.path().join("serve.json")).unwrap();
    server.child = spawn(server.home.path(), user_home.path());
    wait_for_boot(server.home.path());
    assert_eq!(server.child.try_wait().unwrap(), None, "the new one runs");
}

/// Two servers started at the same moment on one home: exactly one runs
/// and the other exits 1 at once, ten times over.
#[test]
fn two_serves_started_at_once_leave_exactly_one_running() {
    for round in 0..10 {
        let home = tempfile::tempdir().unwrap();
        let user_home = tempfile::tempdir().unwrap();
        let mut a = spawn(home.path(), user_home.path());
        let mut b = spawn(home.path(), user_home.path());
        let start = Instant::now();
        let (loser, mut winner) = loop {
            if let Some(status) = a.try_wait().unwrap() {
                break (status, b);
            }
            if let Some(status) = b.try_wait().unwrap() {
                break (status, a);
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "round {round}: neither was refused"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(loser.code(), Some(1), "round {round}");
        wait_for_boot(home.path());
        assert_eq!(
            winner.try_wait().unwrap(),
            None,
            "round {round}: the other runs"
        );
        let _ = winner.kill();
        let _ = winner.wait();
    }
}

/// The order a client sees at a turn's end (`docs/omnix.md` 4.10's `turn.done`
/// row): `turn.done` reaches the stream as it is written, the session stops
/// running a moment later, and a client that waits for idle before posting
/// its queued turn is never refused.
#[test]
fn a_queued_turn_posted_after_turn_done_and_idle_starts() {
    let mock = httpmock::MockServer::start();
    let chunk1 = json!({"choices": [{"delta": {"content": "hi"}}]});
    let chunk2 = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
    let chunk3 = json!({"choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}});
    let body = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n");
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(body);
    });
    let config = format!(
        "[providers.local]\nbase_url = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"m\" }}]\n",
        mock.base_url()
    );
    let (server, addr, token) = start_with(&config);
    let id = session_with(&server, addr, &token, 0);
    let mut events = TcpStream::connect(addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let req = format!(
        "GET /sessions/{id}/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    events.write_all(req.as_bytes()).unwrap();
    let turn = |text: &str| {
        let body = json!({"text": text}).to_string();
        request(
            addr,
            &format!(
                "POST /sessions/{id}/turns HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
        .0
    };
    assert_eq!(turn("one"), 202);
    let mut seen = String::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while !seen.contains("event: turn.done") {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no turn.done: {seen}"
        );
        if let Ok(n) = events.read(&mut buf) {
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    let (status, _) = get(
        addr,
        &format!("/sessions/{id}/wait?until=idle&timeout=5"),
        &token,
    );
    assert_eq!(status, 200);
    assert_eq!(turn("two"), 202);
}

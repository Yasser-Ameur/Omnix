//! What the `sessions_*` integration tests share: a real
//! `omnix serve` on an ephemeral port over a fresh home, raw HTTP calls
//! against it, and session logs written straight to disk as the server
//! itself writes them, so a test of search, flags or usage reads a log it
//! chose item by item.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a poll waits for a state the server reaches on its own before
/// the test fails as hung: never a fixed sleep, the poll returns as soon as
/// the state shows, so the bound only guards a hang.
pub const POLL_BOUND: Duration = Duration::from_secs(120);

pub fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

/// One running server and its home, killed when the test ends.
pub struct Server {
    pub child: Child,
    pub home: tempfile::TempDir,
    pub port: u16,
    pub token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    pub fn addr(&self) -> std::net::SocketAddr {
        ([127, 0, 0, 1], self.port).into()
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    pub fn runs(&self) -> PathBuf {
        self.home.path().join("runs")
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        let (status, body) = request(
            self.addr(),
            format!(
                "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
                self.token
            )
            .as_bytes(),
        );
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    pub fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let text = body.to_string();
        self.post_raw(path, &text)
    }

    pub fn post_raw(&self, path: &str, text: &str) -> (u16, Value) {
        let raw = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
            self.token,
            text.len(),
        );
        let (status, body) = request(self.addr(), raw.as_bytes());
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    /// `id`'s row, or `None` when the default list leaves it out.
    pub fn row(&self, id: &str) -> Option<Value> {
        let (status, rows) = self.get("/sessions");
        assert_eq!(status, 200);
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
    }

    /// Polls `id`'s row (archived ones included) until `ready` holds.
    pub fn row_until(&self, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
        self.row_within(id, POLL_BOUND, ready)
    }

    /// `row_until` with its own bound, for a state minutes of waits away.
    pub fn row_within(&self, id: &str, bound: Duration, ready: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let found = self.row(id).or_else(|| {
                let (_, rows) = self.get("/sessions?archived=true");
                rows.as_array()
                    .and_then(|rows| rows.iter().find(|r| r["id"] == id).cloned())
            });
            if let Some(row) = found
                && ready(&row)
            {
                return row;
            }
            assert!(
                start.elapsed() < bound,
                "{id}'s row never reached the state the test waited for"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `id`'s log items, header first.
    pub fn items(&self, id: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.runs().join(id).join("log.jsonl")).unwrap();
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The kinds of `id`'s log items, in order, the header left out.
    pub fn kinds(&self, id: &str) -> Vec<String> {
        self.items(id)
            .iter()
            .filter_map(|i| i["item"].as_str().map(str::to_string))
            .collect()
    }

    /// A new session in `cwd` (the server's own folder when `None`).
    pub fn create(&self, cwd: Option<&Path>) -> String {
        let mut body = json!({"capability": "default"});
        if let Some(cwd) = cwd {
            body["cwd"] = json!(cwd.to_string_lossy());
        }
        let (status, answer) = self.post("/sessions", &body);
        assert_eq!(status, 200, "{answer}");
        answer["id"].as_str().unwrap().to_string()
    }

    /// Polls `id`'s log until it holds an item of `kind`.
    pub fn until_item(&self, id: &str, kind: &str) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let items = self.items(id);
            if items.iter().any(|i| i["item"] == kind) {
                return items;
            }
            assert!(start.elapsed() < POLL_BOUND, "{id} never logged {kind}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The server's conventions read `~/.claude` through `OMNIX_USER_HOME`; a
/// test never runs the developer's own hooks and rules. Set once, to a
/// folder that stays empty for the whole run.
fn isolate_user_home() {
    static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
    // SAFETY: set before any server starts in this test process, and the
    // value never changes afterwards.
    unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    // SAFETY: as above.
    unsafe { std::env::set_var("OMNIX_TRUST_ALL", "1") };
    #[cfg(windows)]
    // SAFETY: as above. An MSYS fixture cannot start under the restricted
    // token while another MSYS program runs (`tests/serve.rs` says why).
    unsafe {
        std::env::set_var("OMNIX_SANDBOX", "unconfined")
    };
}

/// A server whose `default` route is the `local` provider at
/// `local_base_url` (the fixture provider), `extra` appended to its
/// `config.toml`; `before` runs on the home before the server starts.
pub fn start(local_base_url: &str, extra: &str, before: impl FnOnce(&Path)) -> Server {
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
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
    before(home.path());
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = wait_for_boot(home.path());
    Server {
        child,
        home,
        port,
        token,
    }
}

fn wait_for_boot(home: &Path) -> (u16, String) {
    let path = home.join("serve.json");
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            return (
                v["port"].as_u64().unwrap() as u16,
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

/// One raw HTTP exchange: the status and the body as text.
pub fn request(addr: std::net::SocketAddr, raw: &[u8]) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw).unwrap();
    // No half close: the server closes first, so the TIME_WAIT is its own
    // and a run does not use up the client's ephemeral ports (serve.rs).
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
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

/// A run id no other fixture of this process shares: lowercase hex, as
/// the server's own ids are, so every route takes it.
pub fn fixture_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    format!("{:x}{:08x}", 0x6000_0000u64 + n, n)
}

/// Writes a session's log under `runs`: its header, a `session` item
/// (`cwd`, `parent`, `kind`, `agent`), then `items` as `(kind, data)`,
/// each numbered with its `seq` as the server's writer numbers it.
pub fn write_log(
    runs: &Path,
    id: &str,
    cwd: &str,
    parent: Option<&str>,
    agent: Option<&str>,
    items: &[(&str, Value)],
) {
    let dir = runs.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut lines = vec![
        json!({"v": 1, "id": id, "capability": "default", "provider": "", "model": "pending", "started_at": "1700000000"})
            .to_string(),
    ];
    let mut session = json!({
        "cwd": cwd,
        "tools": [],
        "parent": parent,
        "kind": if parent.is_some() { "agent" } else { "session" },
    });
    if let Some(agent) = agent {
        session["agent"] = json!({"name": agent});
    }
    lines.push(json!({"item": "session", "data": session, "seq": 1}).to_string());
    for (n, (kind, data)) in items.iter().enumerate() {
        lines.push(json!({"item": kind, "data": data, "seq": n as u64 + 2}).to_string());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(dir.join("log.jsonl"), text).unwrap();
}

/// Appends one item to a log written by `write_log`, numbered after the
/// last one.
pub fn append(runs: &Path, id: &str, kind: &str, data: Value) {
    let path = runs.join(id).join("log.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let seq = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v["seq"].as_u64())
        .max()
        .unwrap_or(0)
        + 1;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, "{}", json!({"item": kind, "data": data, "seq": seq})).unwrap();
}

/// A Chat Completions streaming body answering `text` with no tool call
/// (`tests/serve.rs`'s `text_sse` shape).
pub fn text_stream(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

/// A Chat Completions streaming body carrying one call of `name` with
/// `input` (`tests/serve.rs`'s `tool_call_sse` shape).
pub fn tool_stream(id: &str, name: &str, input: &Value) -> String {
    let chunk1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
    let chunk2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let chunk3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let chunk4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!(
        "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {chunk4}\n\ndata: [DONE]\n\n"
    )
}

/// The request body httpmock received, as text.
pub fn body_text(req: &httpmock::HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

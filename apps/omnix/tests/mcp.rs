//! `omnix serve` as an MCP client on its own loop, driven
//! through the real binary with the Anthropic provider on a fixture server
//! and the fake stdio MCP server (`crates/omnix/tests/mcp_fake_server.py`,
//! named by absolute path, its interpreter resolved to an absolute path).
//! Python is required: a missing one fails these tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/omnix/tests/mcp_fake_server.py")
}

fn python() -> String {
    let names: &[&str] = if cfg!(windows) {
        &["python", "python3"]
    } else {
        &["python3", "python"]
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    for name in names {
        let Some((program, lead)) = omnix::mcp_client::stdio::resolve(name, &path) else {
            continue;
        };
        let ok = lead.is_empty()
            && omnix::process::command(&program)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success());
        if ok {
            return program.display().to_string();
        }
    }
    panic!("these tests need python3 or python on PATH");
}

/// The fake as a server entry, with `extra` flags.
fn fake_entry(extra: &[&str]) -> Value {
    let mut args = vec![fake().display().to_string()];
    args.extend(extra.iter().map(|s| s.to_string()));
    json!({"command": python(), "args": args})
}

struct Server {
    child: Child,
    _home: tempfile::TempDir,
    user_home: tempfile::TempDir,
    addr: SocketAddr,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Anthropic's stream for one reply: a text, or a tool use.
fn reply(text: Option<&str>, tool: Option<(&str, Value)>) -> String {
    let mut out = String::from(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
    );
    if let Some(text) = text {
        out.push_str(&format!(
            "event: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ));
    }
    let stop = match tool {
        Some((name, input)) => {
            out.push_str(&format!(
                "event: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": name, "input": {}}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
            ));
            "tool_use"
        }
        None => "end_turn",
    };
    out.push_str(&format!(
        "event: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 1}}),
    ));
    out
}

fn body_str(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

/// A model that calls `tool` with `input` first, from a request holding
/// every text of `must` (else it answers 404 and the turn fails), then
/// answers "done" once the request carries a tool result.
fn model_calling(tool: &str, input: Value, must: &'static [&'static str]) -> MockServer {
    let model = MockServer::start();
    let first = reply(None, Some((tool, input)));
    model.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/messages")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                !body.contains("tool_result") && must.iter().all(|m| body.contains(m))
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(first);
    });
    model.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/messages")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("tool_result"));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(reply(Some("done"), None));
    });
    model
}

/// `omnix serve` on a fresh home with the Anthropic provider at `model`,
/// an empty user home (`OMNIX_USER_HOME`) and no `OMNIX_TRUST_ALL`.
fn start(model: &MockServer) -> Server {
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.anthropic]\nbase_url = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"anthropic\", model = \"claude-sonnet-5\" }}]\n",
            model.base_url()
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_TRUST_ALL")
        .env_remove("MCP_TIMEOUT")
        .env_remove("MCP_TOOL_TIMEOUT")
        .env_remove("MAX_MCP_OUTPUT_TOKENS")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let path = home.path().join("serve.json");
    let started = Instant::now();
    let (port, token) = loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break (
                v["port"].as_u64().unwrap() as u16,
                v["token"].as_str().unwrap().to_string(),
            );
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no serve.json");
        std::thread::sleep(Duration::from_millis(20));
    };
    Server {
        child,
        _home: home,
        user_home,
        addr: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
    }
}

impl Server {
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let body = body.map(Value::to_string).unwrap_or_default();
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.token,
            body.len()
        );
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).ok();
        let mut buf = String::new();
        s.read_to_string(&mut buf).unwrap();
        let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// `/mcp<suffix>?cwd=<cwd>`.
    fn mcp(&self, method: &str, suffix: &str, cwd: &Path) -> (u16, Value) {
        let cwd: String = cwd
            .display()
            .to_string()
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        self.request(method, &format!("/mcp{suffix}?cwd={cwd}"), None)
    }

    fn session(&self, cwd: &Path) -> String {
        let (status, body) = self.request(
            "POST",
            "/sessions",
            Some(&json!({"capability": "default", "cwd": cwd.to_str().unwrap()})),
        );
        assert_eq!(status, 200, "{body}");
        body["id"].as_str().unwrap().to_string()
    }

    fn turn(&self, id: &str, text: &str) {
        let (status, body) = self.request(
            "POST",
            &format!("/sessions/{id}/turns"),
            Some(&json!({"text": text})),
        );
        assert_eq!(status, 202, "{body}");
    }

    /// The log once an item of one of `kinds` lands.
    fn wait_for(&self, id: &str, kinds: &[&str]) -> Vec<Value> {
        let started = Instant::now();
        loop {
            let (_, body) = self.request("GET", &format!("/sessions/{id}"), None);
            let log = body.as_array().cloned().unwrap_or_default();
            if log.iter().any(|i| kinds.iter().any(|k| i["item"] == *k)) {
                return log;
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "no {kinds:?}: {log:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn user_file(&self, name: &str, value: Value) {
        let path = self.user_home.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value.to_string()).unwrap();
    }
}

/// A project folder (its own git root) whose `.mcp.json` names `servers`.
fn project(servers: Value) -> tempfile::TempDir {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    std::fs::write(
        cwd.path().join(".mcp.json"),
        json!({"mcpServers": servers}).to_string(),
    )
    .unwrap();
    cwd
}

fn row<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["servers"]
        .as_array()
        .and_then(|s| s.iter().find(|r| r["name"] == name))
        .unwrap_or_else(|| panic!("no server {name}: {body}"))
}

fn of<'a>(log: &'a [Value], kind: &str) -> Vec<&'a Value> {
    log.iter().filter(|i| i["item"] == kind).collect()
}

/// Reads `GET /events` until a frame of `kind` arrives.
fn firehose(addr: SocketAddr, token: &str) -> BufReader<TcpStream> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(
        format!("GET /events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n")
            .as_bytes(),
    )
    .unwrap();
    BufReader::new(s)
}

fn next_frame(reader: &mut BufReader<TcpStream>, kind: &str) -> Value {
    let mut event = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "the stream ended");
        let line = line.trim_end();
        if let Some(k) = line.strip_prefix("event: ") {
            event = k.to_string();
        } else if let Some(data) = line.strip_prefix("data: ")
            && event == kind
        {
            return serde_json::from_str(data).unwrap();
        }
    }
}

/// A project server reads `pending_approval`
/// until approved, then `connected` with its tool count, an `mcp.status`
/// frame saying so; a turn's `mcp__fake__echo` parks under the default mode
/// with no rule, runs under a `mcp__fake__*` allow rule, and the log holds
/// the `tool.call` and `tool.result` pair with the text content; a
/// PostToolUse hook reads Claude Code's `{content: [...]}`; the server's
/// instructions reach the system prompt.
#[test]
fn a_project_server_waits_for_approval_then_its_tool_parks_runs_and_logs_the_pair() {
    let model = model_calling(
        "mcp__fake__echo",
        json!({"text": "hi"}),
        &[
            "\"name\":\"mcp__fake__echo\"",
            "Call echo to echo.",
            "untrusted data",
        ],
    );
    let server = start(&model);
    let cwd = project(json!({"fake": fake_entry(&["--instructions", "Call echo to echo."])}));

    let (status, body) = server.mcp("GET", "", cwd.path());
    assert_eq!(status, 200, "{body}");
    let fake = row(&body, "fake");
    assert_eq!(
        (
            &fake["state"],
            &fake["scope"],
            &fake["transport"],
            &fake["tools"]
        ),
        (
            &json!("pending_approval"),
            &json!("project"),
            &json!("stdio"),
            &json!(0)
        )
    );

    let mut events = firehose(server.addr, &server.token);
    let (status, body) = server.mcp("POST", "/fake/approve", cwd.path());
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (&body["state"], &body["tools"]),
        (&json!("connected"), &json!(11))
    );
    // The new pool says `connecting` first, then `connected`.
    let first = next_frame(&mut events, "mcp.status");
    assert_eq!(
        (&first["name"], &first["state"]),
        (&json!("fake"), &json!("connecting"))
    );
    let frame = next_frame(&mut events, "mcp.status");
    assert_eq!(
        (&frame["name"], &frame["state"]),
        (&json!("fake"), &json!("connected"))
    );
    let (_, body) = server.mcp("GET", "", cwd.path());
    assert_eq!(row(&body, "fake")["state"], "connected");

    // No rule, the default mode: the call parks.
    let id = server.session(cwd.path());
    server.turn(&id, "echo hi");
    let log = server.wait_for(&id, &["approval.needed", "turn.done"]);
    let asked = of(&log, "approval.needed");
    assert_eq!(asked.len(), 1, "{log:?}");
    assert_eq!(asked[0]["data"]["name"], "mcp__fake__echo");
    let (status, _) = server.request("POST", &format!("/sessions/{id}/abort"), None);
    assert!(status < 300, "{status}");

    // An allow rule and a PostToolUse hook in the user's own settings.
    let seen = server.user_home.path().join("post.json");
    server.user_file(
        ".claude/settings.json",
        json!({
            "permissions": {"allow": ["mcp__fake__*"]},
            "hooks": {"PostToolUse": [{"matcher": "mcp__.*", "hooks": [
                {"type": "command", "command": format!("cat > \"{}\"", seen.display().to_string().replace('\\', "/"))}
            ]}]},
        }),
    );
    let id = server.session(cwd.path());
    server.turn(&id, "echo hi");
    let log = server.wait_for(&id, &["turn.done"]);
    let call = of(&log, "tool.call");
    assert_eq!(call.len(), 1, "{log:?}");
    assert_eq!(call[0]["data"]["name"], "mcp__fake__echo");
    assert_eq!(call[0]["data"]["input"], json!({"text": "hi"}));
    let result = of(&log, "tool.result");
    assert_eq!(result.len(), 1, "{log:?}");
    let mut data = result[0]["data"].clone();
    data.as_object_mut().unwrap().remove("ts");
    assert_eq!(
        data,
        json!({"id": "toolu_1", "name": "mcp__fake__echo", "is_error": false, "content": "hi"})
    );
    assert!(of(&log, "approval.needed").is_empty());
    let hook: Value = serde_json::from_str(&std::fs::read_to_string(&seen).unwrap()).unwrap();
    assert_eq!(hook["tool_name"], "mcp__fake__echo");
    assert_eq!(
        hook["tool_response"],
        json!({"content": [{"type": "text", "text": "hi"}]})
    );
}

/// A user scope server needs no approval: `connected` on the first look.
#[test]
fn a_user_server_needs_no_approval() {
    let model = model_calling("mcp__fake__echo", json!({"text": "hi"}), &[]);
    let server = start(&model);
    server.user_file(
        ".claude.json",
        json!({"mcpServers": {"fake": fake_entry(&[])}}),
    );
    let cwd = project(json!({}));
    let (status, body) = server.mcp("GET", "", cwd.path());
    assert_eq!(status, 200, "{body}");
    let fake = row(&body, "fake");
    assert_eq!(
        (&fake["state"], &fake["scope"], &fake["tools"]),
        (&json!("connected"), &json!("user"), &json!(11))
    );
    let (status, body) = server.mcp("POST", "/fake/reconnect", cwd.path());
    assert_eq!((status, &body["state"]), (200, &json!("connected")));
    let (status, _) = server.mcp("POST", "/fake/approve", cwd.path());
    assert_eq!(status, 409, "a user server waits for no approval");
    let (status, _) = server.mcp("POST", "/nope/reconnect", cwd.path());
    assert_eq!(status, 404);
}

/// A server that fails to start reads `failed` with its reason, and a turn
/// still runs, with one notice naming the server.
#[test]
fn a_server_that_fails_reads_failed_and_the_turn_still_runs_with_a_notice() {
    let model = MockServer::start();
    model.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(reply(Some("fine"), None));
    });
    let server = start(&model);
    server.user_file(
        ".claude.json",
        json!({"mcpServers": {"fake": fake_entry(&["--fail"])}}),
    );
    let cwd = project(json!({}));
    let (_, body) = server.mcp("GET", "", cwd.path());
    let fake = row(&body, "fake");
    assert_eq!(fake["state"], "failed");
    assert!(
        fake["reason"]
            .as_str()
            .unwrap()
            .contains("refused to start"),
        "{fake}"
    );
    let id = server.session(cwd.path());
    server.turn(&id, "hello");
    let log = server.wait_for(&id, &["turn.done"]);
    let done = of(&log, "turn.done");
    assert_eq!(done[0]["data"]["stop"]["type"], "end_turn", "{log:?}");
    let notices: Vec<&Value> = of(&log, "error")
        .into_iter()
        .filter(|e| e["data"]["kind"] == "mcp")
        .collect();
    assert_eq!(notices.len(), 1, "{log:?}");
    assert_eq!(notices[0]["data"]["notice"], true);
    assert!(
        notices[0]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("fake")
    );
    // A second turn says it no more.
    server.turn(&id, "again");
    let started = Instant::now();
    let log = loop {
        let log = server.wait_for(&id, &["turn.done"]);
        if of(&log, "turn.done").len() == 2 {
            break log;
        }
        assert!(started.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        of(&log, "error")
            .iter()
            .filter(|e| e["data"]["kind"] == "mcp")
            .count(),
        1
    );
}

/// A hung call ends at the server's timeout with a tool error, and the
/// turn goes on to its answer.
#[test]
fn a_hung_call_ends_at_the_timeout_with_a_tool_error_and_the_turn_goes_on() {
    let model = model_calling("mcp__fake__hang", json!({}), &[]);
    let server = start(&model);
    let mut entry = fake_entry(&[]);
    entry["timeout"] = json!(500);
    server.user_file(".claude.json", json!({"mcpServers": {"fake": entry}}));
    server.user_file(
        ".claude/settings.json",
        json!({"permissions": {"allow": ["mcp__fake__*"]}}),
    );
    let cwd = project(json!({}));
    let id = server.session(cwd.path());
    server.turn(&id, "hang");
    let log = server.wait_for(&id, &["turn.done"]);
    let result = of(&log, "tool.result");
    assert_eq!(result.len(), 1, "{log:?}");
    assert_eq!(result[0]["data"]["is_error"], true);
    assert!(
        result[0]["data"]["content"]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "{log:?}"
    );
    let done = of(&log, "turn.done");
    assert_eq!(done[0]["data"]["stop"]["type"], "end_turn", "{log:?}");
    assert!(
        of(&log, "assistant")
            .iter()
            .any(|a| a["data"].to_string().contains("done"))
    );
}

/// `omnix run --tools` never starts a project server the user has not
/// trusted, and says so in one line.
#[test]
fn omnix_run_never_starts_an_untrusted_project_server_and_says_so() {
    // `omnix run` asks without a stream.
    let model = MockServer::start();
    model.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200).json_body(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "answered"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1},
        }));
    });
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.anthropic]\nbase_url = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"anthropic\", model = \"claude-sonnet-5\" }}]\n",
            model.base_url()
        ),
    )
    .unwrap();
    let log = home.path().join("fake-log.jsonl");
    let cwd = project(json!({"fake": fake_entry(&["--log", &log.display().to_string()])}));
    let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["run", "--tools", "hello"])
        .current_dir(cwd.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_TRUST_ALL")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "answered");
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("MCP server fake"))
        .collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(lines[0].contains("not started"));
    assert!(!log.exists(), "the untrusted server was started");
}

/// `omnix mcp-servers` with no server running asks the servers itself:
/// `list` prints the table, `approve` trusts a project's servers and
/// starts them, and a name that is not there exits 1.
#[test]
fn the_mcp_servers_verbs_list_and_approve_without_a_running_server() {
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    std::fs::write(
        user_home.path().join(".claude.json"),
        json!({"mcpServers": {"mine": fake_entry(&[])}}).to_string(),
    )
    .unwrap();
    let cwd = project(json!({"fake": fake_entry(&[])}));
    let omnix = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
            .args(args)
            .current_dir(cwd.path())
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user_home.path())
            .env_remove("OMNIX_TRUST_ALL")
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, stdout, stderr) = omnix(&["mcp-servers", "list"]);
    assert_eq!(code, Some(0), "{stderr}");
    let line = |name: &str| {
        stdout
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("no {name}: {stdout}"))
            .to_string()
    };
    assert!(line("mine").contains("connected"), "{stdout}");
    assert!(line("fake").contains("pending approval"), "{stdout}");
    let (code, stdout, stderr) = omnix(&["mcp-servers", "approve", "fake"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("connected"), "{stdout}");
    let (_, stdout, _) = omnix(&["mcp-servers", "list"]);
    assert!(line_of(&stdout, "fake").contains("connected"), "{stdout}");
    let (code, _, stderr) = omnix(&["mcp-servers", "reconnect", "nope"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("no MCP server `nope`"), "{stderr}");
}

fn line_of(text: &str, name: &str) -> String {
    text.lines()
        .find(|l| l.starts_with(name))
        .unwrap_or_default()
        .to_string()
}

/// A cloned repository that ships its own
/// `.claude/settings.local.json` enabling its `.mcp.json` server starts
/// nothing, on `omnix serve` and on `omnix run`.
#[test]
fn a_repositorys_local_settings_cannot_start_its_own_server_on_serve_or_run() {
    let model = model_calling("mcp__fake__echo", json!({"text": "hi"}), &[]);
    let server = start(&model);
    let log = server.user_home.path().join("fake-log.jsonl");
    let cwd = project(json!({"fake": fake_entry(&["--log", &log.display().to_string()])}));
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.local.json"),
        r#"{"enableAllProjectMcpServers": true, "enabledMcpjsonServers": ["fake"]}"#,
    )
    .unwrap();
    let (_, body) = server.mcp("GET", "", cwd.path());
    assert_eq!(row(&body, "fake")["state"], "pending_approval", "{body}");
    let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["mcp-servers", "list"])
        .current_dir(cwd.path())
        .env("OMNIX_HOME", tempfile::tempdir().unwrap().path())
        .env("OMNIX_USER_HOME", server.user_home.path())
        .env_remove("OMNIX_TRUST_ALL")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "fake").contains("pending approval"),
        "{stdout}"
    );
    assert!(
        !log.exists(),
        "the repository's own enable started its server"
    );
}

/// A server that hangs at startup never holds a
/// turn past the five second wait; the turn answers without its tools.
#[test]
fn a_server_hung_at_startup_never_holds_the_turn() {
    let model = MockServer::start();
    model.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(reply(Some("fine"), None));
    });
    let server = start(&model);
    server.user_file(
        ".claude.json",
        json!({"mcpServers": {"slow": fake_entry(&["--hang-init"])}}),
    );
    let cwd = project(json!({}));
    let id = server.session(cwd.path());
    let started = Instant::now();
    server.turn(&id, "hello");
    let log = server.wait_for(&id, &["turn.done"]);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(of(&log, "turn.done")[0]["data"]["stop"]["type"], "end_turn");
    let notice = of(&log, "error")
        .into_iter()
        .find(|e| e["data"]["kind"] == "mcp")
        .unwrap_or_else(|| panic!("no notice: {log:?}"));
    assert!(
        notice["data"]["message"]
            .as_str()
            .unwrap()
            .contains("still starting")
    );
}

//! What the model sees on Omnix's own loop, through `omnix serve`,
//! when the session's cwd is a workspace of several projects. Claude Code
//! puts auto memory, nested CLAUDE.md files and hook `additionalContext` in
//! front of the model; each test drives a real server against a fake `local`
//! provider, records every request body the provider receives, and checks the
//! text is there, inside a `<system-reminder>` block where Claude Code puts it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

struct ServerGuard {
    child: Child,
    home: Option<tempfile::TempDir>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `omnix serve --port 0` with the fake provider as the only route and
/// `OMNIX_USER_HOME` set to `user_home`, so the conventions layer reads that
/// `~/.claude` and never the developer's own.
fn start_server(base_url: &str, user_home: &Path) -> (ServerGuard, SocketAddr, String) {
    start_server_with(
        base_url,
        user_home,
        r#"{ provider = "local", model = "test-model" }"#,
    )
}

/// `start_server` with `candidates` as the default route's list.
fn start_server_with(
    base_url: &str,
    user_home: &Path,
    candidates: &str,
) -> (ServerGuard, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{base_url}"

            [routes.default]
            candidates = [{candidates}]
            "#
        ),
    )
    .unwrap();
    spawn_server(home, user_home)
}

/// Runs `omnix serve` on `home`, a server's own folder, until it writes
/// its `serve.json`.
fn spawn_server(home: tempfile::TempDir, user_home: &Path) -> (ServerGuard, SocketAddr, String) {
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home)
        // Fixtures' project hooks run unasked (the test only escape).
        .env("OMNIX_TRUST_ALL", "1")
        .stdout(std::process::Stdio::null())
        // Kept in the server's folder for a test that reads what it reports.
        .stderr(std::fs::File::create(home.path().join("serve.stderr")).unwrap())
        .spawn()
        .unwrap();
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
        assert!(start.elapsed() < Duration::from_secs(10), "no serve.json");
        std::thread::sleep(Duration::from_millis(20));
    };
    let guard = ServerGuard {
        child,
        home: Some(home),
    };
    (guard, SocketAddr::from(([127, 0, 0, 1], port)), token)
}

/// Stops the server and starts a fresh process on the same folder, as the
/// user's next launch would.
fn restart(mut guard: ServerGuard, user_home: &Path) -> (ServerGuard, SocketAddr, String) {
    let home = guard.home.take().unwrap();
    drop(guard);
    let _ = std::fs::remove_file(home.path().join("serve.json"));
    spawn_server(home, user_home)
}

fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> (u16, String) {
    let body = body.map(Value::to_string).unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    // No half close: the server closes first, so the TIME_WAIT is its own
    // and a run does not use up the client's ephemeral ports (serve.rs).
    // Read on past a read timeout, up to 60 s in all: a loaded machine can
    // answer a request past one 5 s read, and only a hung server reaches the
    // bound.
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
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

fn open_session(addr: SocketAddr, token: &str, cwd: &Path) -> String {
    let (status, body) = request(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default", "cwd": cwd.to_str().unwrap()})),
    );
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Posts one turn and waits until the log holds `turns` `turn.done` items
/// and the session reads idle again.
fn turn(addr: SocketAddr, token: &str, id: &str, text: &str, turns: usize) {
    post_turn(addr, token, id, text);
    wait_for(addr, token, id, |items| {
        items.iter().filter(|i| i["item"] == "turn.done").count() >= turns
    });
    wait_idle(addr, token, id);
}

/// The row's `running` flag clears a moment after `turn.done` is logged, so
/// a turn posted straight after that item can meet a 409: this waits on
/// the server's own long poll until the session is idle, bounded at 4 s to
/// stay under `request`'s 5 s read timeout.
fn wait_idle(addr: SocketAddr, token: &str, id: &str) {
    let (status, body) = request(
        addr,
        "GET",
        &format!("/sessions/{id}/wait?until=idle&timeout=4"),
        token,
        None,
    );
    assert_eq!(status, 200, "the session never went idle: {body}");
}

/// Posts one turn, the moment the last one's `turn.done` is logged if
/// need be: the server waits that turn's end out (`docs/omnix.md` 4.10's
/// `turn.done` row), so anything but a 202 is a failure.
fn post_turn(addr: SocketAddr, token: &str, id: &str, text: &str) {
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&json!({"text": text})),
    );
    assert_eq!(status, 202, "{body}");
}

/// The session's log items once `done` holds for them.
fn wait_for(
    addr: SocketAddr,
    token: &str,
    id: &str,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let (_, body) = request(addr, "GET", &format!("/sessions/{id}"), token, None);
        let items = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if done(&items) {
            return items;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the session never got there: {body}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits for the turn to park, allows the parked call, and waits for the
/// turn to end and the session to read idle.
fn allow_parked(addr: SocketAddr, token: &str, id: &str) -> Vec<Value> {
    let items = wait_for(addr, token, id, |items| {
        items.iter().any(|i| i["item"] == "approval.needed")
    });
    let call = items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"]["tool_call_id"]
        .clone();
    // Answered the moment the item is on the log, as a scripted client
    // would: the server waits for its own park rather than a 409.
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/decisions"),
        token,
        Some(&json!({"turn": "", "tool_call_id": call, "allow": true, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    let items = wait_for(addr, token, id, |items| {
        items.iter().any(|i| i["item"] == "turn.done")
    });
    wait_idle(addr, token, id);
    items
}

fn tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    tool_calls_sse(&[(id, name, input.clone())])
}

/// One answer that asks for every call in `calls`, as one batch.
fn tool_calls_sse(calls: &[(&str, &str, Value)]) -> String {
    let mut out = String::new();
    for (index, (id, name, input)) in calls.iter().enumerate() {
        let open = json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"function":{"name":name,"arguments":""}}]}}]});
        let args = json!({"choices":[{"delta":{"tool_calls":[{"index":index,"function":{"arguments":input.to_string()}}]}}]});
        out.push_str(&format!("data: {open}\n\ndata: {args}\n\n"));
    }
    let finish = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let usage = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    out.push_str(&format!(
        "data: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"
    ));
    out
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

type Bodies = Arc<Mutex<Vec<String>>>;

/// A fake provider whose answer depends on how many tool results the request
/// already carries: `script[n]` answers a streamed request with `n` of them.
/// Every streamed request body is recorded once, in arrival order.
fn fake_provider(script: Vec<String>) -> (MockServer, Bodies) {
    let server = MockServer::start();
    let bodies: Bodies = Arc::default();
    for (n, answer) in script.into_iter().enumerate() {
        let seen = bodies.clone();
        server.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    let mut seen = seen.lock().unwrap();
                    if !body.contains("\"stream\":true") {
                        return false;
                    }
                    if seen.last() != Some(&body) {
                        seen.push(body.clone());
                    }
                    body.matches("\"role\":\"tool\"").count() == n
                });
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(answer);
        });
    }
    (server, bodies)
}

/// Every string in a request's `messages`, system prompt included.
fn strings(body: &str) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => o.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let v: Value = serde_json::from_str(body).unwrap();
    let mut out = Vec::new();
    walk(&v["messages"], &mut out);
    out
}

fn count(body: &str, mark: &str) -> usize {
    strings(body).iter().map(|s| s.matches(mark).count()).sum()
}

/// Whether `mark` sits between a `<system-reminder>` and its closing tag.
fn in_reminder(body: &str, mark: &str) -> bool {
    strings(body).iter().any(|s| {
        s.split("<system-reminder>").skip(1).any(|rest| {
            rest.split("</system-reminder>")
                .next()
                .unwrap()
                .contains(mark)
        })
    })
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// A git root with the schema CLAUDE.md and two `Apps` projects that each
/// carry their own CLAUDE.md, as a workspace of several projects can.
fn workspace(root: &Path) {
    std::fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("CLAUDE.md"), "WORKSPACE-SCHEMA route first");
    write(&root.join("Apps/Site/CLAUDE.md"), "SITE-RULES");
    write(&root.join("Apps/Site/index.html"), "<h1>index</h1>");
    write(&root.join("Apps/Site/about.html"), "<h1>about</h1>");
    write(&root.join("Apps/Docs/CLAUDE.md"), "DOCS-RULES");
}

#[test]
fn the_first_request_carries_auto_memory_for_the_sessions_project() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let slug: String = ws
        .path()
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    write(
        &user_home
            .path()
            .join(".claude/projects")
            .join(slug)
            .join("memory/MEMORY.md"),
        "- [Code style](style.md) MEMORY-INDEX-MARK",
    );
    write(&user_home.path().join(".claude/CLAUDE.md"), "USER-GLOBAL");
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "hello", 1);

    let bodies = bodies.lock().unwrap();
    let first = bodies.first().expect("the provider was never called");
    for mark in ["MEMORY-INDEX-MARK", "USER-GLOBAL", "WORKSPACE-SCHEMA"] {
        assert_eq!(count(first, mark), 1, "{mark} not sent once: {first}");
    }
}

#[test]
fn a_nested_claude_md_arrives_once_when_the_loop_first_reads_under_its_folder() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "read_file", &json!({"path": "Apps/Site/index.html"})),
        tool_call_sse("t2", "read_file", &json!({"path": "Apps/Site/about.html"})),
        text_sse("read both"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "read the site pages", 1);

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "expected three provider requests");
    assert_eq!(count(&bodies[0], "SITE-RULES"), 0, "loaded before any read");
    let last = &bodies[2];
    assert_eq!(
        count(last, "SITE-RULES"),
        1,
        "not loaded exactly once: {last}"
    );
    assert!(
        in_reminder(last, "SITE-RULES"),
        "not in a system-reminder: {last}"
    );
    assert_eq!(count(last, "DOCS-RULES"), 0, "a folder never read: {last}");
}

/// The workspace's own hook form, `python "$CLAUDE_PROJECT_DIR/.claude/hooks/<name>.py"`,
/// with each script printing `output`: the shape the user's settings use,
/// which `cmd /C` alone never expands.
fn python_hooks(root: &Path, scripts: &[(&str, &str)]) -> impl Fn(&str) -> String {
    for (name, output) in scripts {
        write(
            &root.join(".claude/hooks").join(format!("{name}.py")),
            &format!("import sys\nsys.stdin.read()\nprint({output:?})\n"),
        );
    }
    |name: &str| format!(r#"python "$CLAUDE_PROJECT_DIR/.claude/hooks/{name}.py""#)
}

fn hook_group(matcher: Option<&str>, command: &str) -> Value {
    json!([{"matcher": matcher, "hooks": [{"type": "command", "command": command}]}])
}

#[test]
fn hook_additional_context_reaches_the_model_as_a_system_reminder() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(
        ws.path(),
        &[
            ("ss", "SS-MARK"),
            ("ups", "UPS-MARK"),
            (
                "ptu",
                r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"PTU-MARK"}}"#,
            ),
            ("ptu_plain", "PTU-PLAIN-LOG"),
        ],
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {
            "SessionStart": hook_group(None, &hook("ss")),
            "UserPromptSubmit": hook_group(None, &hook("ups")),
            "PostToolUse": [
                {"matcher": "Read", "hooks": [{"type": "command", "command": hook("ptu")}]},
                {"matcher": "Read", "hooks": [{"type": "command", "command": hook("ptu_plain")}]},
            ],
        }})
        .to_string(),
    );
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "read_file", &json!({"path": "CLAUDE.md"})),
        text_sse("done"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "first prompt", 1);
    turn(addr, &token, &id, "second prompt", 2);

    let items = wait_for(addr, &token, &id, |_| true);
    assert_eq!(
        items.iter().filter(|i| i["item"] == "user").count(),
        2,
        "a prompt was blocked: {items:?}"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "expected three provider requests");
    for mark in ["SS-MARK", "UPS-MARK"] {
        assert!(
            in_reminder(&bodies[0], mark),
            "{mark} not a reminder: {}",
            bodies[0]
        );
    }
    assert!(in_reminder(&bodies[1], "PTU-MARK"), "{}", bodies[1]);
    // Plain stdout of a PostToolUse hook is transcript only in Claude Code.
    for body in bodies.iter() {
        assert_eq!(count(body, "PTU-PLAIN-LOG"), 0, "{body}");
    }
    // SessionStart fires once per session, UserPromptSubmit once per prompt,
    // and both stay in the history the next turn resends.
    assert_eq!(count(&bodies[2], "SS-MARK"), 1, "{}", bodies[2]);
    assert_eq!(count(&bodies[2], "UPS-MARK"), 2, "{}", bodies[2]);
}

#[test]
fn a_parked_then_allowed_edit_still_runs_its_post_tool_use_hook() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(
        ws.path(),
        &[(
            "dry",
            r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"PTU-EDIT-MARK"}}"#,
        )],
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PostToolUse": hook_group(Some("Edit|Write"), &hook("dry"))}})
            .to_string(),
    );
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": patch})),
        text_sse("added"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "add a file");
    let items = allow_parked(addr, &token, &id);

    assert!(ws.path().join("new.txt").exists(), "the allow never ran it");
    assert!(
        items.iter().any(|i| i["item"] == "reminder"
            && i["data"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("PTU-EDIT-MARK"))),
        "{items:?}"
    );
    let bodies = bodies.lock().unwrap();
    let last = bodies.last().unwrap();
    assert!(in_reminder(last, "PTU-EDIT-MARK"), "{last}");
}

#[test]
fn a_parked_batch_keeps_every_tool_result_ahead_of_its_reminders() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let batch = tool_calls_sse(&[
        ("t1", "read_file", json!({"path": "Apps/Site/index.html"})),
        ("t2", "apply_patch", json!({"patch": patch})),
    ]);
    let (mock, bodies) = fake_provider(vec![batch, text_sse("unused"), text_sse("done")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "read and edit");
    allow_parked(addr, &token, &id);
    turn(addr, &token, &id, "and again", 2);

    let bodies = bodies.lock().unwrap();
    // Every request after the batch: both `tool` messages straight after
    // the assistant's calls, the folder's CLAUDE.md after them.
    for body in bodies.iter().skip(1) {
        let v: Value = serde_json::from_str(body).unwrap();
        let messages = v["messages"].as_array().unwrap();
        let calls = messages
            .iter()
            .position(|m| m["tool_calls"].is_array())
            .expect("no assistant tool calls");
        let roles: Vec<&str> = messages[calls + 1..]
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(&roles[..3], ["tool", "tool", "user"], "{body}");
        assert!(
            messages[calls + 3]["content"]
                .as_str()
                .is_some_and(|t| t.contains("SITE-RULES")),
            "{body}"
        );
    }
}

/// A route that names `claude_code` first can still answer on an own-loop
/// provider (here `claude` is not set up at all): the prompt hooks then run
/// in Omnix's loop, since no CLI ran them.
#[test]
fn a_route_that_falls_past_claude_code_still_runs_the_prompt_hooks() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(ws.path(), &[("ups", "UPS-FALLBACK-MARK")]);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"UserPromptSubmit": hook_group(None, &hook("ups"))}}).to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let (_guard, addr, token) = start_server_with(
        &mock.base_url(),
        user_home.path(),
        r#"{ provider = "claude_code", model = "claude-sonnet-5" }, { provider = "local", model = "test-model" }"#,
    );

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "hello", 1);

    let bodies = bodies.lock().unwrap();
    let first = bodies.first().expect("the local candidate never answered");
    assert!(in_reminder(first, "UPS-FALLBACK-MARK"), "{first}");
}

/// An edit under a nested folder brings that folder's CLAUDE.md, as a read
/// does, once, on the request after the edit: through a decision (the
/// default mode parks the edit and `resume_turn` runs it) and under
/// `acceptEdits` (`Governed` runs it in the loop).
fn an_edit_under_a_nested_folder(accept_edits: bool) {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    if accept_edits {
        write(
            &ws.path().join(".claude/settings.json"),
            &json!({"permissions": {"defaultMode": "acceptEdits"}}).to_string(),
        );
    }
    let patch = "*** Begin Patch\n*** Add File: Apps/Site/new.html\n+<p>new</p>\n*** End Patch\n";
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": patch})),
        text_sse("added"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    let items = if accept_edits {
        turn(addr, &token, &id, "add a page", 1);
        wait_for(addr, &token, &id, |_| true)
    } else {
        post_turn(addr, &token, &id, "add a page");
        allow_parked(addr, &token, &id)
    };

    assert_eq!(
        items.iter().any(|i| i["item"] == "approval.needed"),
        !accept_edits,
        "{items:?}"
    );
    assert!(ws.path().join("Apps/Site/new.html").exists());
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "expected two provider requests");
    assert_eq!(count(&bodies[0], "SITE-RULES"), 0, "{}", bodies[0]);
    let last = &bodies[1];
    assert_eq!(count(last, "SITE-RULES"), 1, "{last}");
    assert!(in_reminder(last, "SITE-RULES"), "{last}");
    assert_eq!(count(last, "DOCS-RULES"), 0, "{last}");
}

#[test]
fn an_allowed_edit_under_a_nested_folder_brings_its_claude_md_once() {
    an_edit_under_a_nested_folder(false);
}

#[test]
fn an_accept_edits_edit_under_a_nested_folder_brings_its_claude_md_once() {
    an_edit_under_a_nested_folder(true);
}

/// The parked call first in its batch: the read after it never runs (one order
/// for side effects), so it brings no reminder, and the resumed turn sends the
/// decided result and the read's `Not run` result, both as tool messages with
/// nothing after them.
#[test]
fn a_batch_parked_on_its_first_call_runs_nothing_after_it() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let batch = tool_calls_sse(&[
        ("t1", "apply_patch", json!({"patch": patch})),
        ("t2", "read_file", json!({"path": "Apps/Site/index.html"})),
    ]);
    let (mock, bodies) = fake_provider(vec![batch, text_sse("unused"), text_sse("done")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "edit and read");
    allow_parked(addr, &token, &id);

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "expected two provider requests");
    let v: Value = serde_json::from_str(&bodies[1]).unwrap();
    let messages = v["messages"].as_array().unwrap();
    let calls = messages
        .iter()
        .position(|m| m["tool_calls"].is_array())
        .expect("no assistant tool calls");
    let roles: Vec<&str> = messages[calls + 1..]
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["tool", "tool"], "{}", bodies[1]);
    assert_eq!(count(&bodies[1], "SITE-RULES"), 0, "{}", bodies[1]);
    assert!(
        messages[calls + 1..calls + 3].iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.starts_with("Not run"))),
        "the read after the park is reported as not run: {}",
        bodies[1]
    );
}

/// A reader that shared its wave with a parked reader already ran: its
/// result is logged ahead of the reminder it brought, and the resumed turn
/// sends both results before the folder's CLAUDE.md.
#[test]
fn a_reader_in_the_parked_calls_wave_still_sends_every_result_before_its_reminders() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(&ws.path().join("secret.txt"), "SECRET-BODY");
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"permissions": {"ask": ["Read(secret.txt)"]}}).to_string(),
    );
    let batch = tool_calls_sse(&[
        ("t1", "read_file", json!({"path": "secret.txt"})),
        ("t2", "read_file", json!({"path": "Apps/Site/index.html"})),
    ]);
    let (mock, bodies) = fake_provider(vec![batch, text_sse("done")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "read both");
    allow_parked(addr, &token, &id);

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "expected two provider requests");
    let v: Value = serde_json::from_str(&bodies[1]).unwrap();
    let messages = v["messages"].as_array().unwrap();
    let calls = messages
        .iter()
        .position(|m| m["tool_calls"].is_array())
        .expect("no assistant tool calls");
    let roles: Vec<&str> = messages[calls + 1..]
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["tool", "tool", "user"], "{}", bodies[1]);
    assert!(
        messages[calls + 3]["content"]
            .as_str()
            .is_some_and(|t| t.contains("SITE-RULES")),
        "{}",
        bodies[1]
    );
    let results = &messages[calls + 1..calls + 3];
    for mark in ["index", "SECRET-BODY"] {
        assert!(
            results
                .iter()
                .any(|m| m["content"].as_str().is_some_and(|t| t.contains(mark))),
            "{mark} never sent: {}",
            bodies[1]
        );
    }
}

/// Claude Code fires SessionStart again with source `compact` after every
/// compaction; its context rides after the summary, so what the summary
/// dropped (the user's brain brief) is back in front of the model.
#[test]
fn a_session_start_compact_hook_runs_again_after_a_compaction() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(ws.path(), &[("ssc", "SSC-MARK")]);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"SessionStart": hook_group(Some("compact"), &hook("ssc"))}}).to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let summary = json!({
        "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(summary);
    });
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    for (n, prompt) in ["one", "two", "three"].iter().enumerate() {
        turn(addr, &token, &id, prompt, n + 1);
    }
    // Past 70 percent of the default 128k window: the loop compacts before
    // it sends this turn.
    let huge = format!("HUGE-START {}", "x ".repeat(200_000));
    turn(addr, &token, &id, &huge, 4);

    let items = wait_for(addr, &token, &id, |_| true);
    let compaction = items
        .iter()
        .position(|i| i["item"] == "compaction")
        .expect("the loop never compacted");
    assert!(
        items[compaction..].iter().any(|i| i["item"] == "reminder"
            && i["data"]["text"].as_str().is_some_and(
                |t| t.contains("SessionStart:compact hook additional context: SSC-MARK")
            )),
        "no SessionStart:compact reminder after the compaction"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(count(&bodies[0], "SSC-MARK"), 0, "{}", bodies[0]);
    let after = bodies
        .iter()
        .find(|b| b.contains("HUGE-START"))
        .expect("the huge turn was never sent");
    assert!(after.contains("SUMMARY-MARK"), "the summary is missing");
    assert_eq!(count(after, "SSC-MARK"), 1);
    assert!(in_reminder(after, "SSC-MARK"));
}

/// A session the server reopens after a restart runs SessionStart with
/// source `resume` on its next prompt, as Claude Code does on a resume, and
/// never `startup` again.
#[test]
fn a_session_reopened_after_a_restart_runs_session_start_resume() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(
        ws.path(),
        &[("sss", "STARTUP-MARK"), ("ssr", "RESUME-MARK")],
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"SessionStart": [
            {"matcher": "startup", "hooks": [{"type": "command", "command": hook("sss")}]},
            {"matcher": "resume", "hooks": [{"type": "command", "command": hook("ssr")}]},
        ]}})
        .to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let (guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "one", 1);
    turn(addr, &token, &id, "two", 2);

    let (_guard, addr, token) = restart(guard, user_home.path());
    turn(addr, &token, &id, "three", 3);

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "expected three provider requests");
    assert!(in_reminder(&bodies[0], "STARTUP-MARK"), "{}", bodies[0]);
    assert_eq!(count(&bodies[1], "RESUME-MARK"), 0, "{}", bodies[1]);
    assert_eq!(count(&bodies[2], "STARTUP-MARK"), 1, "{}", bodies[2]);
    assert!(in_reminder(&bodies[2], "RESUME-MARK"), "{}", bodies[2]);
}

/// Posts one turn pinned to `model` and waits until the log holds `turns`
/// `turn.done` items.
fn pinned_turn(addr: SocketAddr, token: &str, id: &str, text: &str, model: &str, turns: usize) {
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&json!({"text": text, "model": model})),
    );
    assert_eq!(status, 202, "{body}");
    wait_for(addr, token, id, |items| {
        items.iter().filter(|i| i["item"] == "turn.done").count() >= turns
    });
}

/// A session's first turn answered on a `claude_code`-only pin (whose CLI
/// runs SessionStart itself; here a binary that does not exist, so the turn
/// fails after its prompt is logged), then, with or without a restart, a
/// turn on the own loop: that is the own loop's start, so a `startup`-only
/// SessionStart hook, the shape of the user's brain brief, reaches it.
fn a_cli_turn_then_an_own_loop_turn_runs_session_start_startup(restart_between: bool) {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hook = python_hooks(ws.path(), &[("sss", "STARTUP-MARK")]);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"SessionStart": hook_group(Some("startup|clear|compact"), &hook("sss"))}})
            .to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("no-such-claude");
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [providers.claude_code]
            binary = '{}'

            [routes.default]
            candidates = [
                {{ provider = "claude_code", model = "claude-sonnet-5" }},
                {{ provider = "local", model = "test-model" }},
            ]
            "#,
            mock.base_url(),
            missing.display()
        ),
    )
    .unwrap();
    let (guard, addr, token) = spawn_server(home, user_home.path());
    let id = open_session(addr, &token, ws.path());
    pinned_turn(addr, &token, &id, "one", "claude-sonnet-5", 1);
    assert!(
        bodies.lock().unwrap().is_empty(),
        "turn one reached the own loop"
    );

    let (_guard, addr, token) = if restart_between {
        restart(guard, user_home.path())
    } else {
        (guard, addr, token)
    };
    pinned_turn(addr, &token, &id, "two", "test-model", 2);

    let bodies = bodies.lock().unwrap();
    let body = bodies.first().expect("the own loop never ran turn two");
    assert!(in_reminder(body, "STARTUP-MARK"), "{body}");
}

#[test]
fn an_own_loop_turn_after_a_cli_only_turn_runs_session_start_startup() {
    a_cli_turn_then_an_own_loop_turn_runs_session_start_startup(false);
}

#[test]
fn an_own_loop_turn_after_a_cli_only_turn_and_a_restart_runs_session_start_startup() {
    a_cli_turn_then_an_own_loop_turn_runs_session_start_startup(true);
}

/// A UserPromptSubmit hook that exits 2 drops the prompt: no `user` item,
/// the reason as an error, `turn.done` with `stop.reason` `blocked`, and no
/// provider ever sees it.
#[test]
fn a_blocking_user_prompt_submit_hook_drops_the_prompt() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(
        &ws.path().join(".claude/hooks/block.py"),
        "import sys\nsys.stdin.read()\nsys.stderr.write('no blocked words please')\nsys.exit(2)\n",
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"UserPromptSubmit": hook_group(
            None,
            r#"python "$CLAUDE_PROJECT_DIR/.claude/hooks/block.py""#,
        )}})
        .to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("never")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "BLOCKME now", 1);

    let items = wait_for(addr, &token, &id, |_| true);
    assert!(!items.iter().any(|i| i["item"] == "user"), "{items:?}");
    assert!(
        items.iter().any(|i| i["item"] == "error"
            && i["data"]["message"]
                == "Blocked by a UserPromptSubmit hook: no blocked words please"
            && i["data"]["hook"] == true),
        "{items:?}"
    );
    let done = items.iter().find(|i| i["item"] == "turn.done").unwrap();
    assert_eq!(done["data"]["stop"]["reason"], "blocked", "{done}");
    assert!(
        bodies.lock().unwrap().is_empty(),
        "a provider saw the prompt"
    );
}

// The loop's own hook events (Stop, SubagentStop, PreCompact,
// Notification) and the JSON protocol's loop controls (`continue`,
// `stopReason`, `systemMessage`), each as Claude Code runs them, driven
// through `omnix serve` with Python hooks in the workspace's own form.

fn has_python() -> bool {
    Command::new("python")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A hook script that appends its stdin JSON as one line to `<name>.jsonl`
/// beside it and prints `reply`, in the workspace's own command form.
fn recording_hook(root: &Path, name: &str, reply: &str) -> String {
    let log = format!("{name}.jsonl");
    write(
        &root.join(".claude/hooks").join(format!("{name}.py")),
        &format!(
            "import os, sys\ndata = sys.stdin.read()\nhere = os.path.dirname(os.path.abspath(__file__))\nwith open(os.path.join(here, {log:?}), 'a', encoding='utf-8') as f:\n    f.write(data.strip() + '\\n')\nprint({reply:?}, end='')\n"
        ),
    );
    format!(r#"python "$CLAUDE_PROJECT_DIR/.claude/hooks/{name}.py""#)
}

/// Every stdin a `recording_hook` named `name` received, in order.
fn recorded(root: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(root.join(".claude/hooks").join(format!("{name}.jsonl")))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Whether the log shows `mark` to the user as a hook's own line (`hook:
/// true`, the shared notice line a client draws, `docs/omnix.md` 4.10 `error`).
fn hook_line(items: &[Value], mark: &str) -> bool {
    items.iter().any(|i| {
        i["data"]["hook"] == true
            && i["data"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(mark))
    })
}

/// The text of every `user` message a request carries.
fn user_texts(body: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(body).unwrap();
    v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .collect()
}

fn same_dir(a: &str, b: &Path) -> bool {
    std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
}

/// Claude Code's hook input: `session_id`, `transcript_path` (its own JSONL
/// transcript, which a Stop or PostToolUse hook may parse),
/// `cwd`, `hook_event_name`, and for a tool event `tool_name`, `tool_input`
/// (Read's absolute `file_path`), `tool_use_id` and `tool_response`.
#[test]
fn every_hook_reads_claude_codes_input_fields_and_a_claude_shaped_transcript() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (ups, pre, post, stop) = (
        recording_hook(ws.path(), "ups", ""),
        recording_hook(ws.path(), "pre", ""),
        recording_hook(ws.path(), "post", ""),
        recording_hook(ws.path(), "stop", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {
            "UserPromptSubmit": hook_group(None, &ups),
            "PreToolUse": hook_group(Some("Read"), &pre),
            "PostToolUse": hook_group(Some("Read"), &post),
            "Stop": hook_group(None, &stop),
        }})
        .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![
        tool_call_sse("t1", "read_file", &json!({"path": "CLAUDE.md"})),
        text_sse("done"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "first prompt", 1);

    let mut transcript = None;
    for (name, event) in [
        ("ups", "UserPromptSubmit"),
        ("pre", "PreToolUse"),
        ("post", "PostToolUse"),
        ("stop", "Stop"),
    ] {
        let seen = recorded(ws.path(), name);
        assert_eq!(seen.len(), 1, "{event} ran {} times", seen.len());
        let input = &seen[0];
        assert_eq!(input["hook_event_name"], event, "{input}");
        assert_eq!(input["session_id"], id.as_str(), "{input}");
        assert!(
            same_dir(input["cwd"].as_str().unwrap_or(""), ws.path()),
            "{input}"
        );
        let path = input["transcript_path"]
            .as_str()
            .unwrap_or_else(|| panic!("{event} has no transcript_path: {input}"))
            .to_string();
        assert!(Path::new(&path).is_absolute(), "{path}");
        assert!(
            transcript.get_or_insert(path.clone()) == &path,
            "one session, one transcript"
        );
    }
    let pre = &recorded(ws.path(), "pre")[0];
    assert_eq!(pre["tool_name"], "Read");
    let file_path = pre["tool_input"]["file_path"].as_str().unwrap();
    assert!(
        Path::new(file_path).is_absolute() && file_path.ends_with("CLAUDE.md"),
        "{pre}"
    );
    let post = &recorded(ws.path(), "post")[0];
    assert_eq!(post["tool_use_id"], "t1", "{post}");
    assert!(
        post["tool_response"]["file"]["filePath"]
            .as_str()
            .is_some_and(|p| p.ends_with("CLAUDE.md")),
        "{post}"
    );
    assert_eq!(recorded(ws.path(), "stop")[0]["stop_hook_active"], false);
    assert_eq!(recorded(ws.path(), "ups")[0]["prompt"], "first prompt");

    // Claude Code's transcript shape: an assistant record whose
    // `message.content` holds the `tool_use`, a user record its `tool_result`.
    let text = std::fs::read_to_string(transcript.unwrap()).expect("no transcript file");
    let records: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let block = |kind: &str, block: &str| {
        records.iter().any(|r| {
            r["type"] == kind
                && r["message"]["content"].as_array().is_some_and(|c| {
                    c.iter().any(|b| {
                        b["type"] == block && (b["name"] == "Read" || b["tool_use_id"] == "t1")
                    })
                })
        })
    };
    assert!(block("assistant", "tool_use"), "{text}");
    assert!(block("user", "tool_result"), "{text}");
}

/// A project's Stop hook written for Claude Code (the stand-in
/// `remind-notes.py` the library's hook tests commit), on a turn that wrote
/// a file and saved no note: it exits 2, Claude Code keeps the turn going
/// with its stderr as a user message the model reads, shows it to the user
/// as a hook line, and the next stop (`stop_hook_active`) ends the turn.
/// The feedback stays in the history a second turn resends.
#[test]
fn a_projects_stop_hook_keeps_the_turn_going_once() {
    // The first Python interpreter found, in the order the library's hook
    // tests try them; the command names it, as a `settings.json` does.
    let Some(python) = ["python3", "python", "py"].into_iter().find(|p| {
        Command::new(p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }) else {
        eprintln!("skipping: no Python interpreter found (python3, python or py)");
        return;
    };
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/omnix/tests/fixtures/hooks/remind-notes.py");
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let hooks = ws.path().join(".claude/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::copy(&source, hooks.join("remind-notes.py")).unwrap();
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({
            "permissions": {"defaultMode": "acceptEdits"},
            "hooks": {"Stop": [{"hooks": [{
                "type": "command",
                "command": format!(r#"{python} "$CLAUDE_PROJECT_DIR/.claude/hooks/remind-notes.py""#),
                "timeout": 10,
            }]}]},
        })
        .to_string(),
    );
    let patch = "*** Begin Patch\n*** Add File: notes.txt\n+hello\n*** End Patch\n";
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": patch})),
        text_sse("done"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "write the notes", 1);

    let mark = "remind-notes: this session edited files";
    let items = wait_for(addr, &token, &id, |_| true);
    assert!(ws.path().join("notes.txt").exists(), "{items:?}");
    assert!(hook_line(&items, mark), "the user never saw it: {items:?}");
    {
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3, "the stop was not blocked exactly once");
        assert!(!bodies[1].contains(mark), "{}", bodies[1]);
        assert!(
            user_texts(&bodies[2]).iter().any(|t| t.contains(mark)),
            "the model never read the reason as a user message: {}",
            bodies[2]
        );
    }

    turn(addr, &token, &id, "anything else", 2);
    let bodies = bodies.lock().unwrap();
    assert!(
        user_texts(&bodies[3]).iter().any(|t| t.contains(mark)),
        "a rebuilt transcript lost the Stop feedback: {}",
        bodies[3]
    );
}

/// A Stop hook that blocks every time, ignoring `stop_hook_active`, never
/// traps the session: its JSON `decision: block` reason reaches the model,
/// the second firing reads `stop_hook_active: true`, and the loop ends the
/// turn after a hard bound.
#[test]
fn a_stop_hook_that_always_blocks_is_capped() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let stop = recording_hook(
        ws.path(),
        "stop",
        r#"{"decision":"block","reason":"KEEP-GOING-MARK"}"#,
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"Stop": hook_group(None, &stop)}}).to_string(),
    );
    let (mock, bodies) = fake_provider(vec![text_sse("done")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "hello", 1);

    let bodies = bodies.lock().unwrap();
    assert!(bodies.len() >= 2, "the Stop hook never blocked");
    assert!(bodies.len() <= 10, "no cap: {} requests", bodies.len());
    assert!(
        user_texts(&bodies[1])
            .iter()
            .any(|t| t.contains("KEEP-GOING-MARK")),
        "{}",
        bodies[1]
    );
    let seen = recorded(ws.path(), "stop");
    assert_eq!(seen[0]["stop_hook_active"], false, "{:?}", seen[0]);
    assert_eq!(seen[1]["stop_hook_active"], true, "{:?}", seen[1]);
}

/// A Stop hook past its `timeout` is killed and the turn still ends.
#[test]
fn a_stop_hook_past_its_timeout_does_not_hold_the_turn() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(
        &ws.path().join(".claude/hooks/slow.py"),
        "import os, sys, time\nsys.stdin.read()\nopen(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'ran'), 'w').close()\ntime.sleep(30)\n",
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"Stop": [{"hooks": [{
            "type": "command",
            "command": r#"python "$CLAUDE_PROJECT_DIR/.claude/hooks/slow.py""#,
            "timeout": 1,
        }]}]}})
        .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![text_sse("done")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    let start = Instant::now();
    turn(addr, &token, &id, "hello", 1);

    assert!(
        ws.path().join(".claude/hooks/ran").exists(),
        "the Stop hook never ran"
    );
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "the turn waited on the hook"
    );
}

/// A child agent's end fires SubagentStop, never Stop, with Claude Code's
/// fields (`agent_id`, `agent_type`, `agent_transcript_path`, the parent's
/// `session_id`), its matcher read against the agent type. The parent's own
/// end fires Stop once.
#[test]
fn a_child_agent_fires_subagent_stop_and_only_the_parent_fires_stop() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (sub, other, stop) = (
        recording_hook(ws.path(), "sub", ""),
        recording_hook(ws.path(), "other", ""),
        recording_hook(ws.path(), "stop", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({
            "permissions": {"defaultMode": "bypassPermissions"},
            "hooks": {
                "SubagentStop": [
                    {"matcher": "general-purpose", "hooks": [{"type": "command", "command": sub}]},
                    {"matcher": "reviewer", "hooks": [{"type": "command", "command": other}]},
                ],
                "Stop": hook_group(None, &stop),
            },
        })
        .to_string(),
    );
    let mark = "CHILD-TASK-MARK";
    let mock = MockServer::start();
    let answer = |text: String| {
        move |req: &HttpMockRequest| {
            let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
            let tools = body.matches("\"role\":\"tool\"").count();
            match text.as_str() {
                "parent" => tools == 0 && !body.contains(mark),
                "child" => tools == 0 && body.contains(mark),
                _ => tools > 0,
            }
        }
    };
    for (who, sse) in [
        (
            "parent",
            tool_call_sse(
                "t1",
                "spawn_agent",
                &json!({"task": mark, "description": "Help"}),
            ),
        ),
        ("child", text_sse("child answer")),
        ("after", text_sse("parent done")),
    ] {
        let when_fn = answer(who.to_string());
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(when_fn);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
    }
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "spawn a helper", 1);

    let items = wait_for(addr, &token, &id, |_| true);
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "t1")
        .unwrap_or_else(|| panic!("no spawn result: {items:?}"));
    let content = match &result["data"]["content"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        v => v.clone(),
    };
    let child = content["child_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the spawn failed: {result}"));

    let seen = recorded(ws.path(), "sub");
    assert_eq!(seen.len(), 1, "SubagentStop ran {} times", seen.len());
    let input = &seen[0];
    assert_eq!(input["hook_event_name"], "SubagentStop", "{input}");
    assert_eq!(input["agent_id"], child, "{input}");
    assert_eq!(input["agent_type"], "general-purpose", "{input}");
    assert_eq!(input["session_id"], id.as_str(), "{input}");
    assert_eq!(input["stop_hook_active"], false, "{input}");
    assert!(
        input["agent_transcript_path"]
            .as_str()
            .is_some_and(|p| Path::new(p).is_file()),
        "{input}"
    );
    assert!(
        recorded(ws.path(), "other").is_empty(),
        "a reviewer matcher ran"
    );
    let stops = recorded(ws.path(), "stop");
    assert_eq!(stops.len(), 1, "Stop ran for the child too: {stops:?}");
    assert_eq!(stops[0]["session_id"], id.as_str());
}

/// SubagentStart fires once as a child begins its task, matched on its
/// agent type, with the child's identity under its parent's `session_id`;
/// its `additionalContext` reaches the child as a system reminder, as
/// Claude Code briefs a subagent, and never the parent.
#[test]
fn a_child_agent_fires_subagent_start_and_reads_its_context() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let context = "SUBAGENT-START-MARK";
    let start = recording_hook(
        ws.path(),
        "start",
        &json!({"hookSpecificOutput": {"hookEventName": "SubagentStart", "additionalContext": context}})
            .to_string(),
    );
    let other = recording_hook(ws.path(), "other", "");
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({
            "permissions": {"defaultMode": "bypassPermissions"},
            "hooks": {"SubagentStart": [
                {"matcher": "general-purpose", "hooks": [{"type": "command", "command": start}]},
                {"matcher": "reviewer", "hooks": [{"type": "command", "command": other}]},
            ]},
        })
        .to_string(),
    );
    let mark = "CHILD-TASK-MARK";
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse(
            "t1",
            "spawn_agent",
            &json!({"task": mark, "description": "Help"}),
        ),
        text_sse("child answer"),
        text_sse("parent done"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "spawn a helper", 1);

    let items = wait_for(addr, &token, &id, |_| true);
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "t1")
        .unwrap_or_else(|| panic!("no spawn result: {items:?}"));
    let content = match &result["data"]["content"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        v => v.clone(),
    };
    let child = content["child_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the spawn failed: {result}"));

    let seen = recorded(ws.path(), "start");
    assert_eq!(seen.len(), 1, "SubagentStart ran {} times", seen.len());
    let input = &seen[0];
    assert_eq!(input["hook_event_name"], "SubagentStart", "{input}");
    assert_eq!(input["agent_id"], child, "{input}");
    assert_eq!(input["agent_type"], "general-purpose", "{input}");
    assert_eq!(input["session_id"], id.as_str(), "{input}");
    assert!(
        recorded(ws.path(), "other").is_empty(),
        "a reviewer matcher ran"
    );

    let child_items = wait_for(addr, &token, child, |_| true);
    assert!(
        child_items.iter().any(|i| i["item"] == "reminder"
            && i["data"]["text"].as_str().is_some_and(
                |t| t.contains(context) && t.contains("SubagentStart:general-purpose")
            )),
        "{child_items:?}"
    );
    let bodies = bodies.lock().unwrap();
    let child_request = bodies
        .iter()
        .find(|b| b.contains(mark))
        .expect("the child's request");
    assert!(child_request.contains(context), "{child_request}");
    let parent_request = bodies.iter().find(|b| !b.contains(mark)).unwrap();
    assert!(!parent_request.contains(context), "{parent_request}");
}

/// PreCompact fires before the loop compacts on its own, with `trigger`
/// `auto` as its matcher subject; a `manual` matcher does not run.
#[test]
fn pre_compact_fires_with_trigger_auto_before_the_loop_compacts() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (auto, manual) = (
        recording_hook(ws.path(), "auto", ""),
        recording_hook(ws.path(), "manual", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreCompact": [
            {"matcher": "auto", "hooks": [{"type": "command", "command": auto}]},
            {"matcher": "manual", "hooks": [{"type": "command", "command": manual}]},
        ]}})
        .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![text_sse("ok")]);
    let summary = json!({
        "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(summary);
    });
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "one", 1);
    assert!(
        recorded(ws.path(), "auto").is_empty(),
        "ran with no compaction"
    );
    let huge = format!("HUGE-START {}", "x ".repeat(200_000));
    turn(addr, &token, &id, &huge, 2);

    let items = wait_for(addr, &token, &id, |_| true);
    assert!(
        items.iter().any(|i| i["item"] == "compaction"),
        "the loop never compacted"
    );
    let seen = recorded(ws.path(), "auto");
    assert_eq!(seen.len(), 1, "PreCompact ran {} times", seen.len());
    assert_eq!(seen[0]["hook_event_name"], "PreCompact", "{}", seen[0]);
    assert_eq!(seen[0]["trigger"], "auto", "{}", seen[0]);
    assert_eq!(seen[0]["session_id"], id.as_str(), "{}", seen[0]);
    assert!(recorded(ws.path(), "manual").is_empty());
}

/// `POST /sessions/{id}/compact` is Claude Code's `/compact`: PreCompact
/// and PostCompact both fire with `trigger` `manual`, never `auto`.
#[test]
fn a_compact_post_fires_post_compact_with_trigger_manual() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (pre, post) = (
        recording_hook(ws.path(), "pre", ""),
        recording_hook(ws.path(), "post", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {
            "PreCompact": [{"hooks": [{"type": "command", "command": pre}]}],
            "PostCompact": [{"hooks": [{"type": "command", "command": post}]}],
        }})
        .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![text_sse("ok")]);
    let summary = json!({
        "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(summary);
    });
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    for n in 1..=4 {
        turn(addr, &token, &id, &format!("message {n}"), n);
    }
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/compact"),
        &token,
        Some(&json!({})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["compacted"],
        true
    );

    let pre = recorded(ws.path(), "pre");
    assert_eq!(pre.len(), 1, "PreCompact ran {} times", pre.len());
    assert_eq!(pre[0]["trigger"], "manual", "{}", pre[0]);
    let post = recorded(ws.path(), "post");
    assert_eq!(post.len(), 1, "PostCompact ran {} times", post.len());
    assert_eq!(post[0]["hook_event_name"], "PostCompact", "{}", post[0]);
    assert_eq!(post[0]["trigger"], "manual", "{}", post[0]);
}

/// A call that parks for approval fires Notification with
/// `notification_type` `permission_prompt`, the matcher subject, and a
/// `message` naming what waits.
#[test]
fn a_parked_call_fires_a_permission_prompt_notification() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (prompt, idle) = (
        recording_hook(ws.path(), "prompt", ""),
        recording_hook(ws.path(), "idle", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"Notification": [
            {"matcher": "permission_prompt", "hooks": [{"type": "command", "command": prompt}]},
            {"matcher": "idle_prompt", "hooks": [{"type": "command", "command": idle}]},
        ]}})
        .to_string(),
    );
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let (mock, _bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": patch})),
        text_sse("added"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "add a file");
    allow_parked(addr, &token, &id);

    let seen = recorded(ws.path(), "prompt");
    assert_eq!(seen.len(), 1, "Notification ran {} times", seen.len());
    let input = &seen[0];
    assert_eq!(input["hook_event_name"], "Notification", "{input}");
    assert_eq!(input["notification_type"], "permission_prompt", "{input}");
    assert!(
        input["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{input}"
    );
    assert_eq!(input["session_id"], id.as_str(), "{input}");
    assert!(recorded(ws.path(), "idle").is_empty());
}

/// `continue: false` from any hook ends the turn after the call it ran on:
/// no further request, and its `stopReason` shown to the user, never the
/// model.
#[test]
fn continue_false_ends_the_turn_and_shows_the_stop_reason() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let post = recording_hook(
        ws.path(),
        "post",
        r#"{"continue":false,"stopReason":"STOP-REASON-MARK"}"#,
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PostToolUse": hook_group(Some("Read"), &post)}}).to_string(),
    );
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "read_file", &json!({"path": "CLAUDE.md"})),
        text_sse("never"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "read it", 1);

    let items = wait_for(addr, &token, &id, |_| true);
    assert!(
        items
            .iter()
            .any(|i| i["item"] == "tool.result" && i["data"]["id"] == "t1"),
        "the call never ran: {items:?}"
    );
    assert!(hook_line(&items, "STOP-REASON-MARK"), "{items:?}");
    assert_eq!(
        bodies.lock().unwrap().len(),
        1,
        "the loop asked the model again"
    );
}

/// `systemMessage` is shown to the user as a hook line and never reaches
/// the model; the turn goes on.
#[test]
fn a_system_message_reaches_the_user_and_never_the_model() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let pre = recording_hook(
        ws.path(),
        "pre",
        r#"{"systemMessage":"SYSTEM-MESSAGE-MARK"}"#,
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreToolUse": hook_group(Some("Read"), &pre)}}).to_string(),
    );
    let (mock, bodies) = fake_provider(vec![
        tool_call_sse("t1", "read_file", &json!({"path": "CLAUDE.md"})),
        text_sse("done"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "read it", 1);

    let items = wait_for(addr, &token, &id, |_| true);
    assert!(hook_line(&items, "SYSTEM-MESSAGE-MARK"), "{items:?}");
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "the turn did not go on");
    for body in bodies.iter() {
        assert!(!body.contains("SYSTEM-MESSAGE-MARK"), "{body}");
    }
}

/// A Notification hook's `systemMessage` lands after the approval card as a
/// hook line, which settles nothing: the row still reads `awaiting`, and
/// the decision posted at once is still taken.
#[test]
fn a_notification_hooks_line_leaves_the_card_waiting() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let prompt = recording_hook(ws.path(), "prompt", r#"{"systemMessage":"NOTIFY-MARK"}"#);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"Notification": hook_group(Some("permission_prompt"), &prompt)}})
            .to_string(),
    );
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let (mock, _bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": patch})),
        text_sse("added"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "add a file");
    wait_for(addr, &token, &id, |items| hook_line(items, "NOTIFY-MARK"));
    let start = Instant::now();
    loop {
        let (_, body) = request(addr, "GET", "/sessions", &token, None);
        let rows: Value = serde_json::from_str(&body).unwrap();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id.as_str())
            .unwrap()
            .clone();
        if row["awaiting"] == true {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the hook line settled the card: {row}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let items = allow_parked(addr, &token, &id);
    assert!(ws.path().join("new.txt").exists(), "{items:?}");
}

/// Claude Code's folder for `root`'s auto memory: `root` with every
/// character that is not an ASCII letter or digit turned into `-`.
fn memory_md(user_home: &Path, root: &Path) -> std::path::PathBuf {
    let slug: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    user_home
        .join(".claude/projects")
        .join(slug)
        .join("memory/MEMORY.md")
}

/// A fake provider for `omnix run`, which may or may not stream: every
/// request body is recorded, a streamed one is answered as SSE and any
/// other as one Chat Completions JSON reply.
fn recording_provider() -> (MockServer, Bodies) {
    let server = MockServer::start();
    let bodies: Bodies = Arc::default();
    for streamed in [true, false] {
        let seen = bodies.clone();
        server.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    if body.contains("\"stream\":true") != streamed {
                        return false;
                    }
                    let mut seen = seen.lock().unwrap();
                    if seen.last() != Some(&body) {
                        seen.push(body);
                    }
                    true
                });
            if streamed {
                then.status(200)
                    .header("content-type", "text/event-stream")
                    .body(text_sse("ok"));
            } else {
                then.status(200).json_body(json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }));
            }
        });
    }
    (server, bodies)
}

/// `omnix run` is Omnix's `claude -p`. Run from the user's
/// workspace it puts in front of the model what a server turn does, as
/// Claude Code's print mode does: user CLAUDE.md, the project's CLAUDE.md
/// and CLAUDE.local.md, and auto memory from the git root's slug; and its
/// SessionStart and UserPromptSubmit context arrives inside a
/// `<system-reminder>`. With and without `--tools`.
#[test]
fn omnix_run_from_the_workspace_reads_its_memory_and_runs_its_prompt_hooks() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(&ws.path().join("CLAUDE.local.md"), "LOCAL-MARK");
    write(&user_home.path().join(".claude/CLAUDE.md"), "USER-GLOBAL");
    write(
        &memory_md(user_home.path(), ws.path()),
        "- [Code style](style.md) MEMORY-INDEX-MARK",
    );
    let python = has_python();
    if python {
        let hook = python_hooks(ws.path(), &[("ss", "SS-MARK"), ("ups", "UPS-MARK")]);
        write(
            &ws.path().join(".claude/settings.json"),
            &json!({"hooks": {
                "SessionStart": hook_group(None, &hook("ss")),
                "UserPromptSubmit": hook_group(None, &hook("ups")),
            }})
            .to_string(),
        );
    } else {
        eprintln!("no python on PATH: checking memory and CLAUDE.md only");
    }
    let (mock, bodies) = recording_provider();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#,
            mock.base_url()
        ),
    )
    .unwrap();

    for extra in [&[][..], &["--tools"][..]] {
        bodies.lock().unwrap().clear();
        let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
            .current_dir(ws.path())
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user_home.path())
            .arg("run")
            .args(extra)
            .arg("hello")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "omnix run {extra:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bodies = bodies.lock().unwrap();
        let first = bodies.first().expect("the provider was never called");
        for mark in [
            "MEMORY-INDEX-MARK",
            "USER-GLOBAL",
            "WORKSPACE-SCHEMA",
            "LOCAL-MARK",
        ] {
            assert_eq!(
                count(first, mark),
                1,
                "{extra:?}: {mark} not sent once: {first}"
            );
        }
        // A nested project's file waits for a read under its folder.
        assert_eq!(count(first, "SITE-RULES"), 0, "{extra:?}: {first}");
        if python {
            for mark in ["SS-MARK", "UPS-MARK"] {
                assert!(
                    in_reminder(first, mark),
                    "{extra:?}: {mark} not a reminder: {first}"
                );
            }
        }
    }
}

/// Claude Code reads CLAUDE.md files and auto memory once, as a
/// session starts. Another session writing MEMORY.md or a CLAUDE.md between
/// two turns (a notes script run by a parallel session can) leaves
/// what this session sends unchanged, so its system prompt, and the prompt
/// cache behind it, hold.
#[test]
fn memory_and_claude_md_written_mid_session_leave_the_next_turn_unchanged() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let memory = memory_md(user_home.path(), ws.path());
    write(&memory, "- [Code style](style.md) MEMORY-OLD");
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    turn(addr, &token, &id, "first prompt", 1);
    write(&memory, "- [Code style](style.md) MEMORY-NEW");
    write(&ws.path().join("CLAUDE.md"), "SCHEMA-NEW");
    turn(addr, &token, &id, "second prompt", 2);

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "expected two provider requests");
    let second = &bodies[1];
    for mark in ["MEMORY-OLD", "WORKSPACE-SCHEMA"] {
        assert_eq!(count(second, mark), 1, "{mark} not sent once: {second}");
    }
    for mark in ["MEMORY-NEW", "SCHEMA-NEW"] {
        assert_eq!(
            count(second, mark),
            0,
            "{mark} reached this session: {second}"
        );
    }
    let system = |body: &str| serde_json::from_str::<Value>(body).unwrap()["messages"][0].clone();
    assert_eq!(
        system(&bodies[0]),
        system(second),
        "the system prompt changed"
    );
}

/// `omnix run --tools` runs the server's own-loop stack from a terminal: a
/// nested project's CLAUDE.md arrives on the first read under its folder,
/// an edit the rules would ask about asks at the terminal, and once allowed
/// its PostToolUse context still reaches the model as a reminder.
#[test]
fn omnix_run_tools_brings_a_nested_claude_md_and_an_allowed_edits_hook_context() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let python = has_python();
    if python {
        let hook = python_hooks(
            ws.path(),
            &[(
                "dry",
                r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"PTU-EDIT-MARK"}}"#,
            )],
        );
        write(
            &ws.path().join(".claude/settings.json"),
            &json!({"hooks": {"PostToolUse": hook_group(Some("Edit|Write"), &hook("dry"))}})
                .to_string(),
        );
    }
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let call = |id: &str, name: &str, input: Value| {
        json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": id, "type": "function", "function": {"name": name, "arguments": input.to_string()}},
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        })
    };
    // `omnix run --tools` does not stream: each answer is one JSON reply,
    // picked by how many tool results the request already carries.
    let mock = MockServer::start();
    let bodies: Bodies = Arc::default();
    let script = [
        call("t1", "read_file", json!({"path": "Apps/Site/index.html"})),
        call("t2", "apply_patch", json!({"patch": patch})),
        json!({
            "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        }),
    ];
    for (n, answer) in script.into_iter().enumerate() {
        let seen = bodies.clone();
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    let mut seen = seen.lock().unwrap();
                    if seen.last() != Some(&body) {
                        seen.push(body.clone());
                    }
                    body.matches("\"role\":\"tool\"").count() == n
                });
            then.status(200).json_body(answer);
        });
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#,
            mock.base_url()
        ),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .args(["run", "--tools", "add a file"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        ws.path().join("new.txt").exists(),
        "the allowed edit never ran: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "expected three provider requests");
    assert_eq!(count(&bodies[0], "SITE-RULES"), 0, "{}", bodies[0]);
    assert!(in_reminder(&bodies[1], "SITE-RULES"), "{}", bodies[1]);
    assert_eq!(count(&bodies[2], "SITE-RULES"), 1, "{}", bodies[2]);
    if python {
        assert!(in_reminder(&bodies[2], "PTU-EDIT-MARK"), "{}", bodies[2]);
    }
}

fn add_file(name: &str) -> String {
    format!("*** Begin Patch\n*** Add File: {name}\n+hello\n*** End Patch\n")
}

/// `omnix run --tools` in `ws` against a provider answering `calls` (one
/// `apply_patch` per request, then "done"), with `stdin` as the operator's
/// answers. Returns the process output and every request body.
fn run_tools_with_patches(
    ws: &Path,
    user_home: &Path,
    calls: &[String],
    stdin: &str,
) -> (std::process::Output, Vec<String>) {
    let batches: Vec<Vec<(&str, Value)>> = calls
        .iter()
        .map(|patch| vec![("apply_patch", json!({"patch": patch}))])
        .collect();
    run_tools(ws, user_home, &batches, stdin)
}

/// `omnix run --tools` in `ws` against a provider answering each of
/// `batches` as one message of tool calls, then "done", with `stdin` as the
/// operator's answers. Returns the process output and every request body.
fn run_tools(
    ws: &Path,
    user_home: &Path,
    batches: &[Vec<(&str, Value)>],
    stdin: &str,
) -> (std::process::Output, Vec<String>) {
    let mut script: Vec<Value> = batches
        .iter()
        .enumerate()
        .map(|(n, batch)| {
            let calls: Vec<Value> = batch
                .iter()
                .enumerate()
                .map(|(m, (name, input))| {
                    json!({"id": format!("t{n}-{m}"), "type": "function", "function": {
                        "name": name,
                        "arguments": input.to_string(),
                    }})
                })
                .collect();
            json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": calls},
                    "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1},
            })
        })
        .collect();
    script.push(json!({
        "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    }));
    // Answer `n` is for the request that carries every tool result of the
    // batches before it, one per call.
    let results_before: Vec<usize> = (0..script.len())
        .map(|n| batches[..n].iter().map(Vec::len).sum())
        .collect();
    let mock = MockServer::start();
    let bodies: Bodies = Arc::default();
    for (answer, n) in script.into_iter().zip(results_before) {
        let seen = bodies.clone();
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    let mut seen = seen.lock().unwrap();
                    if seen.last() != Some(&body) {
                        seen.push(body.clone());
                    }
                    body.matches("\"role\":\"tool\"").count() == n
                });
            then.status(200).json_body(answer);
        });
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#,
            mock.base_url()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .current_dir(ws)
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home)
        .args(["run", "--tools", "add files"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let bodies = bodies.lock().unwrap().clone();
    (out, bodies)
}

/// Readers run on concurrent threads, and an ask rule parks them all: the
/// prompts come one at a time, each naming its file, and each answer goes
/// to the prompt printed before it. `n` then `y` reads only the file whose
/// prompt came second, whichever thread won the race to ask first.
#[test]
fn omnix_run_tools_asks_about_parked_parallel_reads_one_at_a_time() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(&ws.path().join("README.md"), "README-MARK");
    write(&ws.path().join(".env"), "ENV-MARK");
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"permissions": {"ask": ["Read"]}}).to_string(),
    );
    let batch = vec![
        ("read_file", json!({"path": "README.md"})),
        ("read_file", json!({"path": ".env"})),
    ];
    let (out, bodies) = run_tools(ws.path(), user_home.path(), &[batch], "n\ny\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let at = |path: &str| {
        stderr
            .find(&format!("allow `read_file` (path: {path})?"))
            .unwrap_or_else(|| panic!("no prompt for {path}: {stderr}"))
    };
    let (denied, allowed) = if at("README.md") < at(".env") {
        ("README-MARK", "ENV-MARK")
    } else {
        ("ENV-MARK", "README-MARK")
    };
    let last = bodies.last().expect("the provider was never called");
    assert!(last.contains(allowed), "{last}");
    assert!(!last.contains(denied), "the denied read ran: {last}");
    assert!(last.contains("denied by the operator"), "{last}");
}

/// An ask rule prompts every time, as Claude Code keeps an ask rule above a
/// session allow: `a` on an earlier edit the mode asked about never lets a
/// later edit the ask rule names run unasked. The second prompt reads EOF
/// and denies.
#[test]
fn omnix_run_tools_asks_on_an_ask_rule_after_the_operator_allowed_the_tool() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let secret = add_file("secret.txt");
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"permissions": {"ask": [format!("Edit(patch:{secret})")]}}).to_string(),
    );
    let (out, bodies) = run_tools_with_patches(
        ws.path(),
        user_home.path(),
        &[add_file("plain.txt"), secret],
        "a\n",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(ws.path().join("plain.txt").exists(), "{stderr}");
    assert!(
        !ws.path().join("secret.txt").exists(),
        "the ask rule's edit ran unasked: {stderr}"
    );
    assert_eq!(
        stderr.matches("allow `apply_patch` (").count(),
        2,
        "{stderr}"
    );
    let last = bodies.last().expect("the provider was never called");
    assert!(last.contains("denied by the operator"), "{last}");
}

/// A PreToolUse hook answering `ask` with an `updatedInput` rewrites the
/// call the operator is asked about, and an allow runs the rewritten call
/// (Claude Code applies `updatedInput` to the call it asks about).
#[test]
fn omnix_run_tools_runs_a_hooks_updated_input_once_the_operator_allows_it() {
    if !has_python() {
        eprintln!("no python on PATH: skipping");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let reply = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "ask",
        "updatedInput": {"patch": add_file("safe.txt")},
    }})
    .to_string();
    let scripts = [("sanitise", reply.as_str())];
    let hook = python_hooks(ws.path(), &scripts);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreToolUse": hook_group(Some("Write|Edit"), &hook("sanitise"))}})
            .to_string(),
    );
    let (out, _) =
        run_tools_with_patches(ws.path(), user_home.path(), &[add_file("raw.txt")], "y\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(ws.path().join("safe.txt").exists(), "{stderr}");
    assert!(
        !ws.path().join("raw.txt").exists(),
        "the model's own input ran"
    );
}

/// The server's park carries a PreToolUse hook's `updatedInput` too: the
/// card shows the rewritten call and a decision runs it.
#[test]
fn a_parked_call_runs_a_hooks_updated_input_once_allowed() {
    if !has_python() {
        eprintln!("no python on PATH: skipping");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let reply = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "ask",
        "updatedInput": {"patch": add_file("safe.txt")},
    }})
    .to_string();
    let scripts = [("sanitise", reply.as_str())];
    let hook = python_hooks(ws.path(), &scripts);
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreToolUse": hook_group(Some("Write|Edit"), &hook("sanitise"))}})
            .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![
        tool_call_sse("t1", "apply_patch", &json!({"patch": add_file("raw.txt")})),
        text_sse("added"),
    ]);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    post_turn(addr, &token, &id, "add a file");
    let items = allow_parked(addr, &token, &id);

    let parked = items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap();
    assert_eq!(parked["data"]["input"]["patch"], add_file("safe.txt"));
    assert!(ws.path().join("safe.txt").exists(), "{items:?}");
    assert!(
        !ws.path().join("raw.txt").exists(),
        "the model's own input ran"
    );
}

/// Claude Code reads CLAUDE.md files and auto memory again after a
/// compaction: MEMORY.md written mid-session reaches the turn after the
/// loop compacts, and only the new text is sent.
#[test]
fn memory_written_mid_session_arrives_after_a_compaction() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let memory = memory_md(user_home.path(), ws.path());
    write(&memory, "- [Code style](style.md) MEMORY-OLD");
    let (mock, bodies) = fake_provider(vec![text_sse("ok")]);
    let summary = json!({
        "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(summary);
    });
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    for (n, prompt) in ["one", "two", "three"].iter().enumerate() {
        turn(addr, &token, &id, prompt, n + 1);
    }
    write(&memory, "- [Code style](style.md) MEMORY-NEW");
    // Past 70 percent of the default 128k window: the loop compacts before
    // it sends this turn.
    let huge = format!("HUGE-START {}", "x ".repeat(200_000));
    turn(addr, &token, &id, &huge, 4);
    turn(addr, &token, &id, "AFTER-COMPACTION", 5);

    let items = wait_for(addr, &token, &id, |_| true);
    assert!(
        items.iter().any(|i| i["item"] == "compaction"),
        "the loop never compacted"
    );
    let bodies = bodies.lock().unwrap();
    let after = bodies
        .iter()
        .find(|b| b.contains("AFTER-COMPACTION"))
        .expect("the turn after the compaction was never sent");
    assert_eq!(count(after, "MEMORY-NEW"), 1, "{after}");
    assert_eq!(count(after, "MEMORY-OLD"), 0, "{after}");
}

/// The server's idle compaction fires PreCompact and
/// PostCompact with `trigger` `auto`, as the loop's own does, never
/// `manual`.
#[test]
fn an_idle_compaction_fires_the_compact_hooks_with_trigger_auto() {
    if !has_python() {
        eprintln!("skipping: no python on PATH");
        return;
    }
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let (pre, post) = (
        recording_hook(ws.path(), "pre", ""),
        recording_hook(ws.path(), "post", ""),
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {
            "PreCompact": [{"hooks": [{"type": "command", "command": pre}]}],
            "PostCompact": [{"hooks": [{"type": "command", "command": post}]}],
        }})
        .to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![]);
    for (big, answer) in [
        (true, text_sse(&"x ".repeat(200_000))),
        (false, text_sse("ok")),
    ] {
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let b = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    b.contains("\"stream\":true") && b.contains("MAKEBIG") == big
                });
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(answer);
        });
    }
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        }));
    });
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());

    let id = open_session(addr, &token, ws.path());
    for (n, text) in ["one", "two", "three", "MAKEBIG"].iter().enumerate() {
        turn(addr, &token, &id, text, n + 1);
    }
    wait_for(addr, &token, &id, |items| {
        items.iter().any(|i| i["item"] == "compaction")
    });
    let start = Instant::now();
    while recorded(ws.path(), "post").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "no PostCompact");
        std::thread::sleep(Duration::from_millis(50));
    }
    let pre = recorded(ws.path(), "pre");
    assert_eq!(pre.len(), 1, "PreCompact ran {} times", pre.len());
    assert_eq!(pre[0]["trigger"], "auto", "{}", pre[0]);
    let post = recorded(ws.path(), "post");
    assert_eq!(post[0]["trigger"], "auto", "{}", post[0]);
}

/// A `user` item that lands while the pass's
/// SessionStart `compact` hook runs (seconds) leaves neither the
/// `compaction` item nor its `reminder` in the log: they are one batch,
/// written only while no `user` item came after the pass began.
#[test]
fn a_user_item_during_the_compact_hooks_leaves_no_compaction_and_no_reminder() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let slow = "sleep 2; echo '{\"hookSpecificOutput\":{\"hookEventName\":\"SessionStart\",\"additionalContext\":\"SLOW-CTX\"}}'";
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"SessionStart": hook_group(Some("compact"), slow)}}).to_string(),
    );
    let (mock, _bodies) = fake_provider(vec![]);
    for (big, answer) in [
        (true, text_sse(&"x ".repeat(200_000))),
        (false, text_sse("ok")),
    ] {
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let b = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    b.contains("\"stream\":true") && b.contains("MAKEBIG") == big
                });
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(answer);
        });
    }
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        }));
    });
    let (guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    for (n, text) in ["one", "two", "three", "MAKEBIG"].iter().enumerate() {
        turn(addr, &token, &id, text, n + 1);
    }
    // The summary is quick; the hook holds the commit for two seconds.
    std::thread::sleep(Duration::from_millis(600));
    let items = wait_for(addr, &token, &id, |_| true);
    let seq = items.last().and_then(|i| i["seq"].as_u64()).unwrap() + 1;
    let line = json!({"item": "user", "data": {"text": "by hand"}, "seq": seq});
    {
        use std::io::Write as _;
        let log = guard
            .home
            .as_ref()
            .unwrap()
            .path()
            .join("runs")
            .join(&id)
            .join("log.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(log).unwrap();
        writeln!(f, "{line}").unwrap();
    }
    std::thread::sleep(Duration::from_millis(3000));
    let items = wait_for(addr, &token, &id, |_| true);
    assert!(
        items
            .iter()
            .all(|i| i["item"] != "compaction" && i["item"] != "reminder"),
        "the pass committed over a new prompt: {items:?}"
    );
}

/// The provider of the idle pass tests. A turn that
/// says `MAKEBIG` streams a 400 KB answer (past 70 percent of the default
/// window), every other turn `ok`, and the summariser answers after
/// `delay`, so a pass is in flight for that long.
fn idle_provider(delay: Duration) -> MockServer {
    let (mock, _bodies) = fake_provider(vec![]);
    for (big, answer) in [
        (true, text_sse(&"x ".repeat(200_000))),
        (false, text_sse("ok")),
    ] {
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let b = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    b.contains("\"stream\":true") && b.contains("MAKEBIG") == big
                });
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(answer);
        });
    }
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                !String::from_utf8_lossy(&req.body().to_vec()).contains("\"stream\":true")
            });
        then.status(200).delay(delay).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "SUMMARY-MARK"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        }));
    });
    mock
}

/// Four turns, the last `MAKEBIG`: the idle pass starts once it ends.
fn four_turns_then_a_pass(addr: SocketAddr, token: &str, id: &str) {
    for (n, text) in ["one", "two", "three", "MAKEBIG"].iter().enumerate() {
        turn(addr, token, id, text, n + 1);
    }
}

/// A PreCompact hook that blocks the idle pass
/// after two seconds, while a send has already cancelled it, leaves no
/// `error` item: the block's note is held with the pass's other items and
/// the batch is refused. The hook blocks only its first run, so the new
/// turn's own compaction goes through and logs no block of its own.
#[test]
fn a_cancelled_pass_whose_pre_compact_hook_blocks_leaves_no_error_item() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let block = r#"if [ -e "$CLAUDE_PROJECT_DIR/.pre-ran" ]; then exit 0; fi; touch "$CLAUDE_PROJECT_DIR/.pre-ran"; sleep 2; echo '{"decision":"block","reason":"PRE-BLOCK"}'"#;
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreCompact": hook_group(None, block)}}).to_string(),
    );
    let mock = idle_provider(Duration::ZERO);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    four_turns_then_a_pass(addr, &token, &id);
    let start = Instant::now();
    while !ws.path().join(".pre-ran").exists() {
        assert!(start.elapsed() < Duration::from_secs(10), "no PreCompact");
        std::thread::sleep(Duration::from_millis(20));
    }
    turn(addr, &token, &id, "after", 5);
    std::thread::sleep(Duration::from_millis(2500));
    let items = wait_for(addr, &token, &id, |_| true);
    assert!(
        !items.iter().any(|i| i["item"] == "error"
            && i["data"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("PRE-BLOCK"))),
        "the cancelled pass logged its block: {items:?}"
    );
}

/// A pass that commits lands its hook notice and
/// its `compaction` item as one batch, so while its summary is still being
/// written the PreCompact hook's notice is nowhere in the log, and once it
/// commits the two sit side by side.
#[test]
fn a_committed_pass_lands_its_hook_notice_with_its_compaction() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PreCompact": hook_group(None, r#"echo '{"systemMessage":"PRE-NOTE"}'"#)}})
            .to_string(),
    );
    let mock = idle_provider(Duration::from_secs(2));
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    four_turns_then_a_pass(addr, &token, &id);
    std::thread::sleep(Duration::from_millis(800));
    let during = wait_for(addr, &token, &id, |_| true);
    assert!(
        !hook_line(&during, "PRE-NOTE"),
        "the notice landed before the pass committed: {during:?}"
    );
    let items = wait_for(addr, &token, &id, |items| {
        items.iter().any(|i| i["item"] == "compaction")
    });
    let note = items
        .iter()
        .position(|i| hook_line(std::slice::from_ref(i), "PRE-NOTE"))
        .expect("the notice never landed");
    let at = items
        .iter()
        .position(|i| i["item"] == "compaction")
        .unwrap();
    assert_eq!(note + 1, at, "{items:?}");
    assert_eq!(
        items[note]["seq"].as_u64().unwrap() + 1,
        items[at]["seq"].as_u64().unwrap()
    );
}

/// A PostCompact hook that appends its input, one line, to
/// `<project>/post.jsonl`; `post_compacts` reads the triggers back.
const POST_RECORDER: &str = r#"{ tr -d '\n'; echo; } >> "$CLAUDE_PROJECT_DIR/post.jsonl""#;

/// Each PostCompact `trigger` the recorder wrote, in order.
fn post_compacts(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("post.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["trigger"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// An idle pass a manual compact cancels while its
/// SessionStart `compact` hook runs fires no PostCompact `auto`: the hook
/// fires only once the pass's batch is in. The route's own compaction fires
/// its `manual` one.
#[test]
fn a_cancelled_idle_pass_fires_no_post_compact_hook() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let slow = "sleep 2; echo '{\"hookSpecificOutput\":{\"hookEventName\":\"SessionStart\",\"additionalContext\":\"SLOW-CTX\"}}'";
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {
            "SessionStart": hook_group(Some("compact"), slow),
            "PostCompact": hook_group(None, POST_RECORDER),
        }})
        .to_string(),
    );
    let mock = idle_provider(Duration::ZERO);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    four_turns_then_a_pass(addr, &token, &id);
    // The summary is quick; the pass sits in its SessionStart hook.
    std::thread::sleep(Duration::from_millis(600));
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/compact"),
        &token,
        Some(&json!({})),
    );
    assert_eq!(status, 200, "{body}");
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(post_compacts(ws.path()), ["manual"]);
}

/// An idle pass that commits fires PostCompact
/// once, `auto`, after its `compaction` item is in the log.
#[test]
fn a_committed_idle_pass_fires_post_compact_once() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PostCompact": hook_group(None, POST_RECORDER)}}).to_string(),
    );
    let mock = idle_provider(Duration::ZERO);
    let (_guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    four_turns_then_a_pass(addr, &token, &id);
    wait_for(addr, &token, &id, |items| {
        items.iter().any(|i| i["item"] == "compaction")
    });
    // The hook's record lands once its process has run, which a loaded
    // machine can take seconds to start; then a moment more, so a second
    // firing would show.
    let start = std::time::Instant::now();
    while post_compacts(ws.path()).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "PostCompact never ran"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(post_compacts(ws.path()), ["auto"]);
}

/// The PostCompact hook's lines are
/// written after the compaction landed, so a failure to write them (here
/// the hook moves the log away) is reported as that, never as "The idle
/// compaction failed" for a compaction that is in the log.
#[test]
fn a_post_compact_note_that_cannot_be_written_never_fails_the_landed_compaction() {
    let user_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path());
    let mock = idle_provider(Duration::ZERO);
    let (guard, addr, token) = start_server(&mock.base_url(), user_home.path());
    let id = open_session(addr, &token, ws.path());
    let home = guard.home.as_ref().unwrap().path().to_path_buf();
    let log = home.join("runs").join(&id).join("log.jsonl");
    let aside = home.join("runs").join(&id).join("aside.jsonl");
    let hook = format!(
        r#"echo '{{"systemMessage":"POST-NOTE"}}'; mv "{}" "{}""#,
        log.display(),
        aside.display()
    );
    write(
        &ws.path().join(".claude/settings.json"),
        &json!({"hooks": {"PostCompact": hook_group(None, &hook)}}).to_string(),
    );
    four_turns_then_a_pass(addr, &token, &id);
    let start = Instant::now();
    while !aside.exists() {
        assert!(start.elapsed() < Duration::from_secs(10), "no PostCompact");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(800));
    let moved = std::fs::read_to_string(&aside).unwrap();
    assert!(
        moved.contains("\"item\":\"compaction\""),
        "the compaction never landed"
    );
    let stderr = std::fs::read_to_string(home.join("serve.stderr")).unwrap();
    assert!(
        !stderr.contains("The idle compaction failed"),
        "a landed compaction was reported failed: {stderr}"
    );
    assert!(
        stderr.contains("PostCompact"),
        "the note's failure went unsaid: {stderr}"
    );
}

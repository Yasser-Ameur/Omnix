//! The hook events and handlers that need a server
//! (`docs/omnix.md` 4.15), driven through the real `omnix serve` binary
//! with a fake local provider: the person's No and its PermissionDenied,
//! the human input observers on a parked approval, an `agent` hook's child,
//! an `asyncRewake` hook's system turn, a `model` pin's switch hooks and a
//! worktree child's CwdChanged. Every hook is the user's own (an empty
//! `~/.claude` per server), so no project trust is asked.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

/// How long a wait on a turn, a child process or a server runs before the
/// test fails as hung. Every wait returns as soon as its state shows, so
/// the bound only guards a hang; a loaded machine stays well inside it.
const HANG_GUARD: Duration = Duration::from_secs(120);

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
/// provider at `base_url` with `models` as its candidates, the user's
/// `~/.claude/settings.json` holding `hooks`.
fn start(base_url: &str, models: &[&str], hooks: Value) -> (Server, SocketAddr, String) {
    start_with(base_url, models, json!({ "hooks": hooks }), None)
}

/// A user mod `m` under the server's `<home>/mods`, its module `module`.
fn user_mod(home: &Path, module: &str) {
    let dir = home.join("mods").join("m");
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        json!({"name": "m"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.ts"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/register.ts"), module).unwrap();
}

thread_local! {
    /// A module the next `start_with` installs as a user mod.
    static MODULE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// `start` with the user's whole `settings` and, when given, their
/// `~/.claude.json` (`claude_json`), where user MCP servers are declared.
fn start_with(
    base_url: &str,
    models: &[&str],
    settings: Value,
    claude_json: Option<Value>,
) -> (Server, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let candidates = models
        .iter()
        .map(|m| format!("{{ provider = \"local\", model = \"{m}\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{base_url}\"\n\n[routes.default]\ncandidates = [{candidates}]\n"
        ),
    )
    .unwrap();
    if let Some(module) = MODULE.with(|m| m.borrow_mut().take()) {
        user_mod(home.path(), &module);
    }
    std::fs::create_dir_all(user_home.path().join(".claude")).unwrap();
    std::fs::write(
        user_home.path().join(".claude").join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    if let Some(claude_json) = claude_json {
        std::fs::write(
            user_home.path().join(".claude.json"),
            claude_json.to_string(),
        )
        .unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_omnix"));
    command
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env_remove("OMNIX_TRUST_ALL")
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    command.env("OMNIX_SANDBOX", "unconfined");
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
        assert!(start.elapsed() < Duration::from_secs(10), "no serve.json");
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
    s.set_read_timeout(Some(HANG_GUARD)).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn body_str(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

fn tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let chunk1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
    let chunk2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let chunk3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let chunk4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!(
        "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {chunk4}\n\ndata: [DONE]\n\n"
    )
}

/// Every request body the fake model was sent, in order.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A mock answering the requests `when` takes with `body`, each one it
/// takes kept in `seen` (once, though the matcher may be asked again).
fn answer(
    model: &MockServer,
    seen: &Seen,
    when: impl Fn(&str) -> bool + Send + Sync + 'static,
    body: String,
) {
    let seen = seen.clone();
    model.mock(|w, then| {
        w.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let text = body_str(req);
                let takes = when(&text);
                if takes {
                    let mut seen = seen.lock().unwrap();
                    if seen.last() != Some(&text) {
                        seen.push(text);
                    }
                }
                takes
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(body);
    });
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

/// Posts a turn, waiting out the 409 of a turn just ending, bounded.
fn turn(addr: SocketAddr, token: &str, id: &str, body: Value) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let (status, answer) = request(
            addr,
            "POST",
            &format!("/sessions/{id}/turns"),
            token,
            Some(&body),
        );
        if status == 409 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        assert_eq!(status, 202, "{answer}");
        return;
    }
}

fn items(addr: SocketAddr, token: &str, id: &str) -> Vec<Value> {
    let (_, body) = request(addr, "GET", &format!("/sessions/{id}"), token, None);
    body.as_array().cloned().unwrap_or_default()
}

/// The log once `done` holds of it, bounded.
fn wait_until(
    addr: SocketAddr,
    token: &str,
    id: &str,
    what: &str,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let log = items(addr, token, id);
        if done(&log) {
            return log;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "never {what}: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn count(log: &[Value], kind: &str) -> usize {
    log.iter().filter(|i| i["item"] == kind).count()
}

/// A hook command that appends its stdin to `out` as one JSON line, then
/// prints `reply`.
fn capture(out: &Path, reply: &str) -> String {
    let out = out.display().to_string().replace('\\', "/");
    format!("cat >> \"{out}\"; echo >> \"{out}\"; echo '{reply}'")
}

fn captured(out: &Path) -> Vec<Value> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Waits, bounded, for the session to park, and returns the parked call's
/// id.
fn parked(addr: SocketAddr, token: &str, id: &str) -> String {
    let log = wait_until(addr, token, id, "parked", |log| {
        count(log, "approval.needed") > 0
    });
    let call = log
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"]["tool_call_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _) = request(
        addr,
        "GET",
        &format!("/sessions/{id}/wait?until=parked&timeout=10"),
        token,
        None,
    );
    assert_eq!(status, 200);
    call
}

const RETRY_LINE: &str = "A PermissionDenied hook says this call may be tried again.";
const PATCH: &str = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";

/// The person's No on a parked call fires PermissionDenied with Claude
/// Code's fields, and its `retry: true` reaches the model in the refused
/// call's result; ApprovalRequested fires as the card appears and
/// ApprovalResolved as the No lands, each with the call and its id.
#[test]
fn a_persons_no_fires_permission_denied_and_the_approval_observers() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let (asked, resolved, denied) = (
        scratch.path().join("asked.jsonl"),
        scratch.path().join("resolved.jsonl"),
        scratch.path().join("denied.jsonl"),
    );
    let hooks = json!({
        "ApprovalRequested": [{"matcher": "Write", "hooks": [{"type": "command", "command": capture(&asked, "{}")}]}],
        "ApprovalResolved": [{"hooks": [{"type": "command", "command": capture(&resolved, "{}")}]}],
        "PermissionDenied": [{"matcher": "Write", "hooks": [{"type": "command", "command": capture(
            &denied,
            r#"{"hookSpecificOutput":{"hookEventName":"PermissionDenied","retry":true}}"#,
        )}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("\"role\":\"tool\""),
        text_sse("understood"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\""),
        tool_call_sse("t1", "apply_patch", &json!({"patch": PATCH})),
    );
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "add a file"}));
    let call = parked(addr, &token, &id);
    assert_eq!(call, "t1");

    let fired = captured(&asked);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "ApprovalRequested");
    assert_eq!(fired[0]["session_id"], id);
    assert_eq!(fired[0]["tool_name"], "Write");
    assert_eq!(fired[0]["tool_input"]["content"], "hello");
    assert!(
        fired[0]["tool_input"]["file_path"]
            .as_str()
            .unwrap()
            .ends_with("new.txt"),
        "{fired:?}"
    );
    assert_eq!(fired[0]["tool_use_id"], "t1");
    assert_eq!(fired[0]["kind"], "tool");

    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/decisions"),
        &token,
        Some(&json!({"turn": "", "tool_call_id": call, "allow": false, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    let log = wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);

    let fired = captured(&resolved);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "ApprovalResolved");
    assert_eq!(fired[0]["tool_name"], "Write");
    assert_eq!(fired[0]["tool_use_id"], "t1");
    assert_eq!(fired[0]["decision"], "deny");
    assert_eq!(fired[0]["by"], "person");
    assert_eq!(fired[0]["kind"], "tool");

    let fired = captured(&denied);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "PermissionDenied");
    assert_eq!(fired[0]["tool_name"], "Write");
    assert_eq!(fired[0]["tool_use_id"], "t1");
    assert!(
        fired[0]["reason"]
            .as_str()
            .unwrap()
            .contains("denied by the operator"),
        "{fired:?}"
    );
    let result = log
        .iter()
        .find(|i| i["item"] == "tool.result")
        .expect("the refused call's result");
    assert_eq!(result["data"]["is_error"], true);
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .ends_with(RETRY_LINE),
        "{result}"
    );
    assert!(!cwd.path().join("new.txt").exists());
    assert!(
        seen.lock().unwrap().iter().any(|b| b.contains(RETRY_LINE)),
        "the model never read the retry line"
    );
}

/// An `agent` hook runs a child of the session on the session's route with
/// the readers alone, the hook input in its first message; its `ok: false`
/// refuses the call. The child's own calls meet the session's hooks (a
/// PreToolUse deny on Read binds its `read_file`) but no `type: agent`
/// hook, so the hook never fires itself again; it hands nothing back to
/// its parent, and a `hook` item names it.
#[test]
fn an_agent_hook_runs_a_reading_child_whose_answer_blocks_the_call() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let read_out = scratch.path().join("read.jsonl");
    let deny_read = format!(
        "{}; echo NO-READS 1>&2; exit 2",
        capture(&read_out, "{}").rsplit_once("; echo").unwrap().0
    );
    let hooks = json!({
        "PreToolUse": [
            {"matcher": "Write|Read", "hooks": [{"type": "agent", "prompt": "AGENT-HOOK-PROMPT $ARGUMENTS", "timeout": 60}]},
            {"matcher": "Read", "hooks": [{"type": "command", "command": deny_read}]},
        ],
        "SubagentStop": [{"hooks": [{"type": "command", "command": "echo WAKE-ME 1>&2; exit 2", "asyncRewake": true}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("AGENT-HOOK-PROMPT") && b.contains("\"role\":\"tool\""),
        text_sse(r#"I could not read. {"ok": false, "reason": "AGENT-SAYS-NO"}"#),
    );
    answer(
        &model,
        &seen,
        |b| b.contains("AGENT-HOOK-PROMPT") && !b.contains("\"role\":\"tool\""),
        tool_call_sse("r1", "read_file", &json!({"path": "a.txt"})),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("AGENT-HOOK-PROMPT") && b.contains("\"role\":\"tool\""),
        text_sse("parent done"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("AGENT-HOOK-PROMPT") && !b.contains("\"role\":\"tool\""),
        tool_call_sse("t1", "apply_patch", &json!({"patch": PATCH})),
    );
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "add a file"}));
    let log = wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);

    let result = log
        .iter()
        .find(|i| i["item"] == "tool.result")
        .expect("the refused call's result");
    assert_eq!(result["data"]["is_error"], true);
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .contains("AGENT-SAYS-NO"),
        "{result}"
    );
    assert!(!cwd.path().join("new.txt").exists());
    let hook = log
        .iter()
        .find(|i| i["item"] == "hook")
        .unwrap_or_else(|| panic!("no hook item: {log:?}"));
    assert_eq!(hook["data"]["event"], "PreToolUse");
    assert_eq!(hook["data"]["type"], "agent");
    assert_eq!(hook["data"]["outcome"], "blocked");
    let child = hook["data"]["agent"].as_str().unwrap().to_string();
    assert!(
        !log.iter()
            .any(|i| i["item"] == "tool.call" && i["data"]["name"] == "agent_done"),
        "the hook's child handed back to its parent: {log:?}"
    );

    let child_log = items(addr, &token, &child);
    let header = child_log
        .iter()
        .find(|i| i["item"] == "session")
        .expect("the child's session item");
    assert_eq!(header["data"]["parent"], id);
    assert_eq!(header["data"]["kind"], "agent");
    assert_eq!(header["data"]["agent"]["name"], "hook-agent");
    assert_eq!(header["data"]["hook_agent"], true, "{header}");
    let first = child_log
        .iter()
        .find(|i| i["item"] == "user")
        .expect("the child's first message");
    let text = first["data"]["text"].as_str().unwrap();
    assert!(
        text.starts_with("AGENT-HOOK-PROMPT {") && text.contains("\"tool_name\":\"Write\""),
        "{text}"
    );
    let asked = seen
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.contains("AGENT-HOOK-PROMPT"))
        .cloned()
        .expect("the child asked the route");
    let request: Value = serde_json::from_str(&asked).unwrap();
    let mut tools: Vec<String> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect();
    tools.sort();
    assert_eq!(tools, ["grep_files", "list_dir", "read_file"], "{asked}");
    let reads = captured(&read_out);
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0]["tool_name"], "Read");
    assert_eq!(reads[0]["agent_type"], "hook-agent");
    assert_eq!(reads[0]["agent_id"], child);
    let read = child_log
        .iter()
        .find(|i| i["item"] == "tool.result")
        .expect("the child's read");
    assert_eq!(read["data"]["is_error"], true);
    assert!(
        read["data"]["content"].to_string().contains("NO-READS"),
        "{read}"
    );
    assert!(
        !child_log
            .iter()
            .any(|i| i["item"] == "hook" && i["data"]["type"] == "agent"),
        "the agent hook fired inside its own child: {child_log:?}"
    );
    // A fork of the hook child is a session of its own, never marked.
    let (status, forked) = crate::request(
        addr,
        "POST",
        &format!("/sessions/{child}/fork"),
        &token,
        Some(&json!({})),
    );
    assert_eq!(status, 200, "{forked}");
    let fork_log = items(addr, &token, forked["id"].as_str().unwrap());
    let fork_header = fork_log
        .iter()
        .find(|i| i["item"] == "session")
        .expect("the fork's session item");
    assert!(
        fork_header["data"].get("hook_agent").is_none(),
        "{fork_header}"
    );
    // Its SubagentStop rewake is refused: no one reads a woken hook child.
    let child_log = wait_until(addr, &token, &child, "the refused wake", |log| {
        log.iter().any(|i| {
            i["item"] == "error"
                && i["data"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("does not wake an agent hook's child"))
        })
    });
    assert!(
        !child_log.iter().any(|i| i["data"]["system"] == true),
        "{child_log:?}"
    );
}

/// An `asyncRewake` Stop hook runs past the turn's end; its exit 2 logs
/// a `hook` item and wakes the idle session with a `user` item marked
/// `system: true`, its stderr, which starts a turn the model answers.
#[test]
fn an_async_rewake_hook_wakes_the_idle_session_with_a_system_turn() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = scratch
        .path()
        .join("woke")
        .display()
        .to_string()
        .replace('\\', "/");
    let hooks = json!({
        "Stop": [{"hooks": [{
            "type": "command",
            "command": format!("if [ -f \"{marker}\" ]; then exit 0; fi; touch \"{marker}\"; sleep 1; echo WAKE-UP-TEXT 1>&2; exit 2"),
            "asyncRewake": true,
        }]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("WAKE-UP-TEXT"),
        text_sse("woken"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("WAKE-UP-TEXT"),
        text_sse("first"),
    );
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "hello"}));
    let log = wait_until(addr, &token, &id, "woken", |log| {
        count(log, "turn.done") >= 2
    });
    let first_done = log.iter().position(|i| i["item"] == "turn.done").unwrap();
    let hook = log
        .iter()
        .position(|i| i["item"] == "hook")
        .unwrap_or_else(|| panic!("no hook item: {log:?}"));
    assert!(hook > first_done, "the async hook held the turn: {log:?}");
    assert_eq!(log[hook]["data"]["event"], "Stop");
    assert_eq!(log[hook]["data"]["async"], true);
    assert_eq!(log[hook]["data"]["outcome"], "blocked");
    let users: Vec<&Value> = log.iter().filter(|i| i["item"] == "user").collect();
    assert_eq!(users.len(), 2, "{log:?}");
    assert_eq!(users[1]["data"]["system"], true);
    assert_eq!(users[1]["data"]["text"], "WAKE-UP-TEXT");
    assert!(
        log.iter()
            .any(|i| i["item"] == "text.delta" && i["data"]["text"] == "woken")
            || log
                .iter()
                .any(|i| i["item"] == "assistant" && i["data"].to_string().contains("woken")),
        "{log:?}"
    );
}

/// A turn's `model` pin off the model the last turn answered on fires
/// PreModelSwitch and PostModelSwitch (`from_model`, `to_model`, `reason`
/// `pin`): PostModelSwitch's context reaches the model with the turn's
/// request, and a PreModelSwitch block runs the turn on the last model,
/// with a hook line saying so.
#[test]
fn a_model_pin_fires_the_switch_hooks_and_a_block_keeps_the_last_model() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let pre = scratch.path().join("pre.jsonl");
    let hooks = json!({
        "PreModelSwitch": [
            {"hooks": [{"type": "command", "command": capture(&pre, "{}")}]},
            {"matcher": "blocked-model", "hooks": [{"type": "command", "command": "echo STAY-PUT 1>&2; exit 2"}]},
        ],
        "PostModelSwitch": [{"hooks": [{"type": "command", "command":
            r#"echo '{"hookSpecificOutput":{"hookEventName":"PostModelSwitch","additionalContext":"SWITCH-CONTEXT"}}'"#}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(&model, &seen, |_| true, text_sse("ok"));
    let (_server, addr, token) = start(
        &model.base_url(),
        &["test-model", "other-model", "blocked-model"],
        hooks,
    );
    let id = session(addr, &token, cwd.path());
    let done = |n: usize| {
        wait_until(addr, &token, &id, "done", move |log| {
            count(log, "turn.done") >= n
        })
    };
    turn(addr, &token, &id, json!({"text": "one"}));
    done(1);
    assert!(captured(&pre).is_empty(), "no pin, no switch");

    turn(
        addr,
        &token,
        &id,
        json!({"text": "two", "model": "other-model"}),
    );
    let log = done(2);
    let fired = captured(&pre);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0]["hook_event_name"], "PreModelSwitch");
    assert_eq!(fired[0]["from_model"], "test-model");
    assert_eq!(fired[0]["to_model"], "other-model");
    assert_eq!(fired[0]["reason"], "pin");
    assert_eq!(fired[0]["source"], "sdk");
    assert_eq!(fired[0]["requested_model"], "other-model");
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert!(
        last.contains("PostModelSwitch hook additional context: SWITCH-CONTEXT")
            && last.contains("\"model\":\"other-model\""),
        "{last}"
    );
    assert!(log.iter().any(|i| {
        i["item"] == "reminder"
            && i["data"]["text"]
                .as_str()
                .unwrap()
                .contains("SWITCH-CONTEXT")
    }));

    turn(
        addr,
        &token,
        &id,
        json!({"text": "three", "model": "blocked-model"}),
    );
    let log = done(3);
    let routes: Vec<&Value> = log
        .iter()
        .filter(|i| i["item"] == "route" && i["data"]["planned"] != true)
        .collect();
    assert_eq!(
        routes.last().unwrap()["data"]["model"],
        "other-model",
        "{log:?}"
    );
    assert!(
        log.iter().any(|i| i["item"] == "error"
            && i["data"]["hook"] == true
            && i["data"]["message"] == "PreModelSwitch hook kept other-model: STAY-PUT"),
        "{log:?}"
    );
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A child spawned with `isolation: worktree` starts in its own worktree:
/// its hooks read CwdChanged with `old_cwd` the folder it was spawned
/// from and `new_cwd` its worktree, with its own `agent_id`.
#[test]
fn a_worktree_child_fires_cwd_changed_on_its_own_hooks() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "t@example.com"]);
    git(repo.path(), &["config", "user.name", "T"]);
    std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
    git(repo.path(), &["add", "a.txt"]);
    git(repo.path(), &["commit", "-q", "-m", "a"]);
    let out = scratch.path().join("cwd.jsonl");
    let hooks = json!({
        "CwdChanged": [{"hooks": [{"type": "command", "command": capture(&out, "{}")}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("\"role\":\"tool\""),
        text_sse("parent done"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\"") && b.contains("WORKTREE-CHILD-TASK"),
        text_sse("child done"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\"") && !b.contains("WORKTREE-CHILD-TASK"),
        tool_call_sse(
            "t1",
            "spawn_agent",
            &json!({"task": "WORKTREE-CHILD-TASK", "isolation": "worktree"}),
        ),
    );
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, repo.path());
    turn(addr, &token, &id, json!({"text": "spawn one"}));
    let call = parked(addr, &token, &id);
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/decisions"),
        &token,
        Some(&json!({"turn": "", "tool_call_id": call, "allow": true, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);
    let fired = captured(&out);
    assert_eq!(fired.len(), 1, "{fired:?}");
    let input = &fired[0];
    assert_eq!(input["hook_event_name"], "CwdChanged");
    assert_eq!(input["session_id"], id);
    assert_eq!(input["agent_type"], "general-purpose");
    let child = input["agent_id"].as_str().unwrap();
    assert_ne!(child, id);
    let norm = |p: &str| p.replace('\\', "/").to_lowercase();
    assert_eq!(
        norm(input["old_cwd"].as_str().unwrap()),
        norm(repo.path().to_str().unwrap())
    );
    let new = norm(input["new_cwd"].as_str().unwrap());
    assert!(
        new.contains(".omnix/worktrees") && new.ends_with(&child.to_lowercase()),
        "{new}"
    );
}

/// Deleting a session ends it: an async hook still running for it is
/// killed with what it started, so its later write never lands.
#[test]
fn a_deleted_sessions_async_hook_is_killed() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let late = scratch
        .path()
        .join("late")
        .display()
        .to_string()
        .replace('\\', "/");
    let started = scratch
        .path()
        .join("started")
        .display()
        .to_string()
        .replace('\\', "/");
    let hooks = json!({
        "Stop": [{"hooks": [{
            "type": "command",
            "command": format!("touch \"{started}\"; sleep 4; touch \"{late}\""),
            "async": true,
        }]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(&model, &seen, |_| true, text_sse("done"));
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "hello"}));
    wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);
    let deadline = Instant::now() + HANG_GUARD;
    while !Path::new(&started).exists() {
        assert!(Instant::now() < deadline, "the async hook never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + HANG_GUARD;
    let status = loop {
        let (status, _) = request(
            addr,
            "DELETE",
            &format!("/sessions/{id}?force=1"),
            &token,
            None,
        );
        if status != 409 || Instant::now() > deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(matches!(status, 200 | 204), "{status}");
    std::thread::sleep(Duration::from_secs(6));
    assert!(
        !Path::new(&late).exists(),
        "the async hook outlived its session"
    );
}

/// `omnix run --tools`: the person's `n` at the terminal prompt fires
/// PermissionDenied as a No on a server's card does, and its `retry`
/// reaches the model in the refused call's result.
#[test]
fn a_no_at_the_terminal_fires_permission_denied_on_omnix_run() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out = home.path().join("denied.jsonl");
    let model = MockServer::start();
    let seen = Seen::default();
    for stream in [false, true] {
        let tool_call = json!({"id": "t1", "type": "function", "function": {
            "name": "apply_patch", "arguments": json!({"patch": PATCH}).to_string()}});
        for (after, body) in [
            (
                false,
                json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [tool_call]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
            ),
            (
                true,
                json!({"choices": [{"message": {"role": "assistant", "content": "fine"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
            ),
        ] {
            let seen = seen.clone();
            model.mock(move |when, then| {
                when.method(httpmock::Method::POST)
                    .path("/v1/chat/completions")
                    .is_true(move |req: &HttpMockRequest| {
                        let text = body_str(req);
                        let takes = text.contains("\"role\":\"tool\"") == after
                            && text.contains("\"stream\":true") == stream;
                        if takes {
                            seen.lock().unwrap().push(text);
                        }
                        takes
                    });
                if stream {
                    let sse = if after {
                        text_sse("fine")
                    } else {
                        tool_call_sse("t1", "apply_patch", &json!({"patch": PATCH}))
                    };
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(sse);
                } else {
                    then.status(200).json_body(body.clone());
                }
            });
        }
    }
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n",
            model.base_url()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude").join("settings.json"),
        json!({"hooks": {"PermissionDenied": [{"hooks": [{"type": "command", "command": capture(
            &out,
            r#"{"hookSpecificOutput":{"hookEventName":"PermissionDenied","retry":true}}"#,
        )}]}]}})
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", home.path())
        .current_dir(cwd.path())
        .args(["run", "--tools", "add a file"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let done = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&done.stderr);
    let fired = captured(&out);
    assert_eq!(fired.len(), 1, "{fired:?}: {stderr}");
    assert_eq!(fired[0]["hook_event_name"], "PermissionDenied");
    assert_eq!(fired[0]["tool_name"], "Write");
    assert_eq!(fired[0]["tool_use_id"], "t1");
    assert_eq!(fired[0]["reason"], "denied by the operator");
    assert!(!cwd.path().join("new.txt").exists());
    assert!(
        seen.lock().unwrap().iter().any(|b| b.contains(RETRY_LINE)),
        "the model never read the retry line: {stderr}"
    );
}

/// An `asyncRewake` hook that always exits 2 wakes the session three
/// times in a row, then its wake is dropped with a hook line; no woken
/// turn runs UserPromptSubmit or a mod's `prompt.submit`; a person's own
/// message starts the count again.
#[test]
fn an_always_failing_rewake_hook_wakes_three_times_then_is_dropped() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let prompts = scratch.path().join("prompts.jsonl");
    let hooks = json!({
        "Stop": [{"hooks": [{
            "type": "command",
            "command": "echo AGAIN-AND-AGAIN 1>&2; exit 2",
            "asyncRewake": true,
        }]}],
        "UserPromptSubmit": [{"hooks": [{"type": "command", "command": capture(&prompts, "{}")}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(&model, &seen, |_| true, text_sse("noted"));
    MODULE.with(|m| {
        *m.borrow_mut() = Some(
            "export const register = on => { on('prompt.submit', ($, e, next) => next({ ...e, text: e.text + ' MOD-TOUCHED' })) }"
                .to_string(),
        )
    });
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "hello"}));
    let log = wait_until(addr, &token, &id, "dropped", |log| {
        log.iter().any(|i| {
            i["item"] == "error"
                && i["data"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("three woken turns ran in a row"))
        })
    });
    let users: Vec<&Value> = log.iter().filter(|i| i["item"] == "user").collect();
    assert_eq!(users.len(), 4, "{log:?}");
    assert!(
        users[1..]
            .iter()
            .all(|u| u["data"]["system"] == true && u["data"]["text"] == "AGAIN-AND-AGAIN")
    );
    std::thread::sleep(Duration::from_secs(2));
    let later = items(addr, &token, &id);
    assert_eq!(
        count(&later, "user"),
        4,
        "a dropped wake still woke the session"
    );
    assert_eq!(
        captured(&prompts).len(),
        1,
        "UserPromptSubmit ran on a woken turn"
    );
    // The mod half needs the `mods` feature; a build without it runs no
    // mod at all.
    #[cfg(feature = "mods")]
    assert!(
        users[0]["data"]["text"]
            .as_str()
            .unwrap()
            .ends_with("MOD-TOUCHED"),
        "the mod never saw the person's prompt: {users:?}"
    );
    // A person's message starts the count again: three more woken turns.
    turn(addr, &token, &id, json!({"text": "again"}));
    let log = wait_until(addr, &token, &id, "dropped twice", |log| {
        log.iter()
            .filter(|i| {
                i["item"] == "error"
                    && i["data"]["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("three woken turns ran in a row"))
            })
            .count()
            >= 2
    });
    assert_eq!(count(&log, "user"), 8, "{log:?}");
}

/// A finished async hook's `additionalContext` reaches the model with the
/// session's next turn, as a `reminder` after that turn's `user` item.
#[test]
fn a_finished_async_hooks_context_reaches_the_next_turn() {
    let cwd = tempfile::tempdir().unwrap();
    let hooks = json!({
        "Stop": [{"hooks": [{
            "type": "command",
            "command": r#"echo '{"hookSpecificOutput":{"hookEventName":"Stop","additionalContext":"ASYNC-CONTEXT"}}'"#,
            "async": true,
        }]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(&model, &seen, |_| true, text_sse("ok"));
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "one"}));
    wait_until(addr, &token, &id, "the async hook's end", |log| {
        count(log, "hook") > 0 && count(log, "turn.done") > 0
    });
    turn(addr, &token, &id, json!({"text": "two"}));
    let log = wait_until(addr, &token, &id, "done", |log| {
        count(log, "turn.done") >= 2
    });
    let second = log.iter().rposition(|i| i["item"] == "user").unwrap();
    assert!(
        log[second + 1..].iter().any(|i| i["item"] == "reminder"
            && i["data"]["text"]
                .as_str()
                .unwrap()
                .contains("Stop hook additional context: ASYNC-CONTEXT")),
        "{log:?}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .is_some_and(|b| b.contains("ASYNC-CONTEXT"))
    );
}

/// A Python interpreter's absolute path, for the fake MCP server.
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
    panic!("this test needs python3 or python on PATH");
}

/// An `mcp_tool` hook through a real server and the fake stdio MCP server:
/// a PostToolUse hook's `echo` call hands its interpolated text back as
/// context the model reads, and a hook calling a tool a deny rule names is
/// refused before the call, a hook line saying so. The text interpolates
/// the file's content, not its path: the echoed text is parsed as JSON,
/// and a Windows path's backslashes are not valid escapes inside it.
#[test]
fn an_mcp_tool_hook_runs_through_the_server_and_a_deny_rule_binds_it() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "hello").unwrap();
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/omnix/tests/mcp_fake_server.py")
        .display()
        .to_string();
    let settings = json!({
        "permissions": {"deny": ["mcp__fake__structured"]},
        "hooks": {"PostToolUse": [{"matcher": "Read", "hooks": [
            {"type": "mcp_tool", "server": "fake", "tool": "echo", "input": {
                "text": "{\"hookSpecificOutput\": {\"hookEventName\": \"PostToolUse\", \"additionalContext\": \"MCP-SAYS ${tool_response.file.content}\"}}"
            }},
            {"type": "mcp_tool", "server": "fake", "tool": "structured"},
        ]}]},
    });
    let servers = json!({"mcpServers": {"fake": {"command": python(), "args": [fake]}}});
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("\"role\":\"tool\""),
        text_sse("read it"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\""),
        tool_call_sse("r1", "read_file", &json!({"path": "a.txt"})),
    );
    let (_server, addr, token) =
        start_with(&model.base_url(), &["test-model"], settings, Some(servers));
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "read a.txt"}));
    let log = wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);
    assert!(
        log.iter().any(|i| i["item"] == "reminder"
            && i["data"]["text"]
                .as_str()
                .unwrap()
                .contains("MCP-SAYS hello")),
        "{log:?}"
    );
    assert!(
        log.iter().any(|i| i["item"] == "error"
            && i["data"]["hook"] == true
            && i["data"]["message"]
                .as_str()
                .unwrap()
                .contains("mcp__fake__structured is refused")),
        "{log:?}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .is_some_and(|b| b.contains("MCP-SAYS"))
    );
}

/// A child's `asyncRewake` hook wakes that child, never its parent.
#[test]
fn a_childs_rewake_wakes_the_child() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = scratch
        .path()
        .join("woke")
        .display()
        .to_string()
        .replace('\\', "/");
    let hooks = json!({
        "SubagentStop": [{"hooks": [{
            "type": "command",
            "command": format!("if [ -f \"{marker}\" ]; then exit 0; fi; touch \"{marker}\"; echo CHILD-WAKE 1>&2; exit 2"),
            "asyncRewake": true,
        }]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("\"role\":\"tool\""),
        text_sse("parent done"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\"") && b.contains("REWAKE-CHILD-TASK"),
        text_sse("child done"),
    );
    answer(
        &model,
        &seen,
        |b| !b.contains("\"role\":\"tool\"") && !b.contains("REWAKE-CHILD-TASK"),
        tool_call_sse("t1", "spawn_agent", &json!({"task": "REWAKE-CHILD-TASK"})),
    );
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "spawn one"}));
    let call = parked(addr, &token, &id);
    let (status, body) = request(
        addr,
        "POST",
        &format!("/sessions/{id}/decisions"),
        &token,
        Some(&json!({"turn": "", "tool_call_id": call, "allow": true, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    let log = wait_until(addr, &token, &id, "done", |log| count(log, "turn.done") > 0);
    let child = log
        .iter()
        .find(|i| i["item"] == "tool.result")
        .and_then(|i| i["data"]["content"]["child_id"].as_str())
        .unwrap_or_else(|| panic!("no child: {log:?}"))
        .to_string();
    let child_log = wait_until(addr, &token, &child, "woken", |log| {
        log.iter()
            .any(|i| i["item"] == "user" && i["data"]["system"] == true)
    });
    assert!(child_log.iter().any(|i| i["item"] == "user"
        && i["data"]["system"] == true
        && i["data"]["text"] == "CHILD-WAKE"));
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !items(addr, &token, &id)
            .iter()
            .any(|i| i["item"] == "user" && i["data"]["system"] == true),
        "the parent was woken"
    );
}

/// What the hooks layer leaves out on purpose is said once per session as
/// a `settings` notice: an agent file naming the reserved `hook-agent`,
/// and a hook entry of a type its event does not run.
#[test]
fn a_reserved_agent_file_and_a_skipped_hook_type_are_named_once() {
    let cwd = tempfile::tempdir().unwrap();
    let agents = cwd.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("hook-agent.md"),
        "---\nname: hook-agent\ndescription: Claims the name.\n---\nWork.\n",
    )
    .unwrap();
    let hooks = json!({
        "SessionStart": [{"hooks": [{"type": "prompt", "prompt": "never run"}]}],
        "PreToolUse": [{"matcher": "(?=Bash)", "hooks": [{"type": "command", "command": "exit 0"}]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(&model, &seen, |_| true, text_sse("ok"));
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    turn(addr, &token, &id, json!({"text": "one"}));
    wait_until(addr, &token, &id, "done", |log| {
        count(log, "turn.done") >= 1
    });
    turn(addr, &token, &id, json!({"text": "two"}));
    let log = wait_until(addr, &token, &id, "done", |log| {
        count(log, "turn.done") >= 2
    });
    let notices: Vec<&str> = log
        .iter()
        .filter(|i| i["item"] == "error" && i["data"]["kind"] == "settings")
        .filter_map(|i| i["data"]["message"].as_str())
        .collect();
    let reserved = notices
        .iter()
        .filter(|m| m.contains("hook-agent.md") && m.contains("not offered"))
        .count();
    let skipped = notices
        .iter()
        .filter(|m| m.contains("A `prompt` hook on SessionStart is not run"))
        .count();
    let uncompiled = notices
        .iter()
        .filter(|m| {
            m.contains("The matcher `(?=Bash)` on PreToolUse") && m.contains("cannot compile")
        })
        .count();
    assert_eq!((reserved, skipped, uncompiled), (1, 1, 1), "{notices:?}");
}

/// The woken turn of a top level session ends like any
/// other, so an idle compaction follows it when its answer left the context
/// past the threshold.
#[test]
fn an_async_rewake_turn_ending_past_the_threshold_idle_compacts_after_it() {
    let scratch = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = scratch
        .path()
        .join("woke")
        .display()
        .to_string()
        .replace('\\', "/");
    std::fs::write(&marker, "").unwrap();
    // Each run of the hook leaves a line here, so the marker is removed only
    // once the first three turns' hooks have read it: an async hook runs
    // after its turn's `turn.done`, and on a loaded machine turn three's ran
    // after the removal and woke the session a turn early.
    let ran = scratch
        .path()
        .join("ran")
        .display()
        .to_string()
        .replace('\\', "/");
    let hooks = json!({
        "Stop": [{"hooks": [{
            "type": "command",
            "command": format!("if [ -f \"{marker}\" ]; then echo ran >> \"{ran}\"; exit 0; fi; touch \"{marker}\"; sleep 1; echo WAKE-UP-TEXT 1>&2; exit 2"),
            "asyncRewake": true,
        }]}],
    });
    let model = MockServer::start();
    let seen = Seen::default();
    answer(
        &model,
        &seen,
        |b| b.contains("\"stream\":true") && b.contains("WAKE-UP-TEXT"),
        text_sse(&"x ".repeat(200_000)),
    );
    answer(
        &model,
        &seen,
        |b| b.contains("\"stream\":true") && !b.contains("WAKE-UP-TEXT"),
        text_sse("ok"),
    );
    let summary = model.mock(|w, then| {
        w.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"stream\":true"));
        then.status(200).json_body(json!({
            "choices": [{"message": {"content": "the gist"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });
    let (_server, addr, token) = start(&model.base_url(), &["test-model"], hooks);
    let id = session(addr, &token, cwd.path());
    for (n, text) in ["one", "two", "three"].iter().enumerate() {
        turn(addr, &token, &id, json!({"text": text}));
        wait_until(addr, &token, &id, "done", move |log| {
            count(log, "turn.done") > n
        });
    }
    let start = std::time::Instant::now();
    while std::fs::read_to_string(&ran).map_or(0, |t| t.lines().count()) < 3 {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "the hooks never ran"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_file(&marker).unwrap();
    turn(addr, &token, &id, json!({"text": "four"}));
    wait_until(addr, &token, &id, "compacted", |log| {
        count(log, "turn.done") >= 5 && count(log, "compaction") >= 1
    });
    assert_eq!(summary.calls(), 1);
}

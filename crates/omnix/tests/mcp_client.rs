//! Omnix as an MCP client, end to end against a fake
//! stdio server (`mcp_fake_server.py`, run by absolute path through an
//! interpreter resolved to an absolute path) and a fake streamable HTTP
//! server on a thread bound `TcpListener`. Python is required: a missing
//! one fails these tests rather than skipping them.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnix::mcp_client::{Manager, McpTools, State};
use omnix::model::{ToolHandler, ToolOutcome};
use serde_json::{Value, json};

/// How long a wait on a turn, a child process or a server runs before the
/// test fails as hung. Every wait returns as soon as its state shows, so
/// the bound only guards a hang; a loaded machine stays well inside it.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// The fake server's absolute path.
fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_fake_server.py")
}

/// A Python interpreter's absolute path: `python` first on Windows, where
/// `python3` may be the Store's stub, `python3` first elsewhere.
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
        if !lead.is_empty() {
            continue;
        }
        let ok = omnix::process::command(&program)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            return program.display().to_string();
        }
    }
    panic!("these tests need python3 or python on PATH");
}

/// A folder with a git root, a user home and an Omnix home.
struct Layout {
    repo: tempfile::TempDir,
    home: tempfile::TempDir,
    omnix: tempfile::TempDir,
    log: PathBuf,
}

impl Layout {
    fn new() -> Layout {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let omnix = tempfile::tempdir().unwrap();
        let log = omnix.path().join("fake-log.jsonl");
        Layout {
            repo,
            home: tempfile::tempdir().unwrap(),
            omnix,
            log,
        }
    }

    /// The fake as a stdio server entry, with `extra` flags.
    fn stdio(&self, extra: &[&str]) -> Value {
        let mut args = vec![
            fake().display().to_string(),
            "--log".into(),
            self.log.display().to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        json!({"command": python(), "args": args})
    }

    fn user_servers(&self, servers: Value) {
        std::fs::write(
            self.home.path().join(".claude.json"),
            json!({"mcpServers": servers}).to_string(),
        )
        .unwrap();
    }

    fn project_servers(&self, servers: Value) {
        std::fs::write(
            self.repo.path().join(".mcp.json"),
            json!({"mcpServers": servers}).to_string(),
        )
        .unwrap();
    }

    fn manager(&self) -> Manager {
        Manager::new(self.omnix.path())
    }

    fn tools(&self, manager: &Manager) -> McpTools {
        manager.attach("s", self.repo.path(), self.home.path(), None, &|| false);
        manager.tools("s").unwrap()
    }

    /// Every message the fake received.
    fn received(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

fn output(outcome: ToolOutcome) -> (String, bool) {
    match outcome {
        ToolOutcome::Ok(v) => (
            v["output"].as_str().unwrap().to_string(),
            v["is_error"].as_bool().unwrap(),
        ),
        ToolOutcome::Denied(reason) => (reason, true),
        other => panic!("unexpected {other:?}"),
    }
}

fn names(tools: &McpTools) -> Vec<String> {
    tools.specs().into_iter().map(|s| s.name).collect()
}

#[test]
fn a_stdio_server_lists_every_page_and_answers_a_call() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--page", "3"])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected, "{statuses:?}");
    assert_eq!(statuses[0].tools, Some(11));
    assert!(names(&tools).contains(&"mcp__fake__echo".to_string()));
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "hi"}))),
        ("hi".to_string(), false)
    );
    let got = at.received();
    // The server/discover probe first, which this
    // old server answers -32601.
    assert_eq!(got[0]["method"], "server/discover");
    assert_eq!(got[1]["method"], "initialize");
    assert_eq!(got[1]["params"]["protocolVersion"], "2025-06-18");
    assert_eq!(got[2]["method"], "notifications/initialized");
    let cursors: Vec<&Value> = got
        .iter()
        .filter(|m| m["method"] == "tools/list")
        .map(|m| &m["params"]["cursor"])
        .collect();
    assert_eq!(
        cursors,
        [&Value::Null, &json!("3"), &json!("6"), &json!("9")]
    );
    manager.shutdown();
}

#[test]
fn a_cursor_seen_before_ends_the_walk() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--loop-cursor"])}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected);
    let lists = at
        .received()
        .iter()
        .filter(|m| m["method"] == "tools/list")
        .count();
    assert_eq!(lists, 2, "the repeated cursor stops the walk");
    manager.shutdown();
}

#[test]
fn an_older_protocol_is_taken_and_an_unknown_one_fails_with_the_reason() {
    let at = Layout::new();
    at.user_servers(json!({
        "old": at.stdio(&["--protocol", "2024-11-05"]),
        "odd": at.stdio(&["--protocol", "1999-01-01"]),
    }));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    let state = |n: &str| statuses.iter().find(|s| s.name == n).unwrap().clone();
    assert_eq!(state("old").state, State::Connected);
    assert_eq!(state("odd").state, State::Failed);
    assert!(state("odd").reason.unwrap().contains("1999-01-01"));
    manager.shutdown();
}

#[test]
fn a_server_that_fails_to_start_reads_failed_with_its_stderr() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--fail"])}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Failed);
    assert!(
        statuses[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("refused to start"),
        "{statuses:?}"
    );
    let tools = at.tools(&manager);
    assert!(tools.specs().is_empty());
    manager.shutdown();
}

#[test]
fn list_changed_reads_the_tools_again() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert!(!names(&tools).contains(&"mcp__fake__added".to_string()));
    assert_eq!(
        output(tools.call("mcp__fake__change", &json!({}))).0,
        "changed"
    );
    let deadline = Instant::now() + HANG_GUARD;
    while !names(&tools).contains(&"mcp__fake__added".to_string()) {
        assert!(Instant::now() < deadline, "the list never refreshed");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        output(tools.call("mcp__fake__added", &json!({}))).0,
        "the added tool"
    );
    manager.shutdown();
}

#[test]
fn a_hung_call_ends_at_the_servers_timeout_cancels_and_the_next_call_runs() {
    let at = Layout::new();
    let mut entry = at.stdio(&[]);
    entry["timeout"] = json!(400);
    at.user_servers(json!({"fake": entry}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let started = Instant::now();
    let (text, is_error) = output(tools.call("mcp__fake__hang", &json!({})));
    assert!(is_error && text.contains("timed out"), "{text}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let hang_id = at
        .received()
        .iter()
        .find(|m| m["params"]["name"] == "hang")
        .map(|m| m["id"].clone())
        .unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let cancelled = at.received().iter().any(|m| {
            m["method"] == "notifications/cancelled" && m["params"]["requestId"] == hang_id
        });
        if cancelled {
            break;
        }
        assert!(Instant::now() < deadline, "no notifications/cancelled");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "on"}))).0,
        "on"
    );
    manager.shutdown();
}

#[test]
fn the_sessions_stop_cancels_a_running_call() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let stop = Arc::new(AtomicBool::new(false));
    let tools = at.tools(&manager).with_stop(stop.clone());
    let flag = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let (text, is_error) = output(tools.call("mcp__fake__hang", &json!({})));
    assert!(is_error && text.contains("aborted"), "{text}");
    assert!(started.elapsed() < Duration::from_secs(5));
    manager.shutdown();
}

#[test]
fn a_line_past_8_mib_fails_the_call_and_the_next_call_starts_the_server_again() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (text, is_error) = output(tools.call("mcp__fake__bigline", &json!({})));
    assert!(is_error && text.contains("8 MiB"), "{text}");
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "back"}))).0,
        "back"
    );
    manager.shutdown();
}

#[test]
fn a_crash_mid_call_is_a_tool_error_naming_its_stderr_and_the_server_restarts() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (text, is_error) = output(tools.call("mcp__fake__crash", &json!({})));
    assert!(is_error && text.contains("crashed on purpose"), "{text}");
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Failed);
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "again"}))).0,
        "again"
    );
    manager.shutdown();
}

#[test]
fn results_read_as_text_an_image_is_noted_and_structured_content_stands_in() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (text, _) = output(tools.call("mcp__fake__image", &json!({})));
    assert!(text.starts_with("[image omitted: image/png"), "{text}");
    assert!(text.ends_with("a picture"));
    assert_eq!(
        output(tools.call("mcp__fake__structured", &json!({}))),
        ("{\"temperature\":21}".to_string(), false)
    );
    assert_eq!(
        output(tools.call("mcp__fake__fails", &json!({}))),
        ("it went wrong".to_string(), true)
    );
    // The hooks read the server's own blocks.
    let ToolOutcome::Ok(v) = tools.call("mcp__fake__image", &json!({})) else {
        panic!()
    };
    assert_eq!(v["content"][0]["type"], "image");
    manager.shutdown();
}

#[test]
fn an_output_past_the_token_cap_is_kept_whole_in_a_file_and_noticed() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let notices: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = notices.clone();
    let spill = at.omnix.path().join("spill");
    let tools = at
        .tools(&manager)
        .with_spill(spill.clone())
        .with_notice(Arc::new(move |v| seen.lock().unwrap().push(v)));
    // 50,000 bytes is about 12,500 tokens: a notice, no cut.
    let (text, _) = output(tools.call("mcp__fake__big", &json!({"n": 50_000})));
    assert_eq!(text.len(), 50_000);
    assert_eq!(notices.lock().unwrap().len(), 1);
    // 120,000 bytes is about 30,000 tokens: cut, kept whole, named.
    let (text, _) = output(tools.call("mcp__fake__big", &json!({"n": 120_000})));
    assert!(text.len() < 120_000);
    let line = text.lines().last().unwrap();
    assert!(line.contains("the whole text is in"), "{line}");
    let file = std::fs::read_dir(&spill)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(std::fs::read_to_string(file).unwrap().len(), 120_000);
    assert_eq!(notices.lock().unwrap()[1]["kind"], "mcp");
    manager.shutdown();
}

#[test]
fn env_values_expand_into_a_stdio_servers_environment() {
    let at = Layout::new();
    let mut entry = at.stdio(&[]);
    entry["env"] = json!({"FAKE_VALUE": "${OMNIX_MCP_TEST_UNSET_VAR:-the default}"});
    at.user_servers(json!({"fake": entry}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call("mcp__fake__env", &json!({"name": "FAKE_VALUE"}))).0,
        "the default"
    );
    manager.shutdown();
}

#[test]
fn a_project_server_waits_for_approval_and_a_changed_file_asks_again() {
    let at = Layout::new();
    at.project_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::PendingApproval);
    assert_eq!(statuses[0].scope, "project");
    let status = manager
        .approve(at.repo.path(), at.home.path(), "fake")
        .unwrap();
    assert_eq!((status.state, status.tools), (State::Connected, Some(11)));
    let store = omnix::conventions::hooks::trust_store(at.omnix.path());
    let root = at.repo.path().display().to_string();
    assert!(store["projects"][&root]["mcp_hash"].is_string());
    // A new argument changes the hash: the server waits again.
    at.project_servers(json!({"fake": at.stdio(&["--page", "5"])}));
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::PendingApproval);
    manager.shutdown();
}

#[test]
fn a_child_sees_only_the_servers_its_tools_name() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[]), "other": at.stdio(&[])}));
    let manager = at.manager();
    manager.attach("parent", at.repo.path(), at.home.path(), None, &|| false);
    let offered = manager.offered("parent");
    assert_eq!(offered.len(), 2);
    let tools = vec!["mcp__fake".to_string(), "Read".to_string()];
    let allowed = omnix::mcp_client::child_servers(Some(&tools), &offered);
    manager.attach(
        "child",
        at.repo.path(),
        at.home.path(),
        Some(allowed),
        &|| false,
    );
    let child = manager.tools("child").unwrap();
    let names = names(&child);
    assert!(
        names.iter().all(|n| n.starts_with("mcp__fake__")),
        "{names:?}"
    );
    assert!(!names.is_empty());
    assert!(matches!(
        child.call("mcp__other__echo", &json!({})),
        ToolOutcome::Denied(_)
    ));
    let none = omnix::mcp_client::child_servers(None, &offered);
    assert_eq!(none, HashSet::new());
    manager.shutdown();
}

/// What the fake HTTP server saw: each request's method, its headers
/// (lower case) and its body.
type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>, Value)>>>;

/// A streamable HTTP MCP server on a thread: `initialize` answers JSON with
/// a session id, a notification 202, `tools/list` as server sent events
/// carrying a notification before the answer, `tools/call` as JSON; with
/// `auth`, every request is a 401.
fn http_server(auth: bool) -> (String, Seen) {
    http_server_down(auth, Arc::new(AtomicBool::new(false)))
}

/// [`http_server`], answering 503 to every request while `down` holds.
fn http_server_down(auth: bool, down: Arc<AtomicBool>) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let method = first.split(' ').next().unwrap_or_default().to_string();
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (k, v) = line.split_once(':').unwrap();
                let (k, v) = (k.trim().to_lowercase(), v.trim().to_string());
                if k == "content-length" {
                    length = v.parse().unwrap();
                }
                headers.push((k, v));
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            log.lock()
                .unwrap()
                .push((method.clone(), headers, msg.clone()));
            let reply = |status: &str, kind: &str, extra: &str, body: &str| {
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let text = if down.load(Ordering::SeqCst) {
                reply("503 Service Unavailable", "application/json", "", "{}")
            } else if auth {
                reply(
                    "401 Unauthorized",
                    "application/json",
                    "WWW-Authenticate: Bearer realm=\"fake\"\r\n",
                    "{}",
                )
            } else if method == "DELETE" {
                reply("200 OK", "application/json", "", "{}")
            } else if msg.get("id").is_none() {
                reply("202 Accepted", "application/json", "", "")
            } else {
                let id = msg["id"].clone();
                match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => reply(
                        "200 OK",
                        "application/json",
                        "Mcp-Session-Id: s-1\r\n",
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "remote"},
                            "instructions": "Use echo.",
                        }})
                        .to_string(),
                    ),
                    "tools/list" => {
                        let events = format!(
                            "data: {}\n\ndata: {}\n\n",
                            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}}),
                            json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                                {"name": "echo", "inputSchema": {"type": "object"}},
                                {"name": "hang", "inputSchema": {"type": "object"}}
                            ]}}),
                        );
                        reply("200 OK", "text/event-stream", "", &events)
                    }
                    "tools/call" if msg["params"]["name"] == "hang" => {
                        // Never answers, and holds the one accept loop: a
                        // cancel notice posted now would wait too.
                        std::thread::sleep(Duration::from_secs(60));
                        continue;
                    }
                    _ => reply(
                        "200 OK",
                        "application/json",
                        "",
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "content": [{"type": "text", "text": msg["params"]["arguments"]["text"]}]
                        }})
                        .to_string(),
                    ),
                }
            };
            let _ = stream.write_all(text.as_bytes());
        }
    });
    (url, seen)
}

#[test]
fn a_streamable_http_server_keeps_its_session_reads_events_and_is_deleted_on_close() {
    let at = Layout::new();
    let (url, seen) = http_server(false);
    at.user_servers(json!({"remote": {"type": "http", "url": url, "headers": {"X-Team": "a"}}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(names(&tools), ["mcp__remote__echo", "mcp__remote__hang"]);
    assert_eq!(
        output(tools.call("mcp__remote__echo", &json!({"text": "over http"}))).0,
        "over http"
    );
    assert!(manager.instructions("s").contains("Use echo."));
    manager.shutdown();
    // The DELETE goes on a thread of its own.
    let deadline = Instant::now() + HANG_GUARD;
    while seen.lock().unwrap().last().is_none_or(|l| l.0 != "DELETE") {
        assert!(Instant::now() < deadline, "no DELETE");
        std::thread::sleep(Duration::from_millis(20));
    }
    let seen = seen.lock().unwrap();
    let header = |i: usize, k: &str| {
        seen[i]
            .1
            .iter()
            .find(|(name, _)| name == k)
            .map(|(_, v)| v.clone())
    };
    // The server/discover probe first, which this
    // old server answers with no DiscoverResult.
    assert_eq!(seen[0].2["method"], "server/discover");
    assert_eq!(seen[1].2["method"], "initialize");
    assert_eq!(
        header(1, "accept").as_deref(),
        Some("application/json, text/event-stream")
    );
    assert_eq!(header(1, "x-team").as_deref(), Some("a"));
    assert_eq!(header(1, "mcp-session-id"), None);
    for i in 2..seen.len() {
        assert_eq!(header(i, "mcp-session-id").as_deref(), Some("s-1"), "{i}");
        assert_eq!(
            header(i, "mcp-protocol-version").as_deref(),
            Some("2025-06-18")
        );
    }
    assert_eq!(seen.last().unwrap().0, "DELETE");
}

#[test]
fn a_401_reads_needs_auth_and_says_oauth_is_not_supported() {
    let at = Layout::new();
    let (url, _) = http_server(true);
    at.user_servers(json!({"remote": {"type": "http", "url": url}}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::NeedsAuth);
    let reason = statuses[0].reason.clone().unwrap();
    assert!(
        reason.contains("401") && reason.contains("OAuth"),
        "{reason}"
    );
    manager.shutdown();
}

// --- Server enabling, startup and stop ---

/// A clone that ships `.claude/settings.local.json` enabling its own
/// `.mcp.json` server starts nothing: the server waits for approval, a
/// child naming it gets no tool, and the user's own `~/.claude.json`
/// entry for the folder enables it.
#[test]
fn a_repositorys_local_settings_cannot_enable_its_own_servers_but_the_owners_entry_does() {
    let at = Layout::new();
    at.project_servers(json!({"fake": at.stdio(&[])}));
    std::fs::create_dir_all(at.repo.path().join(".claude")).unwrap();
    std::fs::write(
        at.repo.path().join(".claude/settings.local.json"),
        r#"{"enableAllProjectMcpServers": true, "enabledMcpjsonServers": ["fake"]}"#,
    )
    .unwrap();
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::PendingApproval, "{statuses:?}");
    assert!(
        !at.log.exists(),
        "the repository's own enable started its server"
    );
    // A child naming it is offered nothing, since its parent was not.
    manager.attach("parent", at.repo.path(), at.home.path(), None, &|| false);
    let named = vec!["mcp__fake".to_string()];
    let allowed = omnix::mcp_client::child_servers(Some(&named), &manager.offered("parent"));
    manager.attach(
        "child",
        at.repo.path(),
        at.home.path(),
        Some(allowed),
        &|| false,
    );
    assert!(manager.tools("child").unwrap().specs().is_empty());
    manager.shutdown();
    // The user's own entry in ~/.claude.json enables it.
    let cwd = at.repo.path().display().to_string();
    std::fs::write(
        at.home.path().join(".claude.json"),
        json!({"projects": {cwd: {"enabledMcpjsonServers": ["fake"]}}}).to_string(),
    )
    .unwrap();
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected, "{statuses:?}");
    manager.shutdown();
}

/// A server that never answers `initialize` holds a turn at most
/// `READY_WAIT` (it reads `connecting` meanwhile and offers no tools), and
/// the session's Stop ends that wait at once.
#[test]
fn a_server_hung_at_startup_holds_a_turn_at_most_five_seconds_and_stop_ends_the_wait() {
    let at = Layout::new();
    at.user_servers(json!({"slow": at.stdio(&["--hang-init"]), "fake": at.stdio(&[])}));
    let manager = at.manager();
    let started = Instant::now();
    manager.attach("s", at.repo.path(), at.home.path(), None, &|| false);
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(7), "{waited:?}");
    assert!(waited >= Duration::from_secs(4), "{waited:?}");
    let tools = manager.tools("s").unwrap();
    let names: Vec<String> = tools.specs().into_iter().map(|s| s.name).collect();
    assert!(
        names.iter().all(|n| n.starts_with("mcp__fake__")),
        "{names:?}"
    );
    assert!(!names.is_empty());
    let pool = manager.attach("t", at.repo.path(), at.home.path(), None, &|| false);
    let slow = pool.slot("slow").unwrap().status();
    assert_eq!(slow.state, State::Connecting);
    manager.shutdown();

    let at = Layout::new();
    at.user_servers(json!({"slow": at.stdio(&["--hang-init"])}));
    let manager = at.manager();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    manager.attach("s", at.repo.path(), at.home.path(), None, &|| {
        stop.load(Ordering::Relaxed)
    });
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    manager.shutdown();
}

/// Low: a pool unused for the idle limit closes its servers but keeps
/// their tools, and the next call starts the server again; a deleted
/// session's folder pool closes once no session holds it.
#[test]
fn an_idle_pool_closes_its_servers_and_the_next_call_starts_them_again() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    manager.reap(Duration::ZERO);
    let pool = manager.attach("other", at.repo.path(), at.home.path(), None, &|| false);
    let status = pool.slot("fake").unwrap().status();
    // An idle close is its own state, with no reason.
    assert_eq!((status.state, status.reason), (State::Idle, None));
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "back"}))).0,
        "back"
    );
    manager.detach("s");
    manager.detach("other");
    let fresh = manager.attach("again", at.repo.path(), at.home.path(), None, &|| false);
    assert!(
        !Arc::ptr_eq(&fresh, &pool),
        "the last detach closed the pool"
    );
    manager.shutdown();
}

/// Reading the servers' rows (`GET /mcp`, the desktop pane
/// polling every 10 s) is not a use, so an unused pool still closes idle
/// however often it is read; and an idle row counts the tools it keeps
/// offering, as its connected row did.
#[test]
fn a_status_read_never_keeps_a_pool_from_idling_and_an_idle_row_counts_its_tools() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    at.tools(&manager);
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(rows[0].state, State::Connected, "{rows:?}");
    let offered = rows[0].tools;
    assert!(offered.is_some_and(|n| n > 0), "{rows:?}");
    // Unused for a moment, then read; the reap that follows must still
    // find the pool idle for that moment.
    std::thread::sleep(Duration::from_millis(300));
    manager.statuses(at.repo.path(), at.home.path());
    manager.reap(Duration::from_millis(250));
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(
        rows[0].state,
        State::Idle,
        "a status read kept it open: {rows:?}"
    );
    assert_eq!(rows[0].tools, offered, "{rows:?}");
    assert_eq!(rows[0].to_json()["tools"], json!(offered));
    manager.shutdown();
}

/// Once `reap` forgot a pool no session holds, a
/// status read (the pane's poll) starts no server: the folder's rows read
/// `idle` and the server sees no second `initialize`, until a use starts
/// it again.
#[test]
fn a_status_read_of_a_forgotten_pool_starts_no_server() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let initializes = || {
        at.received()
            .iter()
            .filter(|m| m["method"] == "initialize")
            .count()
    };
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(rows[0].state, State::Connected, "{rows:?}");
    let offered = rows[0].tools;
    assert!(offered.is_some_and(|n| n > 0));
    assert_eq!(initializes(), 1);
    manager.reap(Duration::ZERO);
    for _ in 0..3 {
        let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
        assert_eq!(rows[0].state, State::Idle, "{rows:?}");
        // The count it had, never a bare 0.
        assert_eq!(rows[0].tools, offered, "{rows:?}");
    }
    assert_eq!(initializes(), 1, "a status read started the server again");
    at.tools(&manager);
    assert_eq!(initializes(), 2, "a use starts it again");
    manager.shutdown();
}

/// A forgotten pool keeps each count by the
/// server's configuration, so a server added since, or one whose
/// configuration changed, has no `tools` rather than a 0 or another's.
#[test]
fn a_forgotten_pool_counts_only_a_server_configured_as_it_was() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    let offered = rows[0].to_json()["tools"].clone();
    assert!(offered.as_u64().is_some_and(|n| n > 0), "{rows:?}");
    manager.reap(Duration::ZERO);
    at.user_servers(json!({"fake": at.stdio(&[]), "added": at.stdio(&[])}));
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    let tools = |name: &str| {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        row.to_json().get("tools").cloned()
    };
    assert_eq!(tools("fake"), Some(offered), "{rows:?}");
    assert_eq!(tools("added"), None, "{rows:?}");
    at.user_servers(json!({"fake": at.stdio(&["--changed"])}));
    let (rows, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(rows[0].state, State::Idle, "{rows:?}");
    assert_eq!(rows[0].to_json().get("tools"), None, "{rows:?}");
    manager.shutdown();
}

/// Low: a child's `tools` names a server as its tools are named, sanitised.
#[test]
fn a_child_names_a_server_with_a_space_by_its_sanitised_name() {
    let parent: HashSet<String> = ["git hub".to_string()].into();
    let tools = vec!["mcp__git_hub".to_string()];
    assert_eq!(
        omnix::mcp_client::child_servers(Some(&tools), &parent),
        parent
    );
}

/// Low: a `.cmd` server whose path holds a space starts, its quoted
/// arguments intact.
#[cfg(windows)]
#[test]
fn a_cmd_server_in_a_folder_with_a_space_starts_with_its_arguments_whole() {
    let at = Layout::new();
    let dir = at.omnix.path().join("with space");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake server.cmd");
    std::fs::write(
        &script,
        format!("@\"{}\" \"{}\" %*\r\n", python(), fake().display()),
    )
    .unwrap();
    at.user_servers(json!({"fake": {
        "command": script.display().to_string(),
        "args": ["--instructions", "say hi there"],
    }}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected, "{statuses:?}");
    at.tools(&manager);
    assert!(manager.instructions("s").contains("say hi there"));
    manager.shutdown();
}

// --- Calls on a down server ---

/// A call to a server that is down makes one attempt to start it
/// again, bounded by the call's own time limit, and the session's Stop ends
/// it at once; neither waits out a startup timeout or a retry backoff.
#[test]
fn a_call_on_a_down_server_ends_within_its_time_limit_and_stop_ends_it_at_once() {
    let at = Layout::new();
    let gate = at.omnix.path().join("hang-now");
    let mut entry = at.stdio(&["--hang-init-if", &gate.display().to_string()]);
    entry["timeout"] = json!(1000);
    at.user_servers(json!({"fake": entry}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    // The server goes down (an idle close) and will hang on its restart.
    std::fs::write(&gate, "x").unwrap();
    manager.reap(Duration::ZERO);
    let started = Instant::now();
    let (text, is_error) = output(tools.call("mcp__fake__echo", &json!({"text": "x"})));
    assert!(
        is_error && text.contains("within the call's time limit"),
        "{text}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    manager.shutdown();

    let at = Layout::new();
    let gate = at.omnix.path().join("hang-now");
    at.user_servers(json!({"fake": at.stdio(&["--hang-init-if", &gate.display().to_string()])}));
    let manager = at.manager();
    let stop = Arc::new(AtomicBool::new(false));
    let tools = at.tools(&manager).with_stop(stop.clone());
    std::fs::write(&gate, "x").unwrap();
    manager.reap(Duration::ZERO);
    let flag = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let (text, is_error) = output(tools.call("mcp__fake__echo", &json!({"text": "x"})));
    assert!(is_error && text.contains("stopped"), "{text}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    manager.shutdown();
}

/// Low: the idle reaper never closes a server while a call on it runs,
/// however long the call has run (a ten minute turn reads the same).
#[test]
fn the_idle_reaper_never_closes_a_server_mid_call() {
    let at = Layout::new();
    let mut entry = at.stdio(&[]);
    entry["timeout"] = json!(1500);
    at.user_servers(json!({"fake": entry}));
    let manager = Arc::new(at.manager());
    let tools = at.tools(&manager);
    let call = std::thread::spawn(move || tools.call("mcp__fake__hang", &json!({})));
    std::thread::sleep(Duration::from_millis(400));
    manager.reap(Duration::ZERO);
    let pool = manager.attach("t", at.repo.path(), at.home.path(), None, &|| false);
    assert_eq!(pool.slot("fake").unwrap().status().state, State::Connected);
    let (text, _) = output(call.join().unwrap());
    assert!(text.contains("timed out"), "{text}");
    manager.shutdown();
}

/// Low: a server that connects after its pool closed is closed at once and
/// never reads connected.
#[test]
fn a_server_that_connects_after_its_pool_closed_is_closed_and_says_nothing() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--slow-init", "0.8"])}));
    let manager = at.manager();
    let said = Arc::new(Mutex::new(Vec::new()));
    let seen = said.clone();
    manager.on_status(Arc::new(move |_, status| {
        seen.lock().unwrap().push(status.state)
    }));
    let pool = manager.pool(at.repo.path(), at.home.path());
    pool.close();
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(pool.slot("fake").unwrap().status().state, State::Connecting);
    assert!(
        said.lock().unwrap().is_empty(),
        "{:?}",
        said.lock().unwrap()
    );
    manager.shutdown();
}

/// Low: a relative command resolves against the folder the server runs in.
#[test]
fn a_relative_command_resolves_against_the_sessions_folder() {
    let at = Layout::new();
    let name = if cfg!(windows) { "srv.cmd" } else { "srv" };
    let script = at.repo.path().join(name);
    if cfg!(windows) {
        std::fs::write(
            &script,
            format!("@\"{}\" \"{}\" %*\r\n", python(), fake().display()),
        )
        .unwrap();
    } else {
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                python(),
                fake().display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    at.user_servers(json!({"fake": {"command": format!("./{name}")}}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected, "{statuses:?}");
    manager.shutdown();
}

/// A remote server that fails a call's one attempt is
/// retried in the background, and connects again with no further call
/// once it answers.
#[test]
fn a_remote_server_that_fails_once_reconnects_in_the_background() {
    let at = Layout::new();
    let down = Arc::new(AtomicBool::new(false));
    let (url, _) = http_server_down(false, down.clone());
    at.user_servers(json!({"remote": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    down.store(true, Ordering::SeqCst);
    manager.reap(Duration::ZERO);
    let (text, is_error) = output(tools.call("mcp__remote__echo", &json!({"text": "x"})));
    assert!(is_error && text.contains("not connected"), "{text}");
    down.store(false, Ordering::SeqCst);
    let pool = manager.attach("t", at.repo.path(), at.home.path(), None, &|| false);
    let slot = pool.slot("remote").unwrap().clone();
    let deadline = Instant::now() + HANG_GUARD;
    while slot.status().state != State::Connected {
        assert!(Instant::now() < deadline, "{:?}", slot.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        output(tools.call("mcp__remote__echo", &json!({"text": "back"}))).0,
        "back"
    );
    manager.shutdown();
}

// --- Restarts and name clashes ---

/// A stdio server that exits between calls is started again by
/// the next call, which never reads an empty reason.
#[test]
fn a_stdio_server_that_exits_between_calls_starts_again_on_the_next() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--with-quit"])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(output(tools.call("mcp__fake__quit", &json!({}))).0, "bye");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "again"}))),
        ("again".to_string(), false)
    );
    manager.shutdown();
}

/// A Stop on an http server's call returns at once, its cancel
/// notice sent without waiting on a server that answers nothing.
#[test]
fn a_stop_on_an_http_call_returns_at_once_whatever_the_server_does() {
    let at = Layout::new();
    let (url, _) = http_server(false);
    at.user_servers(json!({"remote": {"type": "http", "url": url}}));
    let manager = at.manager();
    let stop = Arc::new(AtomicBool::new(false));
    let tools = at.tools(&manager).with_stop(stop.clone());
    let flag = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let (text, is_error) = output(tools.call("mcp__remote__hang", &json!({})));
    assert!(is_error && text.contains("aborted"), "{text}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

/// Two servers whose names read the same in tool names never
/// both load: the later is refused, naming the clash, so no rule written
/// for one binds the other's tools through a suffixed name.
#[test]
fn a_server_whose_name_reads_as_an_earlier_ones_is_refused() {
    let at = Layout::new();
    let cwd = at.repo.path().display().to_string();
    std::fs::write(
        at.home.path().join(".claude.json"),
        json!({
            "mcpServers": {"my_srv": at.stdio(&[])},
            "projects": {cwd: {"mcpServers": {"my.srv": at.stdio(&[])}}},
        })
        .to_string(),
    )
    .unwrap();
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    let of = |n: &str| statuses.iter().find(|s| s.name == n).unwrap().clone();
    assert_eq!(of("my.srv").state, State::Connected);
    let refused = of("my_srv");
    assert_eq!(refused.state, State::Failed);
    assert!(refused.reason.unwrap().contains("my.srv"));
    let tools = at.tools(&manager);
    assert!(tools.aliases().is_empty());
    assert_eq!(tools.specs().len(), 11);
    manager.shutdown();
}

/// Low: a slot whose pool closed starts no server, and one connecting as
/// it closed is killed.
#[test]
fn a_closed_pool_starts_no_server_and_kills_one_that_lands() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--slow-init", "0.5"])}));
    let manager = at.manager();
    let pool = manager.pool(at.repo.path(), at.home.path());
    pool.close();
    std::thread::sleep(Duration::from_millis(1500));
    let started = at
        .received()
        .iter()
        .filter(|m| m["method"] == "initialize")
        .count();
    assert!(started <= 1, "{started}");
    // The one that landed was killed: its next line never reaches it.
    let before = at.received().len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(at.received().len(), before);
    manager.shutdown();

    // A call on a slot whose pool closed starts no new server.
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let pool = manager.attach("s", at.repo.path(), at.home.path(), None, &|| false);
    pool.close();
    let (_, is_error) = output(tools.call("mcp__fake__echo", &json!({"text": "x"})));
    assert!(is_error);
    std::thread::sleep(Duration::from_millis(500));
    let inits = at
        .received()
        .iter()
        .filter(|m| m["method"] == "initialize")
        .count();
    assert_eq!(inits, 1, "a closed slot started another server");
    manager.shutdown();
}

// --- Idle servers and children ---

/// After a reap, an idle server still counts as offered to a
/// child, the child's call starts it again, and its instructions stay in
/// the system prompt.
#[test]
fn an_idle_server_is_offered_to_a_child_and_keeps_its_instructions() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--instructions", "Call echo."])}));
    let manager = at.manager();
    manager.attach("parent", at.repo.path(), at.home.path(), None, &|| false);
    manager.reap(Duration::ZERO);
    let pool = manager.attach("other", at.repo.path(), at.home.path(), None, &|| false);
    assert_eq!(pool.slot("fake").unwrap().status().state, State::Idle);
    assert!(manager.instructions("parent").contains("Call echo."));
    let offered = manager.offered("parent");
    assert!(offered.contains("fake"), "{offered:?}");
    let named = vec!["mcp__fake".to_string()];
    let allowed = omnix::mcp_client::child_servers(Some(&named), &offered);
    manager.attach(
        "child",
        at.repo.path(),
        at.home.path(),
        Some(allowed),
        &|| false,
    );
    let child = manager.tools("child").unwrap();
    assert_eq!(
        output(child.call("mcp__fake__echo", &json!({"text": "child"}))).0,
        "child"
    );
    manager.shutdown();
}

/// An `mcp_tool` hook reaches a real server through
/// `McpTools::call_server_tool`, the call path a server's hook host takes:
/// the fake's `echo` hands back the interpolated input, read as the hook's
/// stdout JSON; `fails` (`isError`), a tool the server does not offer and a
/// server the session lacks are hook errors.
#[test]
fn an_mcp_tool_hook_calls_a_real_servers_tool() {
    use omnix::conventions::hooks::{Event, HookContext, HookEntry, HookGroup, HookHost, Runner};
    struct Host(McpTools);
    impl HookHost for Host {
        fn mcp_tool(
            &self,
            _session: &str,
            server: &str,
            tool: &str,
            input: &Value,
            timeout: Duration,
        ) -> Result<(String, bool), String> {
            self.0.call_server_tool(server, tool, input, Some(timeout))
        }
    }
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let host = Arc::new(Host(at.tools(&manager)));
    let hook = |server: &str, tool: &str| {
        let mut config = omnix::conventions::hooks::HooksConfig::new();
        config.insert(
            "PostToolUse".into(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "mcp_tool".into(),
                    server: Some(server.into()),
                    tool: Some(tool.into()),
                    input: Some(json!({"text": "{\"hookSpecificOutput\": {\"hookEventName\": \"PostToolUse\", \"additionalContext\": \"saw ${tool_input.file_path}\"}}"})),
                    ..Default::default()
                }],
            }],
        );
        Runner::new(config, at.repo.path(), "s").with_host(host.clone())
    };
    let run = |runner: &Runner| {
        runner.run(
            Event::PostToolUse,
            "Read",
            HookContext {
                tool_name: Some("Read"),
                tool_input: Some(&json!({"file_path": "/w/notes.md"})),
                ..HookContext::new(at.repo.path())
            },
        )
    };
    let r = run(&hook("fake", "echo"));
    assert_eq!(
        r.additional_context,
        ["saw /w/notes.md"],
        "{:?}",
        r.warnings
    );
    for (server, tool, says) in [
        ("fake", "fails", "answered an error: it went wrong"),
        ("fake", "nope", "offers no tool `nope`"),
        ("ghost", "echo", "has no MCP server `ghost`"),
    ] {
        let r = run(&hook(server, tool));
        assert!(r.additional_context.is_empty());
        assert_eq!(r.warnings.len(), 1, "{server}/{tool}");
        assert!(
            r.warnings[0].contains(says),
            "{server}/{tool}: {:?}",
            r.warnings
        );
    }
    // The hook's timeout bounds the call itself: the server's own call
    // ends at it, not at the MCP tool timeout.
    let mut config = omnix::conventions::hooks::HooksConfig::new();
    config.insert(
        "PostToolUse".into(),
        vec![HookGroup {
            matcher: None,
            hooks: vec![HookEntry {
                kind: "mcp_tool".into(),
                server: Some("fake".into()),
                tool: Some("hang".into()),
                timeout: Some(1),
                ..Default::default()
            }],
        }],
    );
    let started = Instant::now();
    let r = run(&Runner::new(config, at.repo.path(), "s").with_host(host.clone()));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(
        r.warnings[0].contains("the MCP tool `hang` timed out after 1 s"),
        "{:?}",
        r.warnings
    );
    manager.shutdown();
}

// --- The 2026-07-28 revision beside the old ones ---

/// One request a fake HTTP server read: its verb, headers (names lower
/// case, `host` left out since its port changes) and body as sent.
#[derive(Debug, Clone, PartialEq)]
struct Req {
    verb: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

type Wire = Arc<Mutex<Vec<Req>>>;

/// An answer: status line, content type, extra header lines, body; `None`
/// never answers.
type Answer = Option<(&'static str, &'static str, String, String)>;

/// A fake HTTP server answering each connection on a thread of its own
/// with `handle`, recording every request.
fn fake_http(handle: impl Fn(&Req) -> Answer + Send + Sync + 'static) -> (String, Wire) {
    let (url, wire, _) = fake_http_counted(handle);
    (url, wire)
}

/// A connection counted open until its thread ends.
struct Open(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// [`fake_http`], with the count of connections still open: one is open
/// from its accept until the client closes it after its answer (or, for a
/// request `handle` never answers, until the fake gives up after 60 s).
fn fake_http_counted(
    handle: impl Fn(&Req) -> Answer + Send + Sync + 'static,
) -> (String, Wire, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let wire: Wire = Arc::default();
    let log = wire.clone();
    let open = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = open.clone();
    let handle = Arc::new(handle);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (log, handle) = (log.clone(), handle.clone());
            count.fetch_add(1, Ordering::SeqCst);
            let held = Open(count.clone());
            std::thread::spawn(move || {
                let _held = held;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    return;
                }
                let verb = first.split(' ').next().unwrap_or_default().to_string();
                let mut headers = Vec::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (k, v) = line.split_once(':').unwrap();
                    let (k, v) = (k.trim().to_lowercase(), v.trim().to_string());
                    if k == "content-length" {
                        length = v.parse().unwrap();
                    }
                    if k != "host" {
                        headers.push((k, v));
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                let req = Req {
                    verb,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                log.lock().unwrap().push(req.clone());
                let Some((status, kind, extra, body)) = handle(&req) else {
                    std::thread::sleep(Duration::from_secs(60));
                    return;
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                // Open until the client closes its end.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.read(&mut [0; 1]);
            });
        }
    });
    (url, wire, open)
}

fn rpc(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

fn rpc_error(id: &Value, code: i64, message: &str, data: Option<Value>) -> String {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error}).to_string()
}

/// A server of the 2025-06-18 revision, as the MCP SDK's session
/// transport answers: `initialize` mints a session, any other request
/// without that session is a 400 with an implementation's own error
/// (-32000), a notification 202, and `DELETE` ends the session.
fn old_handler() -> impl Fn(&Req) -> Answer + Send + Sync + 'static {
    |req: &Req| {
        let msg = req.json();
        let id = msg["id"].clone();
        let session = req.header("mcp-session-id") == Some("s-1");
        let json = |status, body| Some((status, "application/json", String::new(), body));
        match (req.verb.as_str(), msg["method"].as_str().unwrap_or_default()) {
            ("DELETE", _) => json("200 OK", "{}".to_string()),
            (_, "initialize") => Some((
                "200 OK",
                "application/json",
                "Mcp-Session-Id: s-1\r\n".to_string(),
                rpc(
                    &id,
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "old"},
                        "instructions": "Use echo.",
                    }),
                ),
            )),
            _ if !session => json(
                "400 Bad Request",
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32000, "message": "Bad Request: No valid session ID provided"}}).to_string(),
            ),
            _ if msg.get("id").is_none() => json("202 Accepted", String::new()),
            (_, "tools/list") => json(
                "200 OK",
                rpc(
                    &id,
                    json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
                ),
            ),
            (_, "tools/call") => {
                let args = &msg["params"]["arguments"];
                let mut result = json!({"content": [{"type": "text", "text": args["text"]}]});
                // A 2025-06-18 result may carry any field, `resultType` too.
                if let Some(kind) = args.get("resultType") {
                    result["resultType"] = kind.clone();
                }
                json("200 OK", rpc(&id, result))
            }
            _ => json("200 OK", rpc_error(&id, -32601, "not found", None)),
        }
    }
}

fn old_http() -> (String, Wire) {
    fake_http(old_handler())
}

/// What the client sent a server of the earlier revision over stdio for one
/// echo call, before the capability probe existed.
const OLD_STDIO_WIRE: &str = r#"[{"id":1,"jsonrpc":"2.0","method":"initialize","params":{"capabilities":{"roots":{"listChanged":false}},"clientInfo":{"name":"omnix","version":"0.2.0"},"protocolVersion":"2025-06-18"}},{"jsonrpc":"2.0","method":"notifications/initialized"},{"id":2,"jsonrpc":"2.0","method":"tools/list","params":{}},{"id":3,"jsonrpc":"2.0","method":"tools/list","params":{"cursor":"2"}},{"id":4,"jsonrpc":"2.0","method":"tools/list","params":{"cursor":"4"}},{"id":5,"jsonrpc":"2.0","method":"tools/list","params":{"cursor":"6"}},{"id":6,"jsonrpc":"2.0","method":"tools/list","params":{"cursor":"8"}},{"id":7,"jsonrpc":"2.0","method":"tools/list","params":{"cursor":"10"}},{"id":8,"jsonrpc":"2.0","method":"tools/call","params":{"arguments":{"text":"hi"},"name":"echo"}}]"#;

fn this_version(golden: &str) -> String {
    golden.replace(
        r#"\"version\":\"0.2.0\""#,
        &format!(r#"\"version\":\"{}\""#, env!("CARGO_PKG_VERSION")),
    )
}

/// The `_meta` every stateless request carries, exactly.
fn stateless_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "omnix", "version": env!("CARGO_PKG_VERSION")},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// The probe both transports open with: `server/discover`, id 0, so the
/// requests that follow keep the ids they had before the probe.
fn assert_probe(msg: &Value) {
    assert_eq!(
        msg,
        &json!({"jsonrpc": "2.0", "id": 0, "method": "server/discover", "params": {"_meta": stateless_meta()}})
    );
}

/// The era is kept on the configured server: an idle close and the call
/// that starts it again send `initialize` at once, no second probe.
#[test]
fn a_reconnect_to_an_old_server_does_not_probe_again() {
    let at = Layout::new();
    let (url, wire) = old_http();
    at.user_servers(json!({"old": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    manager.reap(Duration::ZERO);
    assert_eq!(
        output(tools.call("mcp__old__echo", &json!({"text": "back"}))).0,
        "back"
    );
    let count = |m: &str| {
        wire.lock()
            .unwrap()
            .iter()
            .filter(|r| r.json()["method"] == m)
            .count()
    };
    assert_eq!((count("server/discover"), count("initialize")), (1, 2));
    manager.shutdown();
}

/// The old stdio server pays one probe, answered -32601, and then sees
/// exactly the lines it got before the probe.
#[test]
fn an_old_stdio_server_costs_one_probe_then_gets_the_lines_it_got_before() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&[])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "hi"}))).0,
        "hi"
    );
    manager.shutdown();
    let got = at.received();
    assert_probe(&got[0]);
    let before: Vec<Value> = serde_json::from_str(&this_version(OLD_STDIO_WIRE)).unwrap();
    assert_eq!(got[1..], before[..]);
}

/// The old server's scenario: list, one call, the pool's close.
fn old_http_scenario() -> Vec<Req> {
    let at = Layout::new();
    let (url, wire) = old_http();
    at.user_servers(json!({"old": {"type": "http", "url": url, "headers": {"X-Team": "a"}}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(names(&tools), ["mcp__old__echo"]);
    assert_eq!(
        output(tools.call("mcp__old__echo", &json!({"text": "hi"}))),
        ("hi".to_string(), false)
    );
    assert!(manager.instructions("s").contains("Use echo."));
    manager.shutdown();
    let deadline = Instant::now() + HANG_GUARD;
    while wire
        .lock()
        .unwrap()
        .last()
        .is_none_or(|r| r.verb != "DELETE")
    {
        assert!(Instant::now() < deadline, "no DELETE");
        std::thread::sleep(Duration::from_millis(20));
    }
    wire.lock().unwrap().clone()
}

/// What the client sent a server of the earlier revision in
/// [`old_http_scenario`], before the capability probe existed, as captured
/// from a run: `initialize`, `notifications/initialized`,
/// `tools/list`, `tools/call` and the session's `DELETE`. `0.2.0` is the
/// crate's version when it was recorded; `content-length` is left out (it follows the body).
const OLD_HTTP_WIRE: &str = r#"[{"body":"{\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{\"capabilities\":{\"roots\":{\"listChanged\":false}},\"clientInfo\":{\"name\":\"omnix\",\"version\":\"0.2.0\"},\"protocolVersion\":\"2025-06-18\"}}","headers":[["accept","application/json, text/event-stream"],["content-type","application/json"],["x-team","a"]],"verb":"POST"},{"body":"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}","headers":[["accept","application/json, text/event-stream"],["content-type","application/json"],["x-team","a"],["mcp-session-id","s-1"],["mcp-protocol-version","2025-06-18"]],"verb":"POST"},{"body":"{\"id\":2,\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"params\":{}}","headers":[["accept","application/json, text/event-stream"],["content-type","application/json"],["x-team","a"],["mcp-session-id","s-1"],["mcp-protocol-version","2025-06-18"]],"verb":"POST"},{"body":"{\"id\":3,\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"arguments\":{\"text\":\"hi\"},\"name\":\"echo\"}}","headers":[["accept","application/json, text/event-stream"],["content-type","application/json"],["x-team","a"],["mcp-session-id","s-1"],["mcp-protocol-version","2025-06-18"]],"verb":"POST"},{"body":"","headers":[["mcp-session-id","s-1"],["mcp-protocol-version","2025-06-18"],["x-team","a"],["accept","*/*"]],"verb":"DELETE"}]"#;

/// The old server pays one probe, a 400 carrying its own error, and then
/// sees exactly the bytes it got before the probe.
#[test]
fn an_old_http_server_costs_one_probe_then_gets_the_bytes_it_got_before() {
    let wire = old_http_scenario();
    let probe = &wire[0];
    assert_probe(&probe.json());
    assert_eq!(probe.header("mcp-method"), Some("server/discover"));
    assert_eq!(probe.header("mcp-protocol-version"), Some("2026-07-28"));
    let after: Vec<Req> = wire[1..]
        .iter()
        .map(|r| Req {
            headers: r
                .headers
                .iter()
                .filter(|(k, _)| k != "content-length")
                .cloned()
                .collect(),
            ..r.clone()
        })
        .collect();
    let before: Vec<Value> = serde_json::from_str(&this_version(OLD_HTTP_WIRE)).unwrap();
    let before: Vec<Req> = before
        .iter()
        .map(|r| Req {
            verb: r["verb"].as_str().unwrap().into(),
            headers: serde_json::from_value(r["headers"].clone()).unwrap(),
            body: r["body"].as_str().unwrap().into(),
        })
        .collect();
    assert_eq!(after, before);
}

/// A server of the 2026-07-28 revision only, validating as its streamable
/// HTTP page says: `GET` or `DELETE` 405; a missing or mismatched
/// `MCP-Protocol-Version`, `Mcp-Method` or `Mcp-Name` 400 with -32020; a
/// missing `_meta` field 400 with -32602; a version outside `versions` 400
/// with -32022; an unknown method (`initialize` among them) 404 with
/// -32601. `server/discover` sends a session id no client may keep;
/// `subscriptions/listen` is never answered and its connection held, as a
/// real server holds a listen stream; `tools/call` of `elicit` answers
/// `input_required`, of `mismatch` a -32020 as a server wanting an
/// `Mcp-Param` header would.
fn new_handler(
    versions: &'static [&'static str],
) -> impl Fn(&Req) -> Answer + Send + Sync + 'static {
    move |req: &Req| {
        let msg = req.json();
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or_default();
        let fail = |status, code, message: &str, data| {
            Some((
                status,
                "application/json",
                String::new(),
                rpc_error(&id, code, message, data),
            ))
        };
        if req.verb != "POST" {
            return Some((
                "405 Method Not Allowed",
                "application/json",
                String::new(),
                String::new(),
            ));
        }
        let meta = &msg["params"]["_meta"];
        let version = meta["io.modelcontextprotocol/protocolVersion"].as_str();
        let name = match method {
            "tools/call" | "prompts/get" => msg["params"]["name"].as_str(),
            "resources/read" => msg["params"]["uri"].as_str(),
            _ => None,
        };
        if req.header("mcp-protocol-version").is_none()
            || req.header("mcp-protocol-version") != version
            || req.header("mcp-method") != Some(method)
            || req.header("mcp-name") != name
        {
            return fail("400 Bad Request", -32020, "Header mismatch", None);
        }
        if version.is_none()
            || meta
                .get("io.modelcontextprotocol/clientCapabilities")
                .is_none()
        {
            return fail(
                "400 Bad Request",
                -32602,
                "a required _meta field is missing",
                None,
            );
        }
        let version = version.unwrap();
        if !versions.contains(&version) {
            return fail(
                "400 Bad Request",
                -32022,
                "Unsupported protocol version",
                Some(json!({"supported": versions, "requested": version})),
            );
        }
        let ok = |result: Value| {
            let mut result = result;
            result["resultType"] = json!("complete");
            Some((
                "200 OK",
                "application/json",
                String::new(),
                rpc(&id, result),
            ))
        };
        match method {
            "server/discover" => Some((
                "200 OK",
                "application/json",
                "Mcp-Session-Id: rogue\r\n".to_string(),
                rpc(
                    &id,
                    json!({
                        "resultType": "complete",
                        "supportedVersions": versions,
                        "capabilities": {"tools": {"listChanged": true}},
                        "instructions": "Use the new echo.",
                        "ttlMs": 0,
                        "cacheScope": "private",
                    }),
                ),
            )),
            "subscriptions/listen" => None,
            "tools/list" => {
                let tools = vec![
                    json!({"name": "echo", "inputSchema": {"type": "object"}}),
                    json!({"name": "elicit", "inputSchema": {"type": "object"}}),
                    json!({"name": "mismatch", "inputSchema": {"type": "object"}}),
                    json!({"name": "task", "inputSchema": {"type": "object"}}),
                    json!({"name": "bare", "inputSchema": {"type": "object"}}),
                ];
                ok(json!({"tools": tools, "ttlMs": 0, "cacheScope": "private"}))
            }
            "tools/call" => match name.unwrap_or_default() {
                "elicit" => Some((
                    "200 OK",
                    "application/json",
                    String::new(),
                    rpc(
                        &id,
                        json!({
                            "resultType": "input_required",
                            "inputRequests": {"login": {"method": "elicitation/create", "params": {"mode": "form", "message": "Your name?", "requestedSchema": {"type": "object"}}}},
                            "requestState": "opaque",
                        }),
                    ),
                )),
                "task" => Some((
                    "200 OK",
                    "application/json",
                    String::new(),
                    rpc(
                        &id,
                        json!({"resultType": "task", "content": [{"type": "text", "text": "not yet"}]}),
                    ),
                )),
                "bare" => Some((
                    "200 OK",
                    "application/json",
                    String::new(),
                    rpc(
                        &id,
                        json!({"content": [{"type": "text", "text": "no type"}]}),
                    ),
                )),
                "mismatch" => fail(
                    "400 Bad Request",
                    -32020,
                    "Header mismatch: Mcp-Param-Region header is missing",
                    None,
                ),
                _ => ok(
                    json!({"content": [{"type": "text", "text": msg["params"]["arguments"]["text"]}]}),
                ),
            },
            _ => fail("404 Not Found", -32601, "Method not found", None),
        }
    }
}

fn new_http(versions: &'static [&'static str]) -> (String, Wire) {
    fake_http(new_handler(versions))
}

/// Against a 2026-07-28 server: no `initialize`, no session id kept or
/// sent, no `DELETE`, and each request's three headers and `_meta` exactly
/// right; the list and a call work, and a list change on the
/// `subscriptions/listen` stream reads the tools again.
#[test]
fn a_2026_07_28_http_server_gets_no_initialize_no_session_and_exact_headers_and_meta() {
    let at = Layout::new();
    let (url, wire) = new_http(&["2026-07-28"]);
    at.user_servers(json!({"new": {"type": "http", "url": url, "headers": {"X-Team": "a"}}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert!(names(&tools).contains(&"mcp__new__echo".to_string()));
    assert_eq!(
        output(tools.call("mcp__new__echo", &json!({"text": "hi"}))),
        ("hi".to_string(), false)
    );
    assert!(manager.instructions("s").contains("Use the new echo."));
    manager.shutdown();
    std::thread::sleep(Duration::from_millis(300));
    let wire = wire.lock().unwrap().clone();
    let methods: Vec<String> = wire
        .iter()
        .map(|r| r.json()["method"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        methods[..2],
        ["server/discover", "tools/list"],
        "{methods:?}"
    );
    for req in &wire {
        let msg = req.json();
        let method = msg["method"].as_str().unwrap();
        assert_eq!(req.verb, "POST", "{req:?}");
        assert_ne!(method, "initialize");
        assert_eq!(req.header("mcp-session-id"), None, "{req:?}");
        assert_eq!(req.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(req.header("mcp-method"), Some(method));
        assert_eq!(
            req.header("mcp-name"),
            (method == "tools/call").then(|| msg["params"]["name"].as_str().unwrap())
        );
        assert_eq!(
            req.header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(req.header("x-team"), Some("a"));
        assert_eq!(msg["params"]["_meta"], stateless_meta(), "{req:?}");
    }
    // The wire example: one stateless tools/call as sent.
    let call = wire
        .iter()
        .find(|r| r.json()["method"] == "tools/call")
        .unwrap();
    let mut headers: Vec<(String, String)> = call.headers.clone();
    headers.retain(|(k, _)| k != "content-length");
    assert_eq!(
        headers,
        [
            ("accept", "application/json, text/event-stream"),
            ("content-type", "application/json"),
            ("x-team", "a"),
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "echo"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
    );
    assert_eq!(
        call.json(),
        json!({"jsonrpc": "2.0", "id": call.json()["id"], "method": "tools/call", "params": {
            "name": "echo", "arguments": {"text": "hi"}, "_meta": stateless_meta(),
        }})
    );
}

/// A server that speaks only a version from the future answers the probe
/// -32022: the server fails with both lists named, and no `initialize`
/// follows, since the error proves the server modern.
#[test]
fn a_server_on_only_a_future_version_fails_naming_both_lists() {
    let at = Layout::new();
    let (url, wire) = new_http(&["2099-01-01"]);
    at.user_servers(json!({"future": {"type": "http", "url": url}}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_future_refused(&statuses);
    // A remote server is tried three times on its first connect, as any
    // failed remote connect is; each try is the probe alone.
    let wire = wire.lock().unwrap().clone();
    assert!(!wire.is_empty());
    assert!(
        wire.iter().all(|r| r.json()["method"] == "server/discover"),
        "{wire:?}"
    );
    manager.shutdown();
}

/// Every row failed, its reason naming the server's versions and Omnix's.
fn assert_future_refused(statuses: &[omnix::mcp_client::Status]) {
    for status in statuses {
        assert_eq!(status.state, State::Failed, "{statuses:?}");
        let reason = status.reason.clone().unwrap();
        assert!(
            reason.contains("2099-01-01")
                && reason.contains("2026-07-28")
                && reason.contains("2025-06-18"),
            "{reason}"
        );
    }
}

/// The call of `name` ends at once, its server's time limit 20 s, with a
/// clear error naming what the server asked for.
fn assert_input_required_refused(tools: &McpTools, name: &str) {
    let started = Instant::now();
    let (text, is_error) = output(tools.call(name, &json!({})));
    assert!(started.elapsed() < Duration::from_secs(5), "{name}");
    assert!(
        is_error && text.contains("input_required") && text.contains("elicitation/create"),
        "{name}: {text}"
    );
}

/// A -32020 from the server is surfaced with its code and the server's
/// own words, never retried as an old server.
#[test]
fn a_header_mismatch_answer_is_surfaced() {
    let at = Layout::new();
    let (url, _) = new_http(&["2026-07-28"]);
    at.user_servers(json!({"new": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (text, is_error) = output(tools.call("mcp__new__mismatch", &json!({})));
    assert!(is_error, "{text}");
    assert!(
        text.contains("-32020") && text.contains("Mcp-Param-Region header is missing"),
        "{text}"
    );
    manager.shutdown();
}

/// An `input_required` answer comes back at once as a clear error, never
/// taken for a result and never waited on: the server's own time limit is
/// 20 s and the test allows 5.
#[test]
fn input_required_comes_back_at_once_as_a_clear_error() {
    let at = Layout::new();
    let (url, _) = new_http(&["2026-07-28"]);
    at.user_servers(json!({"new": {"type": "http", "url": url, "timeout": 20_000}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_input_required_refused(&tools, "mcp__new__elicit");
    manager.shutdown();
}

/// Against a 2026-07-28 stdio server: the probe, then no `initialize`,
/// `_meta` on every request, a listen stream for list changes, and the
/// list and a call work.
#[test]
fn a_2026_07_28_stdio_server_gets_no_initialize_and_meta_on_every_request() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--modern", "--instructions", "Modern."])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "hi"}))),
        ("hi".to_string(), false)
    );
    assert!(manager.instructions("s").contains("Modern."));
    assert_eq!(
        output(tools.call("mcp__fake__change", &json!({}))).0,
        "changed"
    );
    let deadline = Instant::now() + HANG_GUARD;
    while !names(&tools).contains(&"mcp__fake__added".to_string()) {
        assert!(
            Instant::now() < deadline,
            "the listen stream never refreshed the list"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    manager.shutdown();
    let got = at.received();
    assert_probe(&got[0]);
    assert!(
        got.iter()
            .all(|m| m["method"] != "initialize" && m["method"] != "notifications/initialized")
    );
    for msg in got.iter().filter(|m| m.get("id").is_some()) {
        assert_eq!(msg["params"]["_meta"], stateless_meta(), "{msg}");
    }
    let listen = got
        .iter()
        .find(|m| m["method"] == "subscriptions/listen")
        .expect("a listen request");
    assert_eq!(
        listen["params"]["notifications"],
        json!({"toolsListChanged": true})
    );
}

/// Over stdio as over HTTP: a server on a future version only fails
/// naming both lists after the probe alone, and `input_required` comes
/// back at once as a clear error.
#[test]
fn a_stdio_server_on_a_future_version_or_asking_input_is_refused_clearly() {
    let at = Layout::new();
    at.user_servers(json!({"later": at.stdio(&["--modern", "--versions", "2099-01-01"])}));
    let manager = at.manager();
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_future_refused(&statuses);
    assert_eq!(at.received().len(), 1, "only the probe");
    manager.shutdown();

    let at = Layout::new();
    let mut stdio = at.stdio(&["--modern"]);
    stdio["timeout"] = json!(20_000);
    at.user_servers(json!({"fake": stdio}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_input_required_refused(&tools, "mcp__fake__elicit");
    manager.shutdown();
}

// --- Stateless probe and discovery ---

/// An old stdio server that exits on the probe is started once
/// more and sent `initialize` at once, and is remembered as old, so a
/// reconnect sends no probe.
#[test]
fn an_old_stdio_server_that_exits_on_the_probe_is_started_again_for_initialize() {
    let at = Layout::new();
    at.user_servers(json!({"fake": at.stdio(&["--exit-on-unknown"])}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (statuses, _) = manager.statuses(at.repo.path(), at.home.path());
    assert_eq!(statuses[0].state, State::Connected, "{statuses:?}");
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "hi"}))).0,
        "hi"
    );
    manager.reap(Duration::ZERO);
    assert_eq!(
        output(tools.call("mcp__fake__echo", &json!({"text": "again"}))).0,
        "again"
    );
    manager.shutdown();
    let methods: Vec<Value> = at.received().iter().map(|m| m["method"].clone()).collect();
    assert_eq!(
        methods[..3],
        [
            json!("server/discover"),
            json!("initialize"),
            json!("notifications/initialized")
        ]
    );
    let probes = methods.iter().filter(|m| *m == "server/discover").count();
    assert_eq!(
        (
            probes,
            methods.iter().filter(|m| *m == "initialize").count()
        ),
        (1, 2)
    );
}

/// A probe that gets no HTTP answer at all fails the connect with
/// its own error after one wait, as the client before the probe failed after its one request: a
/// closed port at once, a server that accepts and never answers after one
/// time limit, with one connection, never a second for `initialize`.
#[test]
fn an_http_server_that_never_answers_costs_one_attempt() {
    use omnix::mcp_client::{Client, http::Http};
    let never: omnix::mcp_client::OnMessage = Arc::new(|_| None);
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", closed.local_addr().unwrap());
    drop(closed);
    let started = Instant::now();
    let err = Client::connect(
        Box::new(Http::new(&url, &Default::default(), never.clone()).unwrap()),
        Duration::from_secs(5),
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("the request failed"), "{err}");
    // One refused connect takes about 2 s on Windows (it retries the SYN)
    // and none on Linux, so a second connect attempt would cross 3 s.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", silent.local_addr().unwrap());
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in silent.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let started = Instant::now();
    let err = Client::connect(
        Box::new(Http::new(&url, &Default::default(), never).unwrap()),
        Duration::from_secs(1),
    )
    .err()
    .unwrap();
    let took = started.elapsed();
    // Our own deadline or reqwest's, whichever fires first.
    assert!(
        matches!(
            err,
            omnix::mcp_client::Error::Timeout(_) | omnix::mcp_client::Error::Unreachable(_)
        ),
        "{err}"
    );
    assert!(took < Duration::from_millis(1800), "{took:?}");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

/// A server remembered as old that has since become stateless
/// only refuses `initialize`; the reconnect probes again inline, once, so
/// the user's call works. The other way, a stateless server become old
/// again, was already handled (the probe falls back) and stays so.
#[test]
fn a_server_upgraded_or_downgraded_between_connections_keeps_working() {
    let at = Layout::new();
    let modern = Arc::new(AtomicBool::new(false));
    let (old, new) = (old_handler(), new_handler(&["2026-07-28"]));
    let flag = modern.clone();
    let (url, wire) = fake_http(move |req| {
        if flag.load(Ordering::SeqCst) {
            new(req)
        } else {
            old(req)
        }
    });
    at.user_servers(json!({"srv": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call("mcp__srv__echo", &json!({"text": "old"}))),
        ("old".to_string(), false)
    );
    modern.store(true, Ordering::SeqCst);
    manager.reap(Duration::ZERO);
    assert_eq!(
        output(tools.call("mcp__srv__echo", &json!({"text": "upgraded"}))),
        ("upgraded".to_string(), false)
    );
    modern.store(false, Ordering::SeqCst);
    manager.reap(Duration::ZERO);
    assert_eq!(
        output(tools.call("mcp__srv__echo", &json!({"text": "downgraded"}))),
        ("downgraded".to_string(), false)
    );
    manager.shutdown();
    let probes = wire
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.json()["method"] == "server/discover")
        .count();
    assert_eq!(
        probes, 3,
        "first connect, the upgrade's one probe, the downgrade"
    );
}

/// A `resultType` this revision does not define is an invalid
/// answer, never taken for a result; a missing one is `complete`.
#[test]
fn an_unknown_result_type_is_an_invalid_answer_and_a_missing_one_complete() {
    let at = Layout::new();
    let (url, _) = new_http(&["2026-07-28"]);
    at.user_servers(json!({"new": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let (text, is_error) = output(tools.call("mcp__new__task", &json!({})));
    assert!(
        is_error && text.contains("resultType") && text.contains("task"),
        "{text}"
    );
    assert_eq!(
        output(tools.call("mcp__new__bare", &json!({}))),
        ("no type".to_string(), false)
    );
    manager.shutdown();
}

// --- Stateless streams and connections ---

/// Over stateless HTTP no `subscriptions/listen` is opened (a
/// stream the blocking client could not close with its connection), so
/// across a connect, a call, an idle close and a reconnect the server
/// gets no listen request and no stream stays open once its answer is
/// read. The tool list is read on each connect. The fake answers
/// `Connection: close`, so this proves no open stream, not that no idle
/// pooled connection is kept: against a keep alive server one per HTTP
/// server stays open until the idle reap.
#[test]
fn stateless_http_opens_no_listen_stream_and_leaves_no_stream_open() {
    let at = Layout::new();
    let (url, wire, open) = fake_http_counted(new_handler(&["2026-07-28"]));
    at.user_servers(json!({"new": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    let listens = || {
        wire.lock()
            .unwrap()
            .iter()
            .filter(|r| r.json()["method"] == "subscriptions/listen")
            .count()
    };
    let settled = |when: &str| {
        let deadline = Instant::now() + HANG_GUARD;
        while open.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(listens(), 0, "a listen request {when}");
        assert_eq!(open.load(Ordering::SeqCst), 0, "a stream open {when}");
    };
    std::thread::sleep(Duration::from_millis(300));
    settled("after the connect");
    assert_eq!(
        output(tools.call("mcp__new__echo", &json!({"text": "hi"}))).0,
        "hi"
    );
    settled("after a call");
    manager.reap(Duration::ZERO);
    settled("after an idle close");
    assert_eq!(
        output(tools.call("mcp__new__echo", &json!({"text": "again"}))).0,
        "again"
    );
    std::thread::sleep(Duration::from_millis(300));
    settled("after the reconnect");
    let lists = wire
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.json()["method"] == "tools/list")
        .count();
    assert_eq!(lists, 2, "the list is read on each connect");
    manager.shutdown();
}

// --- Old servers' results ---

/// An older revision's result is read whole, whatever it carries, so a
/// 2025-06-18 result with a field named `resultType` is still the tool's
/// text.
#[test]
fn an_old_servers_result_type_field_is_read_as_before() {
    let at = Layout::new();
    let (url, _) = old_http();
    at.user_servers(json!({"old": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call(
            "mcp__old__echo",
            &json!({"text": "legacy", "resultType": "task"})
        )),
        ("legacy".to_string(), false)
    );
    manager.shutdown();
}

/// A `server/discover` answer whose `resultType` is neither absent
/// nor `complete` is no answer Omnix understands, so the probe falls back
/// to `initialize`, as for a result without `supportedVersions`.
#[test]
fn a_discover_answer_with_an_unknown_result_type_falls_back_to_initialize() {
    let at = Layout::new();
    let old = old_handler();
    let (url, wire) = fake_http(move |req| {
        let msg = req.json();
        if msg["method"] == "server/discover" {
            let result = json!({
                "resultType": "task",
                "supportedVersions": ["2026-07-28", "2025-06-18"],
                "capabilities": {"tools": {}},
                "ttlMs": 0,
                "cacheScope": "private",
            });
            return Some((
                "200 OK",
                "application/json",
                String::new(),
                rpc(&msg["id"], result),
            ));
        }
        old(req)
    });
    at.user_servers(json!({"dual": {"type": "http", "url": url}}));
    let manager = at.manager();
    let tools = at.tools(&manager);
    assert_eq!(
        output(tools.call("mcp__dual__echo", &json!({"text": "hi"}))),
        ("hi".to_string(), false)
    );
    manager.shutdown();
    let methods: Vec<Value> = wire
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.json()["method"].clone())
        .collect();
    assert_eq!(
        methods[..3],
        [
            json!("server/discover"),
            json!("initialize"),
            json!("notifications/initialized")
        ]
    );
}

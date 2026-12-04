//! The history-editing check: Claude Fable 5.2 binds each
//! thinking block to the `system`, `tools` and every message before it, so
//! a request that resends an edited history is refused. A real `omnix
//! serve` drives several turns on the anthropic provider against a fake
//! Messages API (tool calls, `Continue.` after a `max_tokens` stop, a
//! paused turn, restarts that rebuild the session from its log, and three
//! compactions: `POST /sessions/{id}/compact`, the server's idle pass on a
//! history that already leads with a block, and the loop's own before an
//! oversized prompt), and every request is
//! checked to extend the one before it byte for byte, cache markers aside,
//! except where Anthropic's compaction API allows a change: the compaction request
//! carries exactly a prefix, and the request after it drops exactly that
//! prefix for the block.

mod sessions_support;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sessions_support::{POLL_BOUND, Server, omnix_bin};

/// One request the fake API received: its lowercased header block and its
/// JSON body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A fake Messages API on a free port: a request that carries tools and
/// streams takes the next scripted reply; a compaction request gets the
/// block; anything else (a title, a probe) a short text.
fn fake_api(script: Vec<String>) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let record = seen.clone();
    let script = Arc::new(Mutex::new(VecDeque::from(script)));
    let mut blocks = 0;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let (head, body) = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break (String::new(), Vec::new());
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap_or(0));
                    let mut body = buf[at + 4..].to_vec();
                    while body.len() < length {
                        let n = stream.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    break (head, body);
                }
            };
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let (kind, reply) = if body.get("compaction").is_some() {
                blocks += 1;
                (
                    "application/json",
                    json!({
                        "content": [{"type": "compaction", "content": format!("gist {blocks}"), "signature": format!("cs{blocks}")}],
                        "stop_reason": "compaction",
                        "usage": {"input_tokens": 10, "output_tokens": 5}
                    })
                    .to_string(),
                )
            } else if body["stream"] == true
                && body["tools"].as_array().is_some_and(|t| !t.is_empty())
            {
                let next = script.lock().unwrap().pop_front();
                (
                    "text/event-stream",
                    next.unwrap_or_else(|| sse(&[text("spare")], "end_turn")),
                )
            } else if body["stream"] == true {
                ("text/event-stream", sse(&[text("a title")], "end_turn"))
            } else {
                (
                    "application/json",
                    json!({
                        "content": [{"type": "text", "text": "a title"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    })
                    .to_string(),
                )
            };
            record.lock().unwrap().push((head, body));
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, seen)
}

/// A block of a scripted reply.
enum Out {
    Thinking(&'static str, &'static str),
    Text(&'static str),
    Tool(&'static str, Value),
}

fn text(t: &'static str) -> Out {
    Out::Text(t)
}

/// A streamed reply holding `blocks`, stopping on `stop`.
fn sse(blocks: &[Out], stop: &str) -> String {
    sse_with(blocks, stop, 10)
}

/// `sse` whose prompt the API reports as `input_tokens` long.
fn sse_with(blocks: &[Out], stop: &str, input_tokens: u64) -> String {
    let mut events = vec![
        json!({"type": "message_start", "message": {"model": "claude-fable-5-2", "usage": {"input_tokens": input_tokens}}}),
    ];
    for (i, b) in blocks.iter().enumerate() {
        let (start, deltas) = match b {
            Out::Thinking(t, s) => (
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": t}),
                    json!({"type": "signature_delta", "signature": s}),
                ],
            ),
            Out::Text(t) => (
                json!({"type": "text", "text": ""}),
                vec![json!({"type": "text_delta", "text": t})],
            ),
            Out::Tool(id, input) => (
                json!({"type": "tool_use", "id": id, "name": "read_file", "input": {}}),
                vec![json!({"type": "input_json_delta", "partial_json": input.to_string()})],
            ),
        };
        events.push(json!({"type": "content_block_start", "index": i, "content_block": start}));
        for d in deltas {
            events.push(json!({"type": "content_block_delta", "index": i, "delta": d}));
        }
        events.push(json!({"type": "content_block_stop", "index": i}));
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

/// `omnix serve` over `home`, the user's own conventions kept out.
fn boot(home: &Path) -> Server {
    let _ = std::fs::remove_file(home.join("serve.json"));
    let mut cmd = Command::new(omnix_bin());
    cmd.args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", home.join("user"))
        .env("OMNIX_TRUST_ALL", "1")
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if cfg!(windows) {
        cmd.env("OMNIX_SANDBOX", "unconfined");
    }
    // Owned by the `Server` at once, so every path kills and waits on it.
    let mut server = Server {
        child: cmd.spawn().unwrap(),
        home: tempfile::tempdir().unwrap(),
        port: 0,
        token: String::new(),
    };
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(home.join("serve.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            server.port = v["port"].as_u64().unwrap() as u16;
            server.token = v["token"].as_str().unwrap().to_string();
            return server;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "serve never booted"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn items(home: &Path, id: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join("runs").join(id).join("log.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Sends `text` as a turn and waits for the session's `n`th `turn.done`.
fn turn(server: &Server, home: &Path, id: &str, text: &str, n: usize) {
    let (status, body) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": text}));
    assert_eq!(status, 202, "{body}");
    let start = Instant::now();
    loop {
        let log = items(home, id);
        let done = log.iter().filter(|i| i["item"] == "turn.done").count();
        let idle = server
            .row(id)
            .is_some_and(|r| !r["running"].as_bool().unwrap_or(false));
        if done >= n && idle {
            assert!(
                log.iter()
                    .filter(|i| i["item"] == "turn.done")
                    .all(|i| i["data"]["stop"]["type"] == "end_turn"),
                "{log:?}"
            );
            return;
        }
        assert!(
            start.elapsed() < POLL_BOUND,
            "turn {n} never ended: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `v` without any `cache_control` marker: moving one is not an edit.
fn unmarked(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| *k != "cache_control")
                .map(|(k, v)| (k.clone(), unmarked(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(unmarked).collect()),
        other => other.clone(),
    }
}

fn messages(body: &Value) -> Vec<Value> {
    unmarked(&body["messages"]).as_array().unwrap().clone()
}

/// The tools as the check compares them: a name-sorted set.
fn tool_set(body: &Value) -> Vec<Value> {
    let mut tools = unmarked(&body["tools"]).as_array().unwrap().clone();
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    tools
}

/// Checks every request against the one before it and counts the model
/// steps and the compaction requests.
fn checks(seen: &[(String, Value)]) -> (usize, usize) {
    let is_compaction = |b: &Value| b.get("compaction").is_some();
    let is_turn = |b: &Value| {
        b["stream"] == true
            && !is_compaction(b)
            && b["tools"].as_array().is_some_and(|t| !t.is_empty())
    };
    let blocks = |b: &Value| {
        b["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|c| c["type"] == "compaction")
            .count()
    };
    let first = seen
        .iter()
        .find(|(_, b)| is_turn(b))
        .map(|(_, b)| b)
        .expect("a model step");
    let mut last: Option<&Value> = None;
    let mut pending: Option<&Value> = None;
    let (mut turns, mut compactions) = (0, 0);
    for (head, body) in seen {
        if !is_compaction(body) && !is_turn(body) {
            continue;
        }
        // Every request: the conversation's own system and tools, and at
        // most one compaction block.
        assert_eq!(
            unmarked(&body["system"]),
            unmarked(&first["system"]),
            "{body}"
        );
        assert!(
            body["system"].to_string().contains("Keep answers short."),
            "{body}"
        );
        assert_eq!(tool_set(body), tool_set(first), "{body}");
        assert!(blocks(body) <= 1, "two compaction blocks: {body}");
        if blocks(body) == 1 || is_compaction(body) {
            assert!(head.contains("compact-2026-09-04"), "{head}");
        }
        if is_compaction(body) {
            compactions += 1;
            assert!(pending.is_none(), "two compactions between two steps");
            let summarized = messages(body);
            assert_eq!(summarized.last().unwrap()["role"], "user", "{body}");
            assert!(body.get("context_management").is_none());
            if let Some(a) = last {
                let am = messages(a);
                assert!(summarized.len() <= am.len(), "{summarized:?}");
                assert_eq!(summarized[..], am[..summarized.len()], "not a prefix");
            }
            pending = Some(body);
            continue;
        }
        turns += 1;
        let bm = messages(body);
        if let Some(a) = last {
            let am = messages(a);
            match pending.take() {
                None => {
                    assert!(bm.len() > am.len(), "{am:?} {bm:?}");
                    assert_eq!(am[..], bm[..am.len()], "an earlier message changed");
                }
                Some(c) => {
                    // The block first, then every message the compaction
                    // request left out, as sent, then what came after.
                    let k = messages(c).len();
                    assert_eq!(bm[0]["role"], "assistant");
                    assert_eq!(bm[0]["content"][0]["type"], "compaction");
                    assert_eq!(bm[0]["content"].as_array().unwrap().len(), 1);
                    assert_eq!(bm[1]["role"], "assistant", "the kept turns open on a reply");
                    assert_eq!(bm[1..1 + am.len() - k], am[k..], "a kept turn changed");
                }
            }
        }
        last = Some(body);
    }
    assert!(pending.is_none() || last.is_some());
    (turns, compactions)
}

/// Waits for the session's `n`th `compaction` item.
fn compactions_logged(home: &Path, id: &str, n: usize) {
    let start = Instant::now();
    while items(home, id)
        .iter()
        .filter(|i| i["item"] == "compaction")
        .count()
        < n
    {
        assert!(start.elapsed() < POLL_BOUND, "compaction {n} never logged");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn every_request_extends_the_last_across_restarts_and_three_kinds_of_compaction() {
    let script = vec![
        // One: a tool call, then the answer.
        sse(
            &[
                Out::Thinking("plan one", "s1"),
                Out::Tool("c1", json!({"path": "note.txt"})),
            ],
            "tool_use",
        ),
        sse(
            &[Out::Thinking("read it", "s2"), text("one done")],
            "end_turn",
        ),
        // Two.
        sse(&[Out::Thinking("two", "s3"), text("two done")], "end_turn"),
        // Three: cut at max_tokens, asked to continue.
        sse(&[Out::Thinking("three", "s4"), text("part")], "max_tokens"),
        sse(&[Out::Thinking("on", "s5"), text("three done")], "end_turn"),
        // Four: paused, resumed with the reply sent back.
        sse(
            &[Out::Thinking("four", "s6"), text("working")],
            "pause_turn",
        ),
        sse(
            &[Out::Thinking("resumed", "s7"), text("four done")],
            "end_turn",
        ),
        // Five: a prompt the API says is near the window, so the server's
        // idle pass compacts after the turn.
        sse_with(
            &[Out::Thinking("five", "s8"), text("five done")],
            "end_turn",
            90_000,
        ),
        // Six.
        sse(&[Out::Thinking("six", "s9"), text("six done")], "end_turn"),
        // Seven: a prompt past the threshold, so the loop compacts first.
        sse(
            &[Out::Thinking("seven", "s10"), text("seven done")],
            "end_turn",
        ),
    ];
    let (base, seen) = fake_api(script);
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("user")).unwrap();
    std::fs::write(cwd.path().join("note.txt"), "a note").unwrap();
    // Instructions, so the system prompt every request must carry is not
    // empty.
    std::fs::write(cwd.path().join("CLAUDE.md"), "Keep answers short.").unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.anthropic]\nbase_url = \"{base}\"\n\n[routes.default]\ncandidates = [{{ provider = \"anthropic\", model = \"claude-fable-5-2\" }}]\n\n[prices.claude-fable-5-2]\ninput = 8.0\noutput = 40.0\ncache_read = 0.2\ncache_write = 16.0\ncontext_window = 100000\n"
        ),
    )
    .unwrap();

    let server = boot(home.path());
    let (status, answer) = server.post(
        "/sessions",
        &json!({"capability": "default", "cwd": cwd.path().to_string_lossy()}),
    );
    assert_eq!(status, 200, "{answer}");
    let id = answer["id"].as_str().unwrap().to_string();
    turn(&server, home.path(), &id, "one", 1);
    turn(&server, home.path(), &id, "two", 2);
    turn(&server, home.path(), &id, "three", 3);
    // Out of turn: `POST /sessions/{id}/compact`.
    let (status, answer) = server.post(&format!("/sessions/{id}/compact"), &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["compacted"], true, "{answer}");
    // A restart: from here the requests come from the log alone.
    drop(server);
    let server = boot(home.path());
    turn(&server, home.path(), &id, "four", 4);
    drop(server);
    let server = boot(home.path());
    turn(&server, home.path(), &id, "five", 5);
    // The idle pass, a second compaction, on a history that already
    // leads with a block.
    compactions_logged(home.path(), &id, 2);
    turn(&server, home.path(), &id, "six", 6);
    // A prompt past 70 percent of the window: the loop's own compaction.
    let big = format!("seven {}", "word ".repeat(80_000));
    turn(&server, home.path(), &id, &big, 7);
    compactions_logged(home.path(), &id, 3);
    drop(server);

    let seen = seen.lock().unwrap().clone();
    let (turns, compactions) = checks(&seen);
    assert_eq!(turns, 10, "ten model steps");
    // The idle pass may compact once more after the last turn.
    assert!(compactions >= 3, "{compactions}");

    // `Continue.` and the paused reply were sent where the loop sent them,
    // and came back from the log after the restart (checked above as the
    // kept turns of the idle compaction's adopting request).
    let steps: Vec<&Value> = seen
        .iter()
        .map(|(_, b)| b)
        .filter(|b| {
            b.get("compaction").is_none()
                && b["stream"] == true
                && b["tools"].as_array().is_some_and(|t| !t.is_empty())
        })
        .collect();
    let continued = messages(steps[4]);
    assert_eq!(
        continued.last().unwrap(),
        &json!({"role": "user", "content": [{"type": "text", "text": "Continue."}]})
    );
    let resumed = messages(steps[6]);
    assert_eq!(
        resumed.last().unwrap()["role"],
        "assistant",
        "a paused reply goes back as is"
    );
    // Every thinking block goes back exactly as it was served.
    let replayed: Vec<Value> = messages(steps[4])
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap())
        .filter(|b| b["type"] == "thinking")
        .collect();
    assert_eq!(
        replayed.last().unwrap(),
        &json!({"type": "thinking", "thinking": "three", "signature": "s4"})
    );
}

//! Sessions against the real `omnix serve`: full text search with
//! no model call (`GET /search`, the per session word index, the
//! `session_search` tool), archive and pin, unread across clients, and
//! usage attribution (`GET /sessions/{id}/usage`). Logs are written to disk
//! item by item where a test needs exact content, and run through the
//! fixture provider where it needs the server's own turn.

mod sessions_support;

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};
use sessions_support::{
    Server, append, body_text, fixture_id, start, text_stream, tool_stream, write_log,
};

/// A server over a home whose `runs` hold the logs `before` writes, its
/// provider unreachable (these tests run no turn).
fn server_with(before: impl FnOnce(&std::path::Path)) -> Server {
    start("http://127.0.0.1:1", "", |home| {
        let runs = home.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        before(&runs);
    })
}

fn hits(answer: &Value) -> Vec<Value> {
    answer["hits"].as_array().cloned().unwrap_or_default()
}

fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

#[test]
fn a_word_in_a_tool_result_is_found_with_its_seq_kind_and_snippet() {
    let (a, b) = (fixture_id(), fixture_id());
    let server = server_with(|runs| {
        write_log(
            runs,
            &a,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "Run the tests"})),
                (
                    "tool.call",
                    json!({"id": "c1", "name": "run_command", "input": {"command": "cargo test"}, "ts": 1_700_000_001_000u64}),
                ),
                (
                    "tool.result",
                    json!({"id": "c1", "name": "run_command", "is_error": true, "content": "thread main panicked at the Rowcache invariant", "ts": 1_700_000_002_000u64}),
                ),
                ("assistant", json!(assistant("The test failed."))),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000003"}),
                ),
            ],
        );
        write_log(
            runs,
            &b,
            "/work/beta",
            None,
            None,
            &[("user", json!({"text": "nothing to see"}))],
        );
    });
    let (status, answer) = server.get("/search?q=rowcache");
    assert_eq!(status, 200, "{answer}");
    let found = hits(&answer);
    assert_eq!(found.len(), 1, "{answer}");
    let hit = &found[0];
    assert_eq!(hit["session"], a.as_str());
    assert_eq!(hit["kind"], "tool.result");
    assert_eq!(hit["seq"], 4);
    assert_eq!(hit["at"], 1_700_000_002_000u64);
    assert_eq!(hit["title"], "Run the tests");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(snippet.contains("Rowcache invariant"), "{snippet}");
    // A call's name and its arguments are searched too.
    let (_, answer) = server.get("/search?q=CARGO%20test");
    let found = hits(&answer);
    assert!(
        found
            .iter()
            .any(|h| h["kind"] == "tool.call" && h["seq"] == 3),
        "{answer}"
    );
    // A word starts a match: `panic` finds `panicked`.
    let (_, answer) = server.get("/search?q=panic");
    assert_eq!(hits(&answer).len(), 1, "{answer}");
    // Every word must be in the same item.
    let (_, answer) = server.get("/search?q=rowcache%20failed");
    assert!(hits(&answer).is_empty(), "{answer}");
}

#[test]
fn hits_rank_by_count_then_recency_and_the_index_follows_the_log() {
    let (a, b) = (fixture_id(), fixture_id());
    let server = server_with(|runs| {
        write_log(
            runs,
            &a,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "deploy once"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000100"}),
                ),
                ("user", json!({"text": "deploy deploy deploy twice"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000200"}),
                ),
            ],
        );
        write_log(
            runs,
            &b,
            "/work/beta",
            None,
            None,
            &[
                ("user", json!({"text": "deploy later"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000900"}),
                ),
            ],
        );
    });
    let (status, answer) = server.get("/search?q=deploy");
    assert_eq!(status, 200, "{answer}");
    let order: Vec<(String, u64)> = hits(&answer)
        .iter()
        .map(|h| {
            (
                h["session"].as_str().unwrap().to_string(),
                h["seq"].as_u64().unwrap(),
            )
        })
        .collect();
    // Three hits first, then the newer of the two single hits.
    assert_eq!(
        order,
        vec![(a.clone(), 4), (b.clone(), 2), (a.clone(), 2)],
        "{answer}"
    );
    assert_eq!(hits(&answer)[1]["at"], 1_700_000_900_000u64);

    // Built on the first search, kept beside the run folders.
    let idx = server.runs().join("index").join(format!("{a}.idx"));
    assert!(idx.is_file(), "no index at {}", idx.display());
    // The log grew: the next search sees the new item.
    append(&server.runs(), &a, "user", json!({"text": "zeppelin"}));
    let (_, answer) = server.get("/search?q=zeppelin");
    assert_eq!(hits(&answer).len(), 1, "{answer}");
    // The log was rewritten shorter: its old words are gone.
    write_log(
        &server.runs(),
        &a,
        "/work/alpha",
        None,
        None,
        &[("user", json!({"text": "fresh start"}))],
    );
    let (_, answer) = server.get("/search?q=zeppelin");
    assert!(hits(&answer).is_empty(), "{answer}");
    let (_, answer) = server.get("/search?q=fresh");
    assert_eq!(hits(&answer).len(), 1, "{answer}");
}

#[test]
fn the_search_route_keeps_its_bounds() {
    let a = fixture_id();
    let items: Vec<(&str, Value)> = (0..230)
        .map(|n| ("user", json!({"text": format!("needle number {n}")})))
        .collect();
    let server = server_with(|runs| write_log(runs, &a, "/work/alpha", None, None, &items));
    for bad in [
        "/search",
        "/search?q=",
        "/search?q=%20%20",
        "/search?q=x&limit=0",
        "/search?q=x&limit=abc",
        "/search?q=x&limit=-3",
    ] {
        let (status, answer) = server.get(bad);
        assert_eq!(status, 400, "{bad}: {answer}");
        assert!(answer["error"].is_string(), "{bad}: {answer}");
    }
    let long = "a".repeat(201);
    let (status, _) = server.get(&format!("/search?q={long}"));
    assert_eq!(status, 400);
    let (_, answer) = server.get("/search?q=needle");
    assert_eq!(hits(&answer).len(), 50, "50 by default");
    let (_, answer) = server.get("/search?q=needle&limit=7");
    assert_eq!(hits(&answer).len(), 7);
    let (_, answer) = server.get("/search?q=needle&limit=500");
    assert_eq!(hits(&answer).len(), 200, "a larger limit reads as 200");
}

#[test]
fn project_keeps_one_folder_and_archived_sessions_are_found_but_children_are_not() {
    let (a, b, child) = (fixture_id(), fixture_id(), fixture_id());
    let server = server_with(|runs| {
        write_log(
            runs,
            &a,
            "/work/alpha",
            None,
            None,
            &[("user", json!({"text": "quartz alpha"}))],
        );
        write_log(
            runs,
            &b,
            "/work/beta",
            None,
            None,
            &[("user", json!({"text": "quartz beta"}))],
        );
        write_log(
            runs,
            &child,
            "/work/alpha",
            Some(&a),
            Some("scout"),
            &[("user", json!({"text": "quartz child"}))],
        );
    });
    let (_, answer) = server.get("/search?q=quartz");
    let sessions: Vec<&str> = hits(&answer)
        .iter()
        .map(|h| h["session"].as_str().unwrap())
        .map(|s| {
            if s == a {
                "a"
            } else if s == b {
                "b"
            } else {
                "child"
            }
        })
        .collect();
    assert!(!sessions.contains(&"child"), "{answer}");
    assert_eq!(sessions.len(), 2, "{answer}");
    let (_, answer) = server.get("/search?q=quartz&project=%2Fwork%2Fbeta");
    let found = hits(&answer);
    assert_eq!(found.len(), 1, "{answer}");
    assert_eq!(found[0]["session"], b.as_str());
    let (status, _) = server.post(&format!("/sessions/{b}/archive"), &json!({}));
    assert_eq!(status, 200);
    let (_, answer) = server.get("/search?q=quartz");
    assert_eq!(hits(&answer).len(), 2, "an archived session is still found");
}

/// The model finds prior work through `session_search`, a reader of its
/// own folder that never asks (another project's sessions
/// stay out); a deny rule hides it from the request and refuses a call.
#[test]
fn the_session_search_tool_answers_the_model_and_a_deny_rule_hides_it() {
    let old = fixture_id();
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_stream(
                "s1",
                "session_search",
                &json!({"query": "obsidian migration"}),
            ));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("found it"));
    });
    let elsewhere = fixture_id();
    let server = start(&mock.base_url(), "", |_| {});
    let cwd = tempfile::tempdir().unwrap();
    let id = server.create(Some(cwd.path()));
    // A session of this folder (as the server spells it) and one of another.
    let own_cwd = server.row(&id).unwrap()["cwd"]
        .as_str()
        .unwrap()
        .to_string();
    write_log(
        &server.runs(),
        &old,
        &own_cwd,
        None,
        None,
        &[("user", json!({"text": "plan the obsidian migration"}))],
    );
    write_log(
        &server.runs(),
        &elsewhere,
        "/work/other-project",
        None,
        None,
        &[("user", json!({"text": "the obsidian migration secret"}))],
    );
    let (status, _) = server.post(
        &format!("/sessions/{id}/turns"),
        &json!({"text": "what did we do?"}),
    );
    assert_eq!(status, 202);
    server.row_until(&id, |r| r["running"] == false && r["turns"] == 1);
    let items = server.items(&id);
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "s1")
        .unwrap_or_else(|| panic!("no result: {items:?}"));
    assert_eq!(result["data"]["is_error"], false, "{result}");
    let content = result["data"]["content"].to_string();
    assert!(content.contains(&old), "{content}");
    assert!(
        !content.contains(&elsewhere),
        "another project's sessions are not read unasked: {content}"
    );
    assert!(
        !items.iter().any(|i| i["item"] == "approval.needed"),
        "a reader never asks: {items:?}"
    );

    // Under a deny rule: absent from the request, and a call is refused.
    let denied = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(denied.path().join(".claude")).unwrap();
    std::fs::write(
        denied.path().join(".claude").join("settings.json"),
        json!({"permissions": {"deny": ["session_search"]}}).to_string(),
    )
    .unwrap();
    let mock2 = MockServer::start();
    let offered = mock2.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                let body = body_text(req);
                !body.contains("\"role\":\"tool\"") && body.contains("session_search")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("should not be asked"));
    });
    mock2.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_stream(
                "s2",
                "session_search",
                &json!({"query": "obsidian"}),
            ));
    });
    mock2.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("refused"));
    });
    let server2 = start(&mock2.base_url(), "", |_| {});
    let id = server2.create(Some(denied.path()));
    let (status, _) = server2.post(&format!("/sessions/{id}/turns"), &json!({"text": "search"}));
    assert_eq!(status, 202);
    server2.row_until(&id, |r| r["running"] == false && r["turns"] == 1);
    assert_eq!(offered.calls(), 0, "a denied tool is never offered");
    let items = server2.items(&id);
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "s2")
        .unwrap_or_else(|| panic!("no result: {items:?}"));
    assert_eq!(result["data"]["is_error"], true, "{result}");
}

#[test]
fn archive_and_pin_are_flags_beside_the_log_never_log_items() {
    let a = fixture_id();
    let server = server_with(|runs| {
        write_log(
            runs,
            &a,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "hello"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000003"}),
                ),
            ],
        )
    });
    let before = server.items(&a);
    let row = server.row(&a).expect("listed");
    assert_eq!(row["archived"], false);
    assert_eq!(row["pinned"], false);

    let (status, answer) = server.post(&format!("/sessions/{a}/pin"), &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer, json!({"id": a, "archived": false, "pinned": true}));
    // Idempotent.
    let (status, answer) = server.post_raw(&format!("/sessions/{a}/pin"), "");
    assert_eq!((status, answer["pinned"].clone()), (200, json!(true)));
    assert_eq!(server.row(&a).unwrap()["pinned"], true);

    let (status, answer) = server.post(&format!("/sessions/{a}/archive"), &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["archived"], true);
    assert!(server.row(&a).is_none(), "the default list hides it");
    let (status, rows) = server.get("/sessions?archived=true");
    assert_eq!(status, 200);
    let archived: Vec<&Value> = rows.as_array().unwrap().iter().collect();
    assert_eq!(archived.len(), 1, "{rows}");
    assert_eq!(archived[0]["id"], a.as_str());
    assert_eq!(archived[0]["pinned"], true);
    let (status, _) = server.get("/sessions?archived=maybe");
    assert_eq!(status, 400);

    let flags: Value = serde_json::from_str(
        &std::fs::read_to_string(server.runs().join(&a).join("flags.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(flags["archived"], true);
    assert_eq!(flags["pinned"], true);
    assert_eq!(server.items(&a), before, "no log item was written");

    let (status, answer) = server.post(&format!("/sessions/{a}/unarchive"), &json!({}));
    assert_eq!((status, answer["archived"].clone()), (200, json!(false)));
    let (status, answer) = server.post(&format!("/sessions/{a}/unpin"), &json!({}));
    assert_eq!((status, answer["pinned"].clone()), (200, json!(false)));
    let row = server.row(&a).expect("listed again");
    assert_eq!(
        (row["archived"].clone(), row["pinned"].clone()),
        (json!(false), json!(false))
    );

    for verb in ["archive", "unarchive", "pin", "unpin", "read", "continue"] {
        let (status, _) = server.post(
            &format!("/sessions/{}/{verb}", fixture_id()),
            &json!({"seq": 1}),
        );
        assert_eq!(status, 404, "{verb}");
    }
}

#[test]
fn flags_survive_a_restart() {
    let a = fixture_id();
    let server = server_with(|runs| {
        write_log(
            runs,
            &a,
            "/work/alpha",
            None,
            None,
            &[("user", json!({"text": "hi"}))],
        )
    });
    server.post(&format!("/sessions/{a}/pin"), &json!({}));
    server.post(&format!("/sessions/{a}/archive"), &json!({}));
    let home = server.home().to_path_buf();
    let copy = tempfile::tempdir().unwrap();
    copy_dir(&home.join("runs"), &copy.path().join("runs"));
    drop(server);
    let again = start("http://127.0.0.1:1", "", |home| {
        copy_dir(&copy.path().join("runs"), &home.join("runs"));
    });
    let (_, rows) = again.get("/sessions?archived=true");
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == a.as_str())
        .cloned()
        .expect("still archived");
    assert_eq!(row["pinned"], true);
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_turn_done_or_an_approval_reads_unread_until_a_client_reads_it() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("done"));
    });
    let old = fixture_id();
    let server = start(&mock.base_url(), "", |home| {
        write_log(
            &home.join("runs"),
            &old,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "from before"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000003"}),
                ),
            ],
        )
    });
    // A session with no read mark reads unread once a turn
    // ended after it was made (its header's `started_at`, 1700000000 here).
    assert_eq!(
        server.row(&old).unwrap()["unread"],
        true,
        "a session with no mark and a later end reads unread"
    );
    let (status, answer) = server.post(&format!("/sessions/{old}/read"), &json!({"seq": 3}));
    assert_eq!((status, answer["unread"].clone()), (200, json!(false)));
    let id = server.create(None);
    assert_eq!(
        server.row(&id).unwrap()["unread"],
        false,
        "nothing to read yet"
    );
    let (status, _) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "go"}));
    assert_eq!(status, 202);
    let row = server.row_until(&id, |r| r["running"] == false && r["turns"] == 1);
    assert_eq!(row["unread"], true, "{row}");
    let last = server
        .items(&id)
        .iter()
        .filter_map(|i| i["seq"].as_u64())
        .max()
        .unwrap();
    let done = server
        .items(&id)
        .iter()
        .find(|i| i["item"] == "turn.done")
        .and_then(|i| i["seq"].as_u64())
        .unwrap();
    // Read short of the turn's end: still unread.
    let (status, answer) = server.post(&format!("/sessions/{id}/read"), &json!({"seq": done - 1}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["unread"], true);
    // Read to it: read, for every client.
    let (status, answer) = server.post(&format!("/sessions/{id}/read"), &json!({"seq": done}));
    assert_eq!((status, answer["unread"].clone()), (200, json!(false)));
    assert_eq!(server.row(&id).unwrap()["unread"], false);
    // An older client's smaller seq never makes it unread again.
    let (_, answer) = server.post(&format!("/sessions/{id}/read"), &json!({"seq": 1}));
    assert_eq!(answer["read"], done);
    assert_eq!(answer["unread"], false);
    // Past the log's end reads as its last seq.
    let (_, answer) = server.post(&format!("/sessions/{id}/read"), &json!({"seq": 99_999}));
    assert_eq!(answer["read"], last);
    for bad in [
        json!({}),
        json!({"seq": -1}),
        json!({"seq": "4"}),
        json!({"seq": 1.5}),
    ] {
        let (status, _) = server.post(&format!("/sessions/{id}/read"), &bad);
        assert_eq!(status, 400, "{bad}");
    }
    let (status, _) = server.post_raw(&format!("/sessions/{id}/read"), "{not json");
    assert_eq!(status, 400);
    // The next turn's end is unread again.
    let (status, _) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "again"}));
    assert_eq!(status, 202);
    let row = server.row_until(&id, |r| r["running"] == false && r["turns"] == 2);
    assert_eq!(row["unread"], true, "{row}");
}

#[test]
fn usage_folds_by_model_skill_agent_and_mcp_server() {
    let (id, child, grandchild) = (fixture_id(), fixture_id(), fixture_id());
    let usage = |input: u64, output: u64, read: u64, write: u64, cost: f64| json!({"input": input, "output": output, "cache_read": read, "cache_write": write, "reasoning": 0, "cost_usd": cost});
    let server = server_with(|runs| {
        write_log(
            runs,
            &id,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "one"})),
                (
                    "route",
                    json!({"provider": "anthropic", "model": "claude-a", "skipped": []}),
                ),
                (
                    "tool.call",
                    json!({"id": "k1", "name": "skill", "input": {"skill": "deploy"}}),
                ),
                (
                    "tool.call",
                    json!({"id": "m1", "name": "mcp__github__list_issues", "input": {}}),
                ),
                ("usage", usage(100, 10, 300, 100, 0.5)),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000010"}),
                ),
                ("user", json!({"text": "two"})),
                (
                    "route",
                    json!({"provider": "anthropic", "model": "claude-b", "skipped": []}),
                ),
                (
                    "tool.call",
                    json!({"id": "k2", "name": "Skill", "input": {"skill": "review"}, "delegated": true}),
                ),
                ("usage", usage(50, 5, 0, 0, 0.25)),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1700000020"}),
                ),
                (
                    "usage",
                    json!({"input": 7, "output": 1, "cache_read": 0, "cache_write": 0, "reasoning": 0, "cost_usd": 0.01, "kind": "handoff"}),
                ),
            ],
        );
        write_log(
            runs,
            &child,
            "/work/alpha",
            Some(&id),
            Some("scout"),
            &[("usage", usage(20, 2, 0, 0, 0.1))],
        );
        write_log(
            runs,
            &grandchild,
            "/work/alpha",
            Some(&child),
            None,
            &[("usage", usage(30, 3, 0, 0, 0.2))],
        );
    });
    let (status, u) = server.get(&format!("/sessions/{id}/usage"));
    assert_eq!(status, 200, "{u}");
    assert_eq!(u["total"]["input"], 157);
    assert_eq!(u["total"]["output"], 16);
    assert_eq!(u["total"]["cache_read"], 300);
    assert_eq!(u["total"]["cache_write"], 100);
    assert_eq!(u["total"]["turns"], 3);
    // 300 * 100 / (157 + 300 + 100), floored.
    assert_eq!(u["total"]["cache_hit"], 53);
    let row = |list: &str, key: &str, name: Value| -> Value {
        u[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r[key] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no {list} row {name}: {u}"))
    };
    assert_eq!(row("by_model", "model", json!("claude-a"))["input"], 100);
    assert_eq!(row("by_model", "model", json!("claude-b"))["input"], 50);
    assert_eq!(row("by_model", "model", Value::Null)["input"], 7);
    assert_eq!(row("by_skill", "skill", json!("deploy"))["output"], 10);
    assert_eq!(row("by_skill", "skill", json!("review"))["output"], 5);
    assert_eq!(
        row("by_mcp_server", "server", json!("github"))["cache_read"],
        300
    );
    assert_eq!(u["by_mcp_server"].as_array().unwrap().len(), 1);
    let scout = row("by_agent", "agent", json!("scout"));
    assert_eq!(
        (scout["input"].clone(), scout["sessions"].clone()),
        (json!(20), json!(1))
    );
    let general = row("by_agent", "agent", json!("general-purpose"));
    assert_eq!(general["input"], 30);
    let cost = u["by_model"][0]["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.5).abs() < 1e-9, "most tokens first: {u}");
    let (status, _) = server.get(&format!("/sessions/{}/usage", fixture_id()));
    assert_eq!(status, 404);
}

/// A search of every project is no reader, so it parks on
/// an approval before it reads anything, and an allow runs it.
#[test]
fn a_search_of_every_project_asks_first() {
    let other = fixture_id();
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_stream(
                "w1",
                "session_search",
                &json!({"query": "credentials", "project": "all"}),
            ));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_text(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("done"));
    });
    let server = start(&mock.base_url(), "", |home| {
        write_log(
            &home.join("runs"),
            &other,
            "/work/elsewhere",
            None,
            None,
            &[("user", json!({"text": "rotate the credentials"}))],
        );
    });
    let cwd = tempfile::tempdir().unwrap();
    let id = server.create(Some(cwd.path()));
    let (status, _) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "look"}));
    assert_eq!(status, 202);
    // `awaiting` flips a moment before `state` does, so the
    // wait is for one row read that holds both; reading `state` off the
    // first row with `awaiting` set failed about 1 run in 15.
    server.row_until(&id, |r| r["awaiting"] == true && r["state"] == "awaiting");
    let items = server.items(&id);
    let ask = items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .expect("it asks");
    assert_eq!(ask["data"]["name"], "session_search");
    assert!(
        !items
            .iter()
            .any(|i| i["item"] == "tool.result" && i["data"]["id"] == "w1"),
        "nothing read before the answer"
    );
    // A remember on it is not kept, or every later search
    // of every project would run unasked.
    let (status, _) = server.post(
        &format!("/sessions/{id}/decisions"),
        &json!({"turn": "", "tool_call_id": "w1", "allow": true, "remember": true}),
    );
    assert_eq!(status, 204);
    server.row_until(&id, |r| {
        r["running"] == false && r["awaiting"] == false && r["turns"] == 1
    });
    let items = server.items(&id);
    let decision = items
        .iter()
        .find(|i| i["item"] == "decision")
        .expect("a decision");
    assert_eq!(decision["data"]["remember"], false, "{decision}");
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "w1")
        .unwrap_or_else(|| panic!("no result: {items:?}"));
    assert!(
        result["data"]["content"].to_string().contains(&other),
        "{result}"
    );
}

/// No mark and only ends older than the log's header (a
/// copy) read as read; an unanswered ask reads unread whatever a client
/// posted.
#[test]
fn an_unanswered_ask_stays_unread_and_an_older_copy_reads_as_read() {
    let (copy, asking) = (fixture_id(), fixture_id());
    let server = server_with(|runs| {
        write_log(
            runs,
            &copy,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "copied"})),
                (
                    "turn.done",
                    json!({"stop": {"type": "end_turn"}, "ts": "1600000000"}),
                ),
            ],
        );
        write_log(
            runs,
            &asking,
            "/work/alpha",
            None,
            None,
            &[
                ("user", json!({"text": "edit it"})),
                (
                    "approval.needed",
                    json!({"approval_id": "a", "tool_call_id": "c1", "name": "apply_patch", "input": {}}),
                ),
            ],
        );
    });
    assert_eq!(server.row(&copy).unwrap()["unread"], false);
    assert_eq!(server.row(&asking).unwrap()["unread"], true);
    let (status, answer) = server.post(&format!("/sessions/{asking}/read"), &json!({"seq": 99}));
    assert_eq!(status, 200);
    assert_eq!(answer["unread"], true, "a read mark never clears an ask");
}

/// A session past the index cap is searched from its first
/// kept item, and the route names that seq.
#[test]
fn a_long_session_names_the_first_seq_it_still_indexes() {
    let long = fixture_id();
    let items: Vec<(&str, Value)> = (0..60_000u64)
        .map(|k| ("user", json!({"text": format!("w{k}a w{k}b w{k}c w{k}d")})))
        .collect();
    let server = server_with(|runs| write_log(runs, &long, "/work/alpha", None, None, &items));
    let (status, answer) = server.get("/search?q=w59999a");
    assert_eq!(status, 200, "{answer}");
    assert_eq!(hits(&answer).len(), 1, "the newest is found");
    let oldest = answer["oldest_indexed"][&long]
        .as_u64()
        .expect("the cap dropped items");
    assert!(oldest > 2, "{answer}");
    let (_, answer) = server.get("/search?q=w0a");
    assert!(hits(&answer).is_empty(), "the oldest is gone: {answer}");
}

/// A session that spent nothing reads zeros, no cache share
/// and empty folds, through the route.
#[test]
fn usage_of_a_session_that_spent_nothing_reads_zeros() {
    let id = fixture_id();
    let server = server_with(|runs| {
        write_log(
            runs,
            &id,
            "/work/alpha",
            None,
            None,
            &[("user", json!({"text": "hi"}))],
        )
    });
    let (status, u) = server.get(&format!("/sessions/{id}/usage"));
    assert_eq!(status, 200, "{u}");
    assert_eq!(u["total"]["input"], 0);
    assert_eq!(u["total"]["turns"], 0);
    assert_eq!(u["total"]["cost_usd"], Value::Null);
    assert_eq!(u["total"]["cache_hit"], Value::Null);
    for list in ["by_model", "by_skill", "by_agent", "by_mcp_server"] {
        assert_eq!(u[list], json!([]), "{list}");
    }
}

/// The model's side of a turn that searches every project for `query`:
/// the call first, then a short answer once its result is in; and, when
/// `judge` is set, the auto mode classifier allowing it.
fn every_project_turn(mock: &MockServer, call_id: &'static str, judge: bool) {
    let judged = |req: &HttpMockRequest| body_text(req).contains("permission classifier");
    if judge {
        mock.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(judged);
            then.status(200).json_body(json!({
                "choices": [{"message": {"role": "assistant", "content": "{\"verdict\": \"allow\", \"reason\": \"the user asked for it\"}"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            }));
        });
    }
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                !judged(req) && !body_text(req).contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_stream(
                call_id,
                "session_search",
                &json!({"query": "credentials", "project": "all"}),
            ));
    });
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                !judged(req) && body_text(req).contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_stream("done"));
    });
}

/// Runs one turn of `id` (in `mode` when given) to its end and answers its
/// items, asserting it never asked and its search answered.
fn runs_unasked(server: &Server, id: &str, mode: Option<&str>, call_id: &str) -> Vec<Value> {
    let mut body = json!({"text": "look"});
    if let Some(mode) = mode {
        body["mode"] = json!(mode);
    }
    let (status, answer) = server.post(&format!("/sessions/{id}/turns"), &body);
    assert_eq!(status, 202, "{answer}");
    server.row_until(id, |r| r["running"] == false && r["turns"] == 1);
    let items = server.items(id);
    assert!(
        !items.iter().any(|i| i["item"] == "approval.needed"),
        "it asked: {items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["item"] == "tool.result" && i["data"]["id"] == call_id),
        "no result: {items:?}"
    );
    items
}

/// Where the user let it, a search of every project runs
/// with no card: auto mode's classifier allowing it, and a PreToolUse
/// hook answering allow.
#[test]
fn a_search_of_every_project_runs_when_the_classifier_or_a_hook_allows_it() {
    let mock = MockServer::start();
    every_project_turn(&mock, "w2", true);
    let classify = r#"
        [routes.classify]
        candidates = [{ provider = "local", model = "judge-model" }]
    "#;
    let server = start(&mock.base_url(), classify, |_| {});
    let cwd = tempfile::tempdir().unwrap();
    let id = server.create(Some(cwd.path()));
    let items = runs_unasked(&server, &id, Some("auto"), "w2");
    let judged = items
        .iter()
        .find(|i| i["item"] == "auto.decision")
        .expect("the classifier was asked");
    assert_eq!(judged["data"]["verdict"], "allow");

    let hooked = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(hooked.path().join(".claude")).unwrap();
    let allow = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
    }})
    .to_string();
    std::fs::write(
        hooked.path().join(".claude").join("settings.json"),
        json!({"hooks": {"PreToolUse": [{
            "matcher": "session_search",
            "hooks": [{"type": "command", "command": format!("echo '{allow}'")}],
        }]}})
        .to_string(),
    )
    .unwrap();
    let id = server.create(Some(hooked.path()));
    runs_unasked(&server, &id, None, "w2");
}

/// A child agent's search reads its own tree whatever it
/// names, so its `project: "all"` asks nothing.
#[test]
fn a_childs_search_of_every_project_asks_nothing() {
    let mock = MockServer::start();
    every_project_turn(&mock, "w3", false);
    let (parent, child) = (fixture_id(), fixture_id());
    let cwd = tempfile::tempdir().unwrap();
    let folder = cwd.path().to_string_lossy().into_owned();
    let server = start(&mock.base_url(), "", |home| {
        let runs = home.join("runs");
        write_log(&runs, &parent, &folder, None, None, &[]);
        write_log(&runs, &child, &folder, Some(&parent), None, &[]);
    });
    runs_unasked(&server, &child, None, "w3");
}

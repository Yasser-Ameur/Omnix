//! `omnix run --output stream-json|json|text` through the
//! fixture provider (the `local` provider on an httpmock server). A stream
//! line is the run log's own `{item, data, seq}`, printed as it is logged.

use std::process::Command;

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

fn body(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

/// A home whose default route is the fixture provider.
fn home_for(base_url: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#
        ),
    )
    .unwrap();
    home
}

/// Answers a plain request with `text` and the given usage, streamed or
/// not as the request asks.
fn answering(mock: &MockServer, text: &str) {
    let text = text.to_string();
    let streamed = text.clone();
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body(req).contains("\"stream\":true"));
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
        }));
    });
    mock.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body(req).contains("\"stream\":true"));
        let chunk1 = json!({"choices":[{"delta":{"content":streamed}}]});
        let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
        let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4}});
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(format!(
                "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n"
            ));
    });
}

fn run(home: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(omnix_bin())
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", home)
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run the omnix binary");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn lines(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l:?}")))
        .collect()
}

#[test]
fn stream_json_prints_each_log_item_as_a_line_with_its_seq() {
    let mock = MockServer::start();
    answering(&mock, "hello there");
    let home = home_for(&mock.base_url());
    let (code, stdout, stderr) = run(
        home.path(),
        home.path(),
        &["run", "--output", "stream-json", "say hi"],
    );
    assert_eq!(code, 0, "{stderr}");
    let items = lines(&stdout);
    let kinds: Vec<&str> = items.iter().filter_map(|i| i["item"].as_str()).collect();
    assert_eq!(
        kinds,
        ["user", "route", "assistant", "usage", "end"],
        "{stdout}"
    );
    assert_eq!(items[0]["data"], json!({"text": "say hi"}));
    assert_eq!(items[4]["data"], json!({"status": "done"}));
    for (n, item) in items.iter().enumerate() {
        assert_eq!(item["seq"], n as u64 + 1, "{item}");
        assert!(item["data"].is_object(), "{item}");
    }
    assert_eq!(items[2]["data"]["content"][0]["text"], "hello there");
    // The lines are the log's own items, as the log holds them.
    let run_dir = std::fs::read_dir(home.path().join("runs"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.path().join("log.jsonl").is_file())
        .unwrap()
        .path();
    let logged: Vec<Value> = std::fs::read_to_string(run_dir.join("log.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("item").is_some())
        .collect();
    assert_eq!(logged, items);
}

#[test]
fn stream_json_with_tools_prints_each_item_as_the_loop_logs_it() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body(req).contains("\"role\":\"tool\""));
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "r1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"notes.txt\"}"}}
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2}
        }));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body(req).contains("\"role\":\"tool\""));
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "it says hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 9, "completion_tokens": 3}
        }));
    });
    let home = home_for(&mock.base_url());
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("notes.txt"), "hi\n").unwrap();
    let (code, stdout, stderr) = run(
        home.path(),
        cwd.path(),
        &[
            "run",
            "--tools",
            "--output",
            "stream-json",
            "read notes.txt",
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    let items = lines(&stdout);
    let kinds: Vec<&str> = items.iter().filter_map(|i| i["item"].as_str()).collect();
    let at = |k: &str| {
        kinds
            .iter()
            .position(|x| *x == k)
            .unwrap_or_else(|| panic!("no {k}: {kinds:?}"))
    };
    assert!(at("tool.call") < at("tool.result"), "{kinds:?}");
    let seqs: Vec<u64> = items.iter().map(|i| i["seq"].as_u64().unwrap()).collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(seqs, sorted, "printed in seq order, none twice");
    assert_eq!(seqs[0], 1);
    let last = items.last().unwrap();
    assert_eq!(last["item"], "end", "a stream always ends on its end");
    assert_eq!(last["data"]["status"], "done");
}

#[test]
fn output_json_prints_the_turn_usage_cost_and_text_once() {
    let mock = MockServer::start();
    answering(&mock, "final words");
    let home = home_for(&mock.base_url());
    let (code, stdout, stderr) = run(
        home.path(),
        home.path(),
        &["run", "--output", "json", "say hi"],
    );
    assert_eq!(code, 0, "{stderr}");
    let printed = lines(&stdout);
    assert_eq!(printed.len(), 1, "{stdout}");
    let out = &printed[0];
    assert_eq!(out["text"], "final words");
    assert_eq!(out["usage"]["input"], 12);
    assert_eq!(out["usage"]["output"], 4);
    assert_eq!(out["cost"], 0.0, "local bills nothing: {out}");
    let turn = out["turn"].as_str().unwrap();
    assert!(
        home.path()
            .join("runs")
            .join(turn)
            .join("log.jsonl")
            .is_file()
    );
    let mut keys: Vec<&str> = out
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["cost", "status", "text", "turn", "usage"]);
    assert_eq!(out["status"], "done");

    let (code, stdout, _) = run(
        home.path(),
        home.path(),
        &["run", "--output", "text", "say hi"],
    );
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), "final words");
    let (code, _, stderr) = run(home.path(), home.path(), &["run", "--output", "yaml", "x"]);
    assert_eq!(code, 2, "clap refuses an unknown output: {stderr}");
}

/// A run that fails before any answer still answers in the
/// shape asked, its status and reason said, and exits 1.
#[test]
fn a_failed_run_answers_its_status_and_error_and_exits_1() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(400)
            .json_body(json!({"error": {"message": "the model is not loaded"}}));
    });
    let home = home_for(&mock.base_url());
    let (code, stdout, _) = run(home.path(), home.path(), &["run", "--output", "json", "x"]);
    assert_eq!(code, 1, "{stdout}");
    let printed = lines(&stdout);
    assert_eq!(printed.len(), 1, "{stdout}");
    assert_eq!(printed[0]["status"], "error");
    assert!(
        printed[0]["error"].as_str().unwrap().contains("not loaded"),
        "{stdout}"
    );
    assert_eq!(printed[0]["text"], "");

    let (code, stdout, _) = run(
        home.path(),
        home.path(),
        &["run", "--output", "stream-json", "x"],
    );
    assert_eq!(code, 1, "{stdout}");
    let items = lines(&stdout);
    let last = items.last().expect("an end line");
    assert_eq!(last["item"], "end", "{stdout}");
    assert_eq!(last["data"]["status"], "error");
    assert!(last["data"]["error"].is_string());
}

/// A `--tools` run the route's budget stops says `budget`
/// and exits 1, in both shapes.
#[test]
fn a_budget_stop_says_budget_and_exits_1() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200).json_body(json!({
            "content": [{"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "notes.txt"}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 400000, "output_tokens": 5}
        }));
    });
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.anthropic]
            base_url = "{}"

            [routes.default]
            budget_usd = 0.05
            candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
            "#,
            mock.base_url()
        ),
    )
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("notes.txt"), "hi\n").unwrap();
    for (output, check) in [("json", 0), ("stream-json", 1), ("text", 2)] {
        let out = Command::new(omnix_bin())
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", home.path())
            .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
            .current_dir(cwd.path())
            .args(["run", "--tools", "--output", output, "read notes.txt"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{output}: {stdout} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Text mode exits 1 on a spent budget too.
        if check == 2 {
            continue;
        }
        let printed = lines(&stdout);
        let end = if check == 0 {
            printed[0].clone()
        } else {
            printed.last().unwrap()["data"].clone()
        };
        assert_eq!(end["status"], "budget", "{output}: {stdout}");
    }
}

/// A `--tools` run on the anthropic fixture whose first step reports
/// 600,000 input tokens, under `config`'s route.
fn tools_run(config: &str, base_url: &str) -> (i32, String) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        config.replace("BASE", base_url),
    )
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("notes.txt"), "hi\n").unwrap();
    let out = Command::new(omnix_bin())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .current_dir(cwd.path())
        .args(["run", "--tools", "--output", "json", "read notes.txt"])
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// A route that sets no `budget_usd` caps a `--tools` run
/// at $1.00, where it once ran uncapped: 600,000 input tokens at $2 per
/// million spend $1.20 on the first step.
#[test]
fn a_tools_run_whose_route_sets_no_budget_stops_at_one_dollar() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200).json_body(json!({
            "content": [{"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "notes.txt"}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 600000, "output_tokens": 5}
        }));
    });
    let config = r#"
        [providers.anthropic]
        base_url = "BASE"

        [routes.default]
        candidates = [{ provider = "anthropic", model = "claude-sonnet-5" }]
    "#;
    let (code, stdout) = tools_run(config, &mock.base_url());
    assert_eq!(code, 1, "{stdout}");
    assert_eq!(lines(&stdout)[0]["status"], "budget", "{stdout}");
}

/// A prompt hook that blocks the run, and a run that fails
/// before it starts, still answer in the shape asked: the JSON line, and
/// the stream's `end`.
#[test]
fn a_blocked_prompt_and_an_early_failure_still_answer_their_line() {
    let mock = MockServer::start();
    answering(&mock, "never");
    let home = home_for(&mock.base_url());
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude").join("settings.json"),
        json!({"hooks": {"UserPromptSubmit": [{"hooks": [
            {"type": "command", "command": "echo no prompts today 1>&2; exit 2"}
        ]}]}})
        .to_string(),
    )
    .unwrap();
    for tools in [false, true] {
        let mut args = vec!["run", "--output", "json"];
        if tools {
            args.push("--tools");
        }
        args.push("x");
        let (code, stdout, stderr) = run(home.path(), home.path(), &args);
        assert_eq!(code, 1, "tools {tools}: {stdout} {stderr}");
        let printed = lines(&stdout);
        assert_eq!(printed.len(), 1, "tools {tools}: {stdout}");
        assert_eq!(printed[0]["status"], "halted", "tools {tools}: {stdout}");
        assert!(
            printed[0]["error"]
                .as_str()
                .unwrap()
                .contains("no prompts today"),
            "tools {tools}: {stdout}"
        );
        let mut args = vec!["run", "--output", "stream-json"];
        if tools {
            args.push("--tools");
        }
        args.push("x");
        let (_, stdout, _) = run(home.path(), home.path(), &args);
        let last = lines(&stdout).last().cloned().expect("an end line");
        assert_eq!(last["item"], "end", "tools {tools}: {stdout}");
        assert_eq!(last["data"]["status"], "halted");
    }

    let bare = home_for(&mock.base_url());
    let (code, stdout, _) = run(
        bare.path(),
        bare.path(),
        &["run", "--output", "json", "--schema", "missing.json", "x"],
    );
    assert_eq!(code, 1, "{stdout}");
    let printed = lines(&stdout);
    assert_eq!(printed.len(), 1, "{stdout}");
    assert_eq!(printed[0]["status"], "error");
    assert!(
        printed[0]["error"]
            .as_str()
            .unwrap()
            .contains("missing.json"),
        "{stdout}"
    );
}

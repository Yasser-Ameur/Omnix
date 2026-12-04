//! End to end: `run` against a mock Anthropic server through the real
//! `omnix` library, with `OMNIX_HOME` pointed at a temp dir, then `runs`
//! reading back the log `run` wrote. Drives the binary as a subprocess so
//! the test exercises the same clap parsing and process exit codes a real
//! invocation does.

use std::process::Command;

use httpmock::MockServer;
use serde_json::json;

fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

fn write_config(home: &std::path::Path, anthropic_base_url: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"
            [providers.anthropic]
            base_url = "{anthropic_base_url}"

            [routes.default]
            candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
            "#
        ),
    )
    .unwrap();
}

#[test]
fn a_run_against_a_mock_server_prints_the_answer_and_writes_a_log_runs_can_read() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/messages");
        then.status(200).json_body(json!({
            "content": [{"type": "text", "text": "hello from the mock"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }));
    });

    let home = std::env::temp_dir().join(format!("omnix-app-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    write_config(&home, &server.base_url());

    let run_output = Command::new(omnix_bin())
        .env("OMNIX_HOME", &home)
        .env_remove("OMNIX_ANTHROPIC_API_KEY")
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .args(["run", "say hi"])
        .output()
        .expect("run the omnix binary");
    assert!(
        run_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_output.stderr)
    );
    let stdout = String::from_utf8_lossy(&run_output.stdout);
    assert_eq!(stdout.trim(), "hello from the mock");
    let run = std::fs::read_dir(home.join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let log = std::fs::read_to_string(run.path().join("log.jsonl")).unwrap();
    let user: serde_json::Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
    assert_eq!(
        (user["item"].as_str(), user["data"]["text"].as_str()),
        (Some("user"), Some("say hi")),
        "the prompt is the log's first item: {log}"
    );
    let stderr = String::from_utf8_lossy(&run_output.stderr);
    assert!(
        stderr.contains("cost:"),
        "stderr carries usage and cost: {stderr}"
    );

    let runs_output = Command::new(omnix_bin())
        .env("OMNIX_HOME", &home)
        .args(["runs"])
        .output()
        .expect("run omnix runs");
    assert!(runs_output.status.success());
    let runs_stdout = String::from_utf8_lossy(&runs_output.stdout);
    assert!(
        runs_stdout.contains("default") && runs_stdout.contains("claude-sonnet-5"),
        "omnix runs lists the run just written: {runs_stdout}"
    );
    // The row's last field is its start as an RFC 3339 UTC time, not a raw
    // epoch, and its cost a dollar figure, `free` or `unpriced`, never `?`.
    let row: Vec<&str> = runs_stdout.lines().next().unwrap().split('\t').collect();
    assert_eq!(row.len(), 5, "{runs_stdout}");
    assert!(
        row[3].starts_with('$') || row[3] == "free" || row[3] == "unpriced",
        "{runs_stdout}"
    );
    assert!(
        row[4].len() == 20 && row[4].ends_with('Z') && row[4].as_bytes()[10] == b'T',
        "{runs_stdout}"
    );

    std::fs::remove_dir_all(&home).ok();
}

/// `omnix run --tools` against a stand-in local server: the tools the
/// model is offered (printed with `--nocapture`; the four file tools, no
/// `run_command`), and a log that carries,
/// besides the prompt, the messages and the tool call, the route that
/// answered and the run's token usage, which `omnix runs` and `--replay`
/// price from; the replay reads the file again and matches.
#[test]
fn a_tool_run_offers_its_tools_and_logs_its_route_and_usage() {
    use std::sync::{Arc, Mutex};
    let server = MockServer::start();
    let offered: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = offered.clone();
    let tool_turn = server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |r| {
                let b: serde_json::Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                let fresh = !b["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "tool");
                if fresh {
                    let mut names: Vec<String> = b["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                        .collect();
                    names.sort();
                    *record.lock().unwrap() = names;
                }
                fresh
            });
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\": \"notes.txt\"}"}}
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 8}
        }));
    });
    let answer = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .body_includes("\"role\":\"tool\"");
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "It says hello."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 140, "completion_tokens": 8}
        }));
    });

    let home = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("notes.txt"), "hello").unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "qwen3:8b" }}]
            "#,
            server.base_url()
        ),
    )
    .unwrap();
    let out = Command::new(omnix_bin())
        .current_dir(cwd.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .args(["run", "--tools", "What does notes.txt say?"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    tool_turn.assert();
    answer.assert();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cost: free\n") || stderr.contains("cost: free\r\n"),
        "{stderr}"
    );
    let names = offered.lock().unwrap().clone();
    println!("omnix run --tools offers: {}", names.join(" "));
    assert_eq!(
        names,
        ["apply_patch", "grep_files", "list_dir", "read_file"]
    );

    let runs = home.path().join("runs");
    let run = std::fs::read_dir(&runs).unwrap().next().unwrap().unwrap();
    let log = std::fs::read_to_string(run.path().join("log.jsonl")).unwrap();
    let kinds: Vec<String> = log
        .lines()
        .skip(1)
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["item"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    println!("log items: {}", kinds.join(" "));
    assert_eq!(
        kinds,
        [
            "user",
            "assistant",
            "tool.call",
            "tool.result",
            "assistant",
            "route",
            "usage",
            "end"
        ]
    );
    let items: Vec<serde_json::Value> = log
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(items[0]["data"]["text"], "What does notes.txt say?");
    let route = &items[5]["data"];
    assert_eq!(
        (route["provider"].as_str(), route["model"].as_str()),
        (Some("local"), Some("qwen3:8b"))
    );
    let usage = &items[6]["data"];
    assert_eq!(usage["input"], 240);
    assert_eq!(usage["output"], 16);
    assert!(usage["started_at"].is_i64(), "{usage}");

    let id = run.file_name().into_string().unwrap();
    let replay = Command::new(omnix_bin())
        .current_dir(cwd.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .args(["runs", &id, "--replay"])
        .output()
        .unwrap();
    assert!(replay.status.success());
    let lines = String::from_utf8_lossy(&replay.stdout);
    assert_eq!(
        lines.lines().collect::<Vec<_>>(),
        ["read_file: matched", "turn 1: free"],
        "{lines}"
    );
}

/// A text mode tool run the provider fails says why in plain words and
/// exits 1.
#[test]
fn a_text_tool_run_that_stops_on_an_error_says_why_and_exits_1() {
    let server = httpmock::MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(400)
            .json_body(json!({"error": {"message": "the model refused the request"}}));
    });
    let home = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "qwen3:8b" }}]
            "#,
            server.base_url()
        ),
    )
    .unwrap();
    let out = Command::new(omnix_bin())
        .current_dir(cwd.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .args(["run", "--tools", "hello"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("stopped: error: "), "{stderr}");
    assert!(!stderr.contains("Error(\""), "{stderr}");
}

#[test]
fn no_candidate_for_an_unknown_capability_with_no_default_route_exits_2() {
    let home = std::env::temp_dir().join(format!("omnix-app-no-candidate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    // A config with no routes at all: `default` never resolves either.
    std::fs::write(home.join("config.toml"), "[routes]\n").unwrap();

    let output = Command::new(omnix_bin())
        .env("OMNIX_HOME", &home)
        .args(["run", "--capability", "nope", "hello"])
        .output()
        .expect("run the omnix binary");
    assert_eq!(output.status.code(), Some(2));
    std::fs::remove_dir_all(&home).ok();
}

/// On an empty home, `--version`, `-V`, `--help`, `-h` and `help` print
/// what they were asked for and nothing on stderr: the first run notice is
/// for a line that does work.
#[test]
fn version_and_help_on_an_empty_home_print_no_first_run_notice() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["--version"][..], &["-V"], &["--help"], &["-h"], &["help"]] {
        let out = Command::new(omnix_bin())
            .env("OMNIX_HOME", home.path())
            .args(args)
            .output()
            .expect("run omnix");
        assert!(out.status.success(), "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{args:?}");
        assert!(!out.stdout.is_empty(), "{args:?}");
    }
}

/// Help names the binary `omnix` on every platform, `omnix.exe` never.
#[test]
fn help_names_the_binary_omnix() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["run", "--help"]] {
        let out = Command::new(omnix_bin())
            .env("OMNIX_HOME", home.path())
            .args(args)
            .output()
            .unwrap();
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(help.contains("Usage: omnix "), "{args:?}: {help}");
        assert!(!help.contains("omnix.exe"), "{args:?}: {help}");
    }
}

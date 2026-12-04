//! `omnix run`'s hooks and flags against the real binary and
//! the fixture provider (the `local` provider on an httpmock server, or the
//! `anthropic` one for a `--tools` run): StopFailure on an API error in
//! both paths, and `--settings <file>` as one more settings source.

use std::path::Path;
use std::process::Command;

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

mod sessions_support;

fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

/// Runs `omnix <args>` with `home` as both homes, in `cwd`.
fn run(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(omnix_bin())
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", home)
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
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

/// `path` as a hook command line takes it.
fn slashed(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The user's settings with one `event` hook copying its input to `out`.
fn copying_hook(home: &Path, event: &str, out: &Path) {
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude").join("settings.json"),
        json!({"hooks": {event: [{"hooks": [
            {"type": "command", "command": format!("cat > \"{}\"", slashed(out))}
        ]}]}})
        .to_string(),
    )
    .unwrap();
}

/// StopFailure fires for a plain `omnix run` and a `--tools` one that end
/// on the provider's 400, with Claude Code's `error_type` and the message,
/// as a server turn fires it.
#[test]
fn a_failed_run_fires_stop_failure_on_both_paths() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST);
        then.status(400)
            .json_body(json!({"error": {"message": "the model is not loaded"}}));
    });
    for (provider, tools) in [("local", false), ("anthropic", true)] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                r#"
                [providers.{provider}]
                base_url = "{}"

                [routes.default]
                candidates = [{{ provider = "{provider}", model = "test-model" }}]
                "#,
                mock.base_url()
            ),
        )
        .unwrap();
        let out = home.path().join("failure.json");
        copying_hook(home.path(), "StopFailure", &out);
        let mut args = vec!["run"];
        if tools {
            args.push("--tools");
        }
        args.push("x");
        let (_, _, stderr) = run(home.path(), home.path(), &args);
        let input: Value = serde_json::from_str(
            &std::fs::read_to_string(&out)
                .unwrap_or_else(|e| panic!("tools {tools}: no StopFailure ({e}): {stderr}")),
        )
        .unwrap();
        assert_eq!(input["hook_event_name"], "StopFailure", "tools {tools}");
        assert_eq!(
            input["error_type"], "invalid_request",
            "tools {tools}: {input}"
        );
        assert!(
            input["error_message"]
                .as_str()
                .is_some_and(|m| m.contains("not loaded")),
            "tools {tools}: {input}"
        );
    }
}

/// Answers a chat completion, streamed or not, with `SAW-READ` when the
/// request offers `read_file` and `NO-READ` when it does not.
fn answering_by_tools(mock: &MockServer) {
    for (offers, text) in [(true, "SAW-READ"), (false, "NO-READ")] {
        for stream in [false, true] {
            mock.mock(move |when, then| {
                when.method(httpmock::Method::POST)
                    .path("/v1/chat/completions")
                    .is_true(move |req: &HttpMockRequest| {
                        let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                        body.contains("\"read_file\"") == offers
                            && body.contains("\"stream\":true") == stream
                            && !body.contains("READ-NOW")
                    });
                if stream {
                    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
                    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
                    let chunk3 =
                        json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(format!(
                            "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n"
                        ));
                } else {
                    then.status(200).json_body(json!({
                        "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }));
                }
            });
        }
    }
}

/// `disableAllHooks` in the `--settings` file turns a
/// user hook off for that run, as Claude Code's hooks doc gives it; the
/// same run without the flag fires the hook.
#[test]
fn disable_all_hooks_in_the_settings_file_turns_a_user_hook_off() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST);
        then.status(400)
            .json_body(json!({"error": {"message": "the model is not loaded"}}));
    });
    let home = local_home(&mock.base_url());
    let out = home.path().join("failure.json");
    copying_hook(home.path(), "StopFailure", &out);
    let off = tempfile::tempdir().unwrap();
    let file = off.path().join("off.json");
    std::fs::write(&file, r#"{"disableAllHooks": true}"#).unwrap();

    run(
        home.path(),
        home.path(),
        &["run", "--settings", &file.display().to_string(), "x"],
    );
    assert!(
        !out.exists(),
        "the flag file's disableAllHooks left a user hook on"
    );
    run(home.path(), home.path(), &["run", "x"]);
    assert!(out.exists(), "without the flag the hook fires");
}

/// A home whose default route is the fixture provider.
fn local_home(base_url: &str) -> tempfile::TempDir {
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

/// A settings file denying Read, in a folder of its own, outside every
/// folder the loader reads on its own.
fn deny_read_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deny.json");
    std::fs::write(&file, r#"{"permissions": {"deny": ["Read"]}}"#).unwrap();
    (dir, file)
}

/// `omnix run --tools --settings <file>`: a deny rule in that file alone
/// hides the tool it names, as a project's would; without the flag the
/// tool is offered, and a flag naming no file, or one that does not parse,
/// stops the run before it starts.
#[test]
fn a_deny_rule_in_the_settings_file_alone_binds_omnix_run() {
    let mock = MockServer::start();
    answering_by_tools(&mock);
    let home = local_home(&mock.base_url());
    let cwd = tempfile::tempdir().unwrap();
    let (_kept, file) = deny_read_file();
    let file = file.display().to_string();

    let (code, stdout, stderr) = run(home.path(), cwd.path(), &["run", "--tools", "look"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("SAW-READ"), "{stdout}");

    let (code, stdout, stderr) = run(
        home.path(),
        cwd.path(),
        &["run", "--tools", "--settings", &file, "look"],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("NO-READ"), "{stdout}");

    let (code, _, stderr) = run(
        home.path(),
        cwd.path(),
        &["run", "--tools", "--settings", "no-such.json", "look"],
    );
    assert_ne!(code, 0);
    assert!(stderr.contains("--settings"), "{stderr}");

    // A file that does not parse stops it too.
    let bad = cwd.path().join("bad.json");
    std::fs::write(&bad, "{ not json").unwrap();
    let (code, stdout, stderr) = run(
        home.path(),
        cwd.path(),
        &[
            "run",
            "--tools",
            "--settings",
            &bad.display().to_string(),
            "look",
        ],
    );
    assert_ne!(code, 0, "{stdout}");
    assert!(stderr.contains("does not parse"), "{stderr}");

    // Claude Code's inline JSON form is named as
    // such, never read as a missing file under the cwd.
    let (code, _, stderr) = run(
        home.path(),
        cwd.path(),
        &[
            "run",
            "--tools",
            "--settings",
            r#"{"permissions": {}}"#,
            "look",
        ],
    );
    assert_ne!(code, 0);
    assert!(
        stderr.contains("--settings takes a file path, not inline JSON"),
        "{stderr}"
    );
}

/// `omnix serve --settings <file>`: `GET /settings` lists the file as its
/// `flag` level between local and managed, and a deny rule in it alone
/// hides the tool from a session's turn.
#[test]
fn a_deny_rule_in_the_settings_file_alone_binds_every_session_of_serve() {
    let mock = MockServer::start();
    answering_by_tools(&mock);
    let home = local_home(&mock.base_url());
    let user = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let (_kept, file) = deny_read_file();
    let child = Command::new(omnix_bin())
        .args(["serve", "--port", "0", "--settings"])
        .arg(&file)
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (port, token) = boot(home.path());
    let server = sessions_support::Server {
        child,
        home,
        port,
        token,
    };
    let folder = cwd.path().display().to_string().replace('\\', "/");

    let (status, levels) = server.get(&format!("/settings?cwd={folder}"));
    assert_eq!(status, 200, "{levels}");
    let scopes: Vec<&str> = levels["levels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["scope"].as_str())
        .collect();
    let flag = scopes
        .iter()
        .position(|s| *s == "flag")
        .expect("a flag level");
    assert_eq!(scopes[..flag], ["user", "project", "local"], "{scopes:?}");
    assert!(
        scopes[flag + 1..].iter().all(|s| *s == "managed"),
        "{scopes:?}"
    );
    let level = &levels["levels"][flag];
    assert_eq!(level["permissions"]["deny"], json!(["Read"]), "{level}");
    assert_eq!(level["exists"], true);

    let (status, created) = server.post(
        "/sessions",
        &json!({"capability": "default", "cwd": folder}),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, _) = server.post(&format!("/sessions/{id}/turns"), &json!({"text": "look"}));
    assert_eq!(status, 202);
    server.row_until(&id, |r| r["running"] == false && r["turns"] == 1);
    let reply = server
        .items(&id)
        .into_iter()
        .filter(|i| i["item"] == "assistant")
        .map(|i| i["data"].to_string())
        .collect::<String>();
    assert!(reply.contains("NO-READ"), "{reply}");

    // The file gone after start (a tmp cleaner, a
    // rename on save) refuses the settings, never reads as no rules.
    // The session stays governed (the file still counts as present), so
    // under the refusal even a read waits for approval.
    std::fs::remove_file(&file).unwrap();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                String::from_utf8_lossy(&req.body().to_vec()).contains("READ-NOW")
            });
        let call = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"r1","function":{"name":"read_file","arguments":"{\"path\":\"x.txt\"}"}}]}}]});
        let end = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(format!(
                "data: {call}\n\ndata: {end}\n\ndata: {usage}\n\ndata: [DONE]\n\n"
            ));
    });
    std::fs::write(cwd.path().join("x.txt"), "hello").unwrap();
    let (status, _) = server.post(
        &format!("/sessions/{id}/turns"),
        &json!({"text": "READ-NOW"}),
    );
    assert_eq!(status, 202);
    server.row_until(&id, |r| r["awaiting"] == true);
    assert!(
        !server
            .items(&id)
            .iter()
            .any(|i| i["item"] == "tool.result" && i["data"]["id"] == "r1"),
        "a read ran unasked under the refusal"
    );
    let refused = server.items(&id).into_iter().find(|i| {
        i["item"] == "error"
            && i["data"]["kind"] == "settings"
            && i["data"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("refused") && m.contains("deny.json"))
    });
    assert!(refused.is_some(), "a vanished --settings file is a refusal");
    let (_, levels) = server.get(&format!("/settings?cwd={folder}"));
    assert!(
        levels["errors"].to_string().contains("deny.json"),
        "{levels}"
    );
}

/// The port and token a booting `omnix serve` writes to its home.
fn boot(home: &Path) -> (u16, String) {
    let path = home.join("serve.json");
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
            && let (Some(port), Some(token)) = (v["port"].as_u64(), v["token"].as_str())
        {
            return (port as u16, token.to_string());
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "omnix serve never wrote {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `omnix run --settings <file>` on a `claude_code` route hands the CLI the
/// same file (`--settings <file>`), so its rules bind the route that runs
/// the CLI as they bind the own loop; with no flag the CLI gets none.
#[cfg(unix)]
#[test]
fn the_settings_file_reaches_the_claude_cli_on_its_route() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let args = home.path().join("args.txt");
    let claude = home.path().join("fake_claude.sh");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\n[ -n \"$DRY_RUN\" ] && exit 0\nprintf '%s\\n' \"$@\" > '{}'\necho '{}'\n",
            args.display(),
            json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok",
                   "session_id": "s", "usage": {"input_tokens": 1, "output_tokens": 1}}),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A sibling test that forked while the script was open for writing
    // makes a spawn fail with ETXTBSY until its child execs: a bounded dry
    // run waits that out, as `claude_code.rs`'s scripted fakes do.
    for _ in 0..50 {
        match Command::new(&claude).env("DRY_RUN", "1").status() {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => break,
        }
    }
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
            claude.display()
        ),
    )
    .unwrap();
    let (_kept, file) = deny_read_file();

    let (code, _, stderr) = run(home.path(), home.path(), &["run", "x"]);
    assert_eq!(code, 0, "{stderr}");
    let sent = std::fs::read_to_string(&args).unwrap();
    assert!(!sent.lines().any(|l| l == "--settings"), "{sent}");

    let flag = file.display().to_string();
    let (code, _, stderr) = run(home.path(), home.path(), &["run", "--settings", &flag, "x"]);
    assert_eq!(code, 0, "{stderr}");
    let sent: Vec<String> = std::fs::read_to_string(&args)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let at = sent
        .iter()
        .position(|l| l == "--settings")
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert_eq!(sent[at + 1], flag);
}

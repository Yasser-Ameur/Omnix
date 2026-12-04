//! A command that prints a stored key or
//! token never delivers it to the model or the run folder. Each test serves
//! one turn through `omnix serve` on the fixture provider and has the
//! command print a secret.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

const KEY: &str = "sk-test-0123456789";

fn body(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

/// Every file under `dir` that holds `needle`.
fn holding(dir: &std::path::Path, needle: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if std::fs::read(&path)
                .unwrap_or_default()
                .windows(needle.len())
                .any(|w| w == needle.as_bytes())
            {
                found.push(path);
            }
        }
    }
    found
}

struct ServerGuard(Child);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(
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
    // The bound only guards a hang; a loaded machine answers well inside it.
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// One served turn that runs `command` in a folder holding `files`, under a
/// server whose environment holds `env` and whose config.toml ends with
/// `config_tail`. Returns the home and the session's items; the model's
/// second request must have carried `[masked]` and none of `secret`.
fn turn(
    config_tail: &str,
    env: &[(&str, &str)],
    files: &[(&str, &str)],
    command: &str,
    secret: &str,
) -> (tempfile::TempDir, Value) {
    let mock = MockServer::start();
    let input = json!({"command": ["sh", "-c", command]});
    let c1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"r1","function":{"name":"run_command","arguments":""}}]}}]});
    let c2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let c3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let c4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    let call_sse = format!(
        "data: {c1}

data: {c2}

data: {c3}

data: {c4}

data: [DONE]

"
    );
    let d1 = json!({"choices":[{"delta":{"content":"done"}}]});
    let d2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let text_sse = format!(
        "data: {d1}

data: {d2}

data: {c4}

data: [DONE]

"
    );
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(call_sse.clone());
    });
    // The model's second request must carry the mask and not the secret.
    let needle = secret.to_string();
    let seen = mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let b = body(req);
                b.contains("\"role\":\"tool\"") && b.contains("[masked]") && !b.contains(&needle)
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse.clone());
    });
    let (home, user, cwd) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]

            {}
            "#,
            mock.base_url(),
            config_tail
        ),
    )
    .unwrap();
    for (name, text) in files {
        std::fs::write(cwd.path().join(name), text).unwrap();
    }
    let mut server = Command::new(env!("CARGO_BIN_EXE_omnix"));
    server
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .env("OMNIX_TRUST_ALL", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (name, value) in env {
        server.env(name, value);
    }
    let _guard = ServerGuard(server.spawn().unwrap());
    let started = Instant::now();
    let boot: Value = loop {
        if let Ok(text) = std::fs::read_to_string(home.path().join("serve.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break v;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no boot file");
        std::thread::sleep(Duration::from_millis(20));
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], boot["port"].as_u64().unwrap() as u16));
    let token = boot["token"].as_str().unwrap();
    let (status, created) = call(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default", "cwd": cwd.path(), "tools": ["run_command"]})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, _) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&json!({"text": "print the key", "mode": "bypassPermissions"})),
    );
    assert_eq!(status, 202);
    let started = Instant::now();
    let items = loop {
        let (_, items) = call(addr, "GET", &format!("/sessions/{id}"), token, None);
        if items
            .as_array()
            .is_some_and(|a| a.iter().any(|i| i["item"] == "turn.done"))
        {
            break items;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{items}");
        std::thread::sleep(Duration::from_millis(30));
    };
    let shown = items.to_string();
    assert!(seen.calls() > 0, "{}", &shown[..shown.len().min(3000)]);
    assert!(!shown.contains(secret), "the session carried the secret");
    // The config is where the user keeps a token; everything else is ours.
    let mut leaks = holding(home.path(), secret);
    leaks.retain(|p| p.file_name().is_none_or(|n| n != "config.toml"));
    assert!(leaks.is_empty(), "the run folder holds it: {leaks:?}");
    (home, items)
}

fn result_of(items: &Value) -> String {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item"] == "tool.result")
        .unwrap()
        .to_string()
}

#[test]
fn an_echoed_key_reaches_neither_the_model_nor_the_log_nor_the_spill() {
    // Prints the key, then enough lines that the output is cut and spilled.
    let command = "echo $OMNIX_DEEPSEEK_API_KEY; seq 1 6000; echo $OMNIX_DEEPSEEK_API_KEY";
    let (home, items) = turn(
        "[tools]
env_allow = [\"OMNIX_DEEPSEEK_API_KEY\"]",
        &[("OMNIX_DEEPSEEK_API_KEY", KEY)],
        &[],
        command,
        KEY,
    );
    assert!(result_of(&items).contains("[masked]"));
    // The spill exists and carries the mask in the key's place.
    let spills = holding(
        &home.path().join("runs"),
        "[masked]
1
2
",
    );
    assert!(!spills.is_empty(), "no spilled file with the mask");
}

/// The registry's plumbing, with no key in the environment at all: the only
/// secret is a `[providers.claude_code.env]` token in config.toml, printed
/// from a file; the base URL beside it is no secret and prints as it is.
#[test]
fn a_token_in_the_config_is_masked_and_its_neighbour_is_not() {
    let token = "sk-ant-oat01-config-0042";
    let config = format!(
        "[providers.claude_code.env]
CLAUDE_CODE_OAUTH_TOKEN = \"{token}\"
ANTHROPIC_BASE_URL = \"http://gateway.invalid/v1\""
    );
    let (_home, items) = turn(
        &config,
        &[],
        &[
            ("token.txt", token),
            ("url.txt", "http://gateway.invalid/v1"),
        ],
        "cat token.txt; echo; cat url.txt",
        token,
    );
    let result = result_of(&items);
    assert!(result.contains("[masked]"), "{result}");
    assert!(result.contains("http://gateway.invalid/v1"), "{result}");
}

/// One served turn on a route whose provider runs the fake CLI `body` (a
/// shell script), and the session's items once it is done. The home must
/// hold the key nowhere but in the script.
fn cli_turn(provider: &str, body: &str) -> Value {
    use std::os::unix::fs::PermissionsExt;
    let (home, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let script = home.path().join("fake_cli.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.{provider}]
            binary = "{}"

            [routes.default]
            candidates = [{{ provider = "{provider}", model = "cli-test" }}]
            "#,
            script.display()
        ),
    )
    .unwrap();
    let _guard = ServerGuard(
        Command::new(env!("CARGO_BIN_EXE_omnix"))
            .args(["serve", "--port", "0"])
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user.path())
            .env("OMNIX_DEEPSEEK_API_KEY", KEY)
            .env("OMNIX_TRUST_ALL", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let boot: Value = loop {
        if let Ok(text) = std::fs::read_to_string(home.path().join("serve.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break v;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no boot file");
        std::thread::sleep(Duration::from_millis(20));
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], boot["port"].as_u64().unwrap() as u16));
    let token = boot["token"].as_str().unwrap();
    let (status, created) = call(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default"})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, _) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&json!({"text": "run env"})),
    );
    assert_eq!(status, 202);
    let started = Instant::now();
    let items = loop {
        let (_, items) = call(addr, "GET", &format!("/sessions/{id}"), token, None);
        if items
            .as_array()
            .is_some_and(|a| a.iter().any(|i| i["item"] == "turn.done"))
        {
            break items;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{items}");
        std::thread::sleep(Duration::from_millis(30));
    };
    let shown = items.to_string();
    assert!(shown.contains("KEY=[masked] end"), "{shown}");
    assert!(!shown.contains(KEY), "the session carried the key");
    let mut leaks = holding(home.path(), KEY);
    leaks.retain(|p| p.file_name().is_none_or(|n| n != "fake_cli.sh"));
    assert!(leaks.is_empty(), "the home holds the key: {leaks:?}");
    items
}

/// A vendor CLI's own tool result (a `claude` Bash step) carries the key
/// back: the item logged for it holds `[masked]`, never the key.
#[test]
fn a_delegated_result_holding_the_key_is_masked_in_the_log() {
    cli_turn(
        "claude_code",
        &format!(
            r#"IFS= read -r line
printf '{{"type":"system","subtype":"init","session_id":"cli-1"}}\n'
printf '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"b1","name":"Bash","input":{{"command":"env"}}}}]}}}}\n'
printf '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"b1","content":"KEY={KEY} end"}}]}}}}\n'
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}\n'
"#
        ),
    );
}

/// Codex reports a finished command with no `item.started` before it, and
/// the call then carries the whole completed item as its input,
/// `aggregated_output` with it: the key is masked there too.
#[test]
fn a_codex_item_completed_alone_carries_no_key_into_the_log() {
    let items = cli_turn(
        "codex",
        &format!(
            r#"printf '{{"type":"thread.started","thread_id":"thread-1"}}\n'
printf '{{"type":"item.completed","item":{{"id":"item_1","type":"command_execution","command":"env","exit_code":0,"status":"completed","aggregated_output":"KEY={KEY} end"}}}}\n'
printf '{{"type":"item.completed","item":{{"type":"agent_message","text":"ok"}}}}\n'
printf '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}\n'
"#
        ),
    );
    let call = items
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item"] == "tool.call")
        .unwrap();
    assert!(call.to_string().contains("[masked]"), "{call}");
}

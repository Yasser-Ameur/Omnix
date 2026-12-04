//! Presets (`docs/omnix.md` 4.10's `GET /presets` row):
//! `[presets.<name>]` in `config.toml`, `GET /presets`, and `preset` on
//! `POST /sessions/{id}/turns` resolved to the turn's model and effort,
//! an explicit `model` or `effort` winning, 400 for an unknown name.
//! Driven through the real `omnix serve` binary against a fake `local`
//! provider, as `serve.rs` drives it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::MockServer;
use serde_json::{Value, json};

struct ServerGuard {
    child: Child,
    _home: tempfile::TempDir,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `omnix serve --port 0` on a fresh home whose `default` route has two
/// `local` candidates and three presets, one of them for another
/// capability.
fn start(local_base_url: &str) -> (ServerGuard, SocketAddr, String) {
    static USER_HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let user_home = USER_HOME.get_or_init(|| tempfile::tempdir().unwrap());
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [
                {{ provider = "local", model = "model-a" }},
                {{ provider = "local", model = "model-b", effort = "low" }},
            ]

            [presets.fast]
            model = "model-a"
            effort = "low"

            [presets.deep]
            model = "model-b"
            effort = "high"
            capability = "default"

            [presets.Zed]
            model = "model-a"

            [presets.review]
            model = "model-b"
            capability = "review"
            "#
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_omnix"));
    command
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    command.env("OMNIX_SANDBOX", "unconfined");
    let child = command.spawn().unwrap();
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
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "omnix serve never wrote serve.json"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let guard = ServerGuard { child, _home: home };
    (guard, SocketAddr::from(([127, 0, 0, 1], port)), token)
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

fn new_session(addr: SocketAddr, token: &str) -> String {
    let (status, body) = call(
        addr,
        "POST",
        "/sessions",
        token,
        Some(&json!({"capability": "default"})),
    );
    assert_eq!(status, 200, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// The `route` item of a session's one turn, once that turn is done.
fn route_of_turn(addr: SocketAddr, id: &str, token: &str) -> Value {
    let started = Instant::now();
    loop {
        let (_, items) = call(addr, "GET", &format!("/sessions/{id}"), token, None);
        let items = items.as_array().cloned().unwrap_or_default();
        if items.iter().any(|i| i["item"] == "turn.done") {
            let route = items.iter().find(|i| i["item"] == "route");
            return route.expect("a route item")["data"].clone();
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the turn never ended"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn fake_provider() -> MockServer {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/v1/chat/completions");
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
    });
    server
}

fn turn(addr: SocketAddr, token: &str, body: Value) -> (String, u16, Value) {
    let id = new_session(addr, token);
    let (status, answer) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        token,
        Some(&body),
    );
    (id, status, answer)
}

#[test]
fn get_presets_lists_every_preset_by_name_with_nulls_for_what_is_unset() {
    let provider = fake_provider();
    let (_guard, addr, token) = start(&provider.base_url());
    let (status, body) = call(addr, "GET", "/presets", &token, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({"presets": [
            {"name": "deep", "model": "model-b", "effort": "high", "capability": "default"},
            {"name": "fast", "model": "model-a", "effort": "low", "capability": null},
            {"name": "review", "model": "model-b", "effort": null, "capability": "review"},
            {"name": "Zed", "model": "model-a", "effort": null, "capability": null},
        ]})
    );
}

#[test]
fn a_turn_with_a_preset_runs_on_its_model_and_effort() {
    let provider = fake_provider();
    let (_guard, addr, token) = start(&provider.base_url());
    let (id, status, body) = turn(addr, &token, json!({"text": "hello", "preset": "deep"}));
    assert_eq!(status, 202, "{body}");
    let route = route_of_turn(addr, &id, &token);
    assert_eq!(
        (route["model"].clone(), route["effort"].clone()),
        (json!("model-b"), json!("high")),
        "{route}"
    );
}

#[test]
fn an_explicit_model_or_effort_wins_over_the_presets() {
    let provider = fake_provider();
    let (_guard, addr, token) = start(&provider.base_url());
    let (id, status, body) = turn(
        addr,
        &token,
        json!({"text": "a", "preset": "deep", "effort": "medium"}),
    );
    assert_eq!(status, 202, "{body}");
    let route = route_of_turn(addr, &id, &token);
    assert_eq!(
        (route["model"].clone(), route["effort"].clone()),
        (json!("model-b"), json!("medium")),
        "{route}"
    );

    let (id, status, body) = turn(
        addr,
        &token,
        json!({"text": "b", "preset": "deep", "model": "model-a"}),
    );
    assert_eq!(status, 202, "{body}");
    let route = route_of_turn(addr, &id, &token);
    assert_eq!(
        (route["model"].clone(), route["effort"].clone()),
        (json!("model-a"), json!("high")),
        "{route}"
    );
}

#[test]
fn an_unknown_preset_is_a_400_naming_the_known_ones_and_leaves_the_session_free() {
    let provider = fake_provider();
    let (_guard, addr, token) = start(&provider.base_url());
    let (id, status, body) = turn(addr, &token, json!({"text": "hello", "preset": "nope"}));
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"],
        "unknown preset `nope`; known: deep, fast, review, Zed"
    );

    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        &token,
        Some(&json!({"text": "x", "preset": 3})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "preset must be a string");

    // Another capability's preset is refused for this session.
    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        &token,
        Some(&json!({"text": "x", "preset": "review"})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"],
        "preset `review` is for the review route, not this session's default"
    );

    // None of them marked the session busy.
    let (status, body) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        &token,
        Some(&json!({"text": "x", "preset": "fast"})),
    );
    assert_eq!(status, 202, "{body}");
    let route = route_of_turn(addr, &id, &token);
    assert_eq!(route["model"], "model-a", "{route}");
}

/// The preset's capability is checked against the session's own, read
/// from its log: a `review` session takes the `review` preset and refuses
/// the `default` one, naming `review`, which a fallback to `default`
/// could not.
#[test]
fn a_preset_is_checked_against_the_sessions_own_capability() {
    let provider = fake_provider();
    let (_guard, addr, token) = start(&provider.base_url());
    let (status, body) = call(
        addr,
        "POST",
        "/sessions",
        &token,
        Some(&json!({"capability": "review"})),
    );
    assert_eq!(status, 200, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let turns = format!("/sessions/{id}/turns");
    let (status, body) = call(
        addr,
        "POST",
        &turns,
        &token,
        Some(&json!({"text": "x", "preset": "deep"})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"],
        "preset `deep` is for the default route, not this session's review"
    );
    let (status, body) = call(
        addr,
        "POST",
        &turns,
        &token,
        Some(&json!({"text": "x", "preset": "review"})),
    );
    assert_eq!(status, 202, "{body}");
    assert_eq!(route_of_turn(addr, &id, &token)["model"], "model-b");
}

//! The deepseek provider through the real `omnix serve`: a server whose key for
//! `deepseek` comes from `OMNIX_DEEPSEEK_API_KEY` registers the provider,
//! lists it in `GET /health`, offers its efforts in `GET /routes`, and runs
//! a turn on `deepseek/deepseek-v4-pro` against a scripted HTTP server,
//! under the route's `minimal` tool profile.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use httpmock::MockServer;
use serde_json::{Value, json};

struct ServerGuard {
    child: Child,
    _home: tempfile::TempDir,
    _user: tempfile::TempDir,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(config: &str) -> (ServerGuard, SocketAddr, String) {
    let home = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user.path())
        .env("OMNIX_DEEPSEEK_API_KEY", "sk-scripted")
        .env("OMNIX_TRUST_ALL", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let path = home.path().join("serve.json");
    let started = Instant::now();
    let boot: Value = loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            break v;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no boot file");
        std::thread::sleep(Duration::from_millis(20));
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], boot["port"].as_u64().unwrap() as u16));
    let token = boot["token"].as_str().unwrap().to_string();
    (
        ServerGuard {
            child,
            _home: home,
            _user: user,
        },
        addr,
        token,
    )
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

#[test]
fn a_deepseek_route_registers_lists_its_efforts_and_runs_a_turn_on_the_minimal_tools() {
    let deepseek = MockServer::start();
    let turn = deepseek.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/chat/completions")
            .header("authorization", "Bearer sk-scripted")
            .is_true(|r| {
                let b: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                let names: Vec<&str> = b["tools"]
                    .as_array()
                    .map(|t| {
                        t.iter()
                            .filter_map(|t| t["function"]["name"].as_str())
                            .collect()
                    })
                    .unwrap_or_default();
                b["model"] == "deepseek-v4-pro"
                    && b["thinking"]["type"] == "enabled"
                    && b["reasoning_effort"] == "high"
                    && names.contains(&"apply_patch")
                    && names
                        .iter()
                        .all(|n| ["run_command", "apply_patch"].contains(n))
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"short\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":100,\"prompt_cache_hit_tokens\":600,\"prompt_cache_miss_tokens\":400}}\n\n",
                "data: [DONE]\n\n",
            ));
    });
    let config = format!(
        r#"
        [providers.deepseek]
        base_url = "{}"

        [providers.local]
        base_url = "http://127.0.0.1:1"

        [routes.default]
        candidates = [
          {{ provider = "deepseek", model = "deepseek-v4-pro", effort = "high" }},
          {{ provider = "local", model = "m" }},
        ]

        [tools.profiles]
        default = "minimal"
        "#,
        deepseek.base_url()
    );
    let (_guard, addr, token) = start(&config);

    let (status, health) = call(addr, "GET", "/health", "", None);
    assert_eq!(status, 200);
    assert!(
        health["providers"]
            .as_array()
            .unwrap()
            .contains(&json!("deepseek")),
        "{health}"
    );

    let (_, routes) = call(addr, "GET", "/routes", &token, None);
    let candidate = &routes[0]["candidates"][0];
    assert_eq!(candidate["provider"], "deepseek");
    assert_eq!(candidate["efforts"], json!(["low", "high", "max"]));

    let (_, account) = call(addr, "GET", "/account", &token, None);
    let row = account["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "deepseek")
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(row["kind"], "api", "{account}");

    let (status, created) = call(
        addr,
        "POST",
        "/sessions",
        &token,
        Some(&json!({"capability": "default"})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, _) = call(
        addr,
        "POST",
        &format!("/sessions/{id}/turns"),
        &token,
        Some(&json!({"text": "hi"})),
    );
    assert_eq!(status, 202);
    let started = Instant::now();
    let items = loop {
        let (_, items) = call(addr, "GET", &format!("/sessions/{id}"), &token, None);
        if items
            .as_array()
            .is_some_and(|a| a.iter().any(|i| i["item"] == "turn.done"))
        {
            break items;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "{items}");
        std::thread::sleep(Duration::from_millis(30));
    };
    turn.assert();
    let items = items.as_array().unwrap();
    assert!(items.iter().any(|i| i["item"] == "reasoning"), "{items:?}");
    let usage = items.iter().find(|i| i["item"] == "usage").unwrap();
    assert_eq!(usage["data"]["input"], 400);
    assert_eq!(usage["data"]["cache_read"], 600);
    // 400 misses, 600 hits and 100 out, at the rate the clock implied when
    // the turn started, which the item logs.
    let started_at = usage["data"]["started_at"]
        .as_i64()
        .expect("started_at logged");
    let cost = usage["data"]["cost_usd"].as_f64().unwrap();
    let off = (400.0 * 0.66 + 600.0 * 0.022 + 100.0 * 1.98) / 1_000_000.0;
    let want = if omnix::prices::is_peak(started_at) {
        2.0 * off
    } else {
        off
    };
    assert!(
        (cost - want).abs() < 1e-9,
        "{cost} at {started_at}, want {want}"
    );
}

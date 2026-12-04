//! The plugin host, from the user's side (`docs/omnix.md` 4.17). Every test drives the real `omnix` binary,
//! built with the `hello` feature this target requires, which compiles in
//! the example plugin (`plugins/hello`, package `omnix-plugin-hello`); the
//! product build leaves it out. Run with `cargo test -p omnix-app
//! --Features hello --test plugins`.
//!
//! What `hello` must do, since these tests pin it:
//! - `GET /plugins/hello/greet?name=<n>` answers `{"greeting": "<g>, <n>"}`,
//!   `<g>` its `greeting` setting, `Hello` by default.
//! - `POST /plugins/hello/start {text, cwd?}` makes a session and starts a
//!   turn in it without waiting, answering `{session}`; `POST
//!   /plugins/hello/answer {session, turn?, tool_call_id, allow,
//!   remember?, note?}` calls the `Host`'s `decide`, answering 204 or a
//!   403 with the host's refusal.
//! - Settings through the host: `GET /plugins/{id}/settings` returns the
//!   object, `POST /plugins/{id}/settings` stores it under
//!   `<home>/plugins/<id>/settings.json`; `hello` refuses a non-string
//!   `greeting` with a 400.
//! - Tool `hello_echo {text}` returns `{echo: text}` and writes one
//!   `hello.echoed {text, id}` item into the calling session's log; the
//!   plugin declares that kind, listed as the row's `log_kinds`.
//! - Tool `hello_ask {text, session?, title?, tools?, cwd?, agent?,
//!   tool_scope?, model?, mode?}` drives the `Host`: makes a session with `tools`,
//!   `cwd`, `agent` and `tool_scope` (or takes `session`), renames it to
//!   `title`, starts a turn with `text` (on `model` and `mode` when given), blocks until
//!   the session is idle and returns `{session, idle, items}`; a host
//!   refusal is its error.
//! - Tools `hello_delete {session}` and `hello_abort {session}` call the
//!   `Host`'s `delete_session` and `abort_turn`, answering `{}`.
//! - Tool `hello_wait {session, after?, kinds?, timeout_ms?}` calls the
//!   `Host`'s `wait_item`: `{wait: "found", index, item}`, or `{wait}`
//!   reading `gone`, `timed_out` or `stopped`.
//! - Tool `hello_set_tools {session, tools, tool_scope?}` calls the `Host`'s
//!   `set_session_tools`, no `tool_scope` keeping the cap and `null`
//!   clearing it, answering `{}`.
//! - Tool `hello_set_agent {session, agent?}` calls the `Host`'s
//!   `set_session_agent`, no `agent` or `null` for none, answering `{}`.
//! - A background task writes `<home>/plugins/hello/heartbeat` when it starts
//!   and every second, and `<home>/plugins/hello/stopped` when it is stopped.
//! - UI bundle embedded in the crate: `manifest.json` (its `id` is `hello`),
//!   `plugin.js`, `plugin.css`, `assets/icon.svg`, `assets/smile.svg` and
//!   `assets/spark.svg`, served at `/plugins/hello/ui/<file>`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

/// How long a wait on a turn, a child process or a server runs before the
/// test fails as hung. Every wait returns as soon as its state shows, so
/// the bound only guards a hang; a loaded machine stays well inside it.
const HANG_GUARD: Duration = Duration::from_secs(120);

struct Server {
    child: Child,
    addr: SocketAddr,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn isolate_user_home() {
    static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
    // SAFETY: set before any server starts in this test process, never changed.
    unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    // Fixtures' project hooks run unasked (the test only escape).
    // SAFETY: as above.
    unsafe { std::env::set_var("OMNIX_TRUST_ALL", "1") };
}

fn write_config(home: &Path, local_base_url: &str) {
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local_base_url}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]
            "#
        ),
    )
    .unwrap();
}

/// Boots `omnix serve --port 0` on `home`, which outlives the server so a
/// restart on the same home reads what the first boot persisted.
fn serve(home: &Path) -> Server {
    serve_env(home, &[])
}

/// `serve` with extra environment, such as `TOKIO_WORKER_THREADS`.
fn serve_env(home: &Path, env: &[(&str, &str)]) -> Server {
    isolate_user_home();
    let _ = std::fs::remove_file(home.join("serve.json"));
    let child = Command::new(env!("CARGO_BIN_EXE_omnix"))
        .args(["serve", "--port", "0"])
        .env("OMNIX_HOME", home)
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let boot = wait_until(HANG_GUARD, "serve.json", || {
        let text = std::fs::read_to_string(home.join("serve.json")).ok()?;
        serde_json::from_str::<Value>(&text).ok()
    });
    Server {
        child,
        addr: SocketAddr::from(([127, 0, 0, 1], boot["port"].as_u64().unwrap() as u16)),
        token: boot["token"].as_str().unwrap().to_string(),
    }
}

fn wait_until<T>(limit: Duration, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = probe() {
            return v;
        }
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// One raw request; returns the status, the headers (names lowercased) and
/// the body as text.
fn request(addr: SocketAddr, raw: &[u8]) -> (u16, Vec<(String, String)>, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(HANG_GUARD)).unwrap();
    s.write_all(raw).unwrap();
    s.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    (status, headers, body.to_string())
}

fn get(s: &Server, path: &str) -> (u16, Vec<(String, String)>, String) {
    get_as(s.addr, path, &s.token)
}

fn get_as(addr: SocketAddr, path: &str, token: &str) -> (u16, Vec<(String, String)>, String) {
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    request(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: x\r\n{auth}\r\n").as_bytes(),
    )
}

fn post(s: &Server, path: &str, body: &Value) -> (u16, String) {
    let body = body.to_string();
    let raw = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        s.token,
        body.len(),
    );
    let (status, _, text) = request(s.addr, raw.as_bytes());
    (status, text)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn hello_row(s: &Server) -> Value {
    let (status, _, body) = get(s, "/plugins");
    assert_eq!(status, 200, "{body}");
    let rows: Value = serde_json::from_str(&body).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "hello")
        .cloned()
        .unwrap_or_else(|| panic!("no hello row in {body}"))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn hello_manifest() -> toml::Table {
    let text = std::fs::read_to_string(repo_root().join("plugins/hello/Cargo.toml")).unwrap();
    text.parse().unwrap()
}

fn new_session(s: &Server, cwd: &Path) -> String {
    let (status, body) = post(
        s,
        "/sessions",
        &json!({"capability": "default", "cwd": cwd.to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn log_items(s: &Server, id: &str) -> Vec<Value> {
    let (status, _, body) = get(s, &format!("/sessions/{id}"));
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn turn_done(s: &Server, id: &str, turns: usize) -> Vec<Value> {
    let items = wait_until(HANG_GUARD, "turn.done", || {
        let items = log_items(s, id);
        (items.iter().filter(|it| it["item"] == "turn.done").count() >= turns).then_some(items)
    });
    // `turn.done` is in the log a moment before the session stops running
    // (`docs/omnix.md` 4.10's `turn.done` row): a next turn
    // posted on the log alone could meet a 409.
    let (status, _, body) = get(s, &format!("/sessions/{id}/wait?until=idle&timeout=10"));
    assert_eq!(status, 200, "{body}");
    items
}

fn body_str(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(&req.body().to_vec()).into_owned()
}

fn tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let c1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
    let c2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let c3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let c4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: {c4}\n\ndata: [DONE]\n\n")
}

fn text_sse(text: &str) -> String {
    let c1 = json!({"choices":[{"delta":{"content":text}}]});
    let c2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let c3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n")
}

/// A fake provider that calls `hello_echo {text: "ping"}` once, then answers
/// `done` once the tool result is in the transcript.
fn echo_provider() -> MockServer {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("c1", "hello_echo", &json!({"text": "ping"})));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    mock
}

/// `omnix mcp` for one session, as the claude CLI spawns it.
struct Bridge {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bridge {
    fn start(s: &Server, home: &Path, session: &str) -> Bridge {
        let mut child = Command::new(env!("CARGO_BIN_EXE_omnix"))
            .args([
                "mcp",
                "--session",
                session,
                "--serve",
                &s.addr.port().to_string(),
            ])
            .env("OMNIX_HOME", home)
            .env("OMNIX_MCP_TOKEN", &s.token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut bridge = Bridge {
            child,
            stdin,
            stdout,
        };
        bridge.call(1, "initialize", json!({}));
        bridge
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut text = String::new();
            assert!(
                self.stdout.read_line(&mut text).unwrap() > 0,
                "bridge closed"
            );
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn tool_names(&mut self) -> Vec<String> {
        let reply = self.call(2, "tools/list", json!({}));
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }
}

#[test]
fn get_plugins_lists_hello_with_its_manifest_row() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let s = serve(home.path());

    let row = hello_row(&s);
    let manifest = hello_manifest();
    assert_eq!(row["name"], "Hello", "{row}");
    assert_eq!(
        row["version"].as_str(),
        manifest["package"]["version"].as_str(),
        "the row's version is the plugin crate's own: {row}"
    );
    assert!(
        !row["description"].as_str().unwrap_or("").is_empty(),
        "{row}"
    );
    assert_eq!(
        row["enabled"], true,
        "a compiled-in plugin starts enabled: {row}"
    );
    assert!(!row["ui"].is_null(), "hello ships a UI bundle: {row}");
    assert_eq!(row["log_kinds"], json!(["hello.echoed"]), "{row}");
}

#[test]
fn a_plugin_route_is_mounted_under_its_id_and_token_checked() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let s = serve(home.path());

    let (status, _, body) = get(&s, "/plugins/hello/greet?name=Ada");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["greeting"],
        "Hello, Ada"
    );

    for path in [
        "/plugins",
        "/plugins/hello/greet?name=Ada",
        "/plugins/hello/ui/plugin.js",
    ] {
        assert_eq!(get_as(s.addr, path, "").0, 401, "{path} without a token");
        assert_eq!(
            get_as(s.addr, path, "not-the-token").0,
            401,
            "{path} with a bad token"
        );
        let raw = format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\n\r\n",
            s.token
        );
        assert_eq!(
            request(s.addr, raw.as_bytes()).0,
            403,
            "{path} from a foreign origin"
        );
    }
    assert_eq!(
        get(&s, "/plugins/nope/greet").0,
        404,
        "an unknown plugin id"
    );
    assert_eq!(post(&s, "/plugins/nope/enable", &json!({})).0, 404);
    // The host's own 404s are bodiless, as every other route's are.
    for path in [
        "/plugins/nope/greet",
        "/plugins/hello/ui/missing.js",
        "/plugins/hello/enable",
    ] {
        let (status, headers, body) = get(&s, path);
        assert_eq!((status, body.as_str()), (404, ""), "{path}");
        assert_eq!(header(&headers, "content-type"), "", "{path}");
    }
}

#[test]
fn the_embedded_ui_bundle_is_served_with_content_types_and_no_traversal() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let s = serve(home.path());

    let (status, headers, body) = get(&s, "/plugins/hello/ui/manifest.json");
    assert_eq!(status, 200, "{body}");
    assert!(header(&headers, "content-type").starts_with("application/json"));
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["id"], "hello");

    for (file, kind) in [
        ("plugin.js", "javascript"),
        ("plugin.css", "text/css"),
        ("assets/icon.svg", "image/svg+xml"),
        ("assets/smile.svg", "image/svg+xml"),
        ("assets/spark.svg", "image/svg+xml"),
    ] {
        let (status, headers, body) = get(&s, &format!("/plugins/hello/ui/{file}"));
        assert_eq!(status, 200, "{file}: {body}");
        assert!(!body.is_empty(), "{file} is empty");
        let ct = header(&headers, "content-type");
        assert!(ct.contains(kind), "{file} served as {ct:?}");
    }

    // The bundle is embedded: a name it does not carry is absent, and no path
    // reaches the home (serve.json holds the token) or the disk.
    for path in [
        "/plugins/hello/ui/missing.js",
        "/plugins/hello/ui/../../../serve.json",
        "/plugins/hello/ui/..%2f..%2f..%2fserve.json",
        "/plugins/hello/ui/%2e%2e/%2e%2e/serve.json",
        "/plugins/hello/ui/assets/../../../Cargo.toml",
    ] {
        let (status, _, body) = get(&s, path);
        assert!(
            status == 404 || status == 400,
            "{path} answered {status}: {body}"
        );
        assert!(!body.contains(&s.token), "{path} leaked the token");
    }
}

#[test]
fn settings_are_validated_by_the_plugin_and_stored_under_its_home_folder() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let s = serve(home.path());

    assert_eq!(
        post(&s, "/plugins/hello/settings", &json!({"greeting": 7})).0,
        400
    );
    let (status, body) = post(&s, "/plugins/hello/settings", &json!({"greeting": "Hi"}));
    assert_eq!(status, 200, "{body}");

    let (status, _, body) = get(&s, "/plugins/hello/settings");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["greeting"],
        "Hi"
    );
    let stored = std::fs::read_to_string(home.path().join("plugins/hello/settings.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["greeting"],
        "Hi"
    );

    let (_, _, body) = get(&s, "/plugins/hello/greet?name=Ada");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["greeting"],
        "Hi, Ada",
        "the plugin reads its own setting"
    );
}

#[test]
fn a_plugin_tool_runs_in_the_own_loop_and_logs_its_declared_kind() {
    let provider = echo_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let id = new_session(&s, cwd.path());

    let (status, body) = post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "echo please", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202, "{body}");
    let items = turn_done(&s, &id, 1);

    let result = items
        .iter()
        .find(|it| it["item"] == "tool.result")
        .unwrap_or_else(|| panic!("no tool.result in {items:?}"));
    assert_eq!(result["data"]["is_error"], false, "{result}");
    assert!(
        result["data"]["content"].to_string().contains("ping"),
        "{result}"
    );
    let echoed = items
        .iter()
        .find(|it| it["item"] == "hello.echoed")
        .unwrap_or_else(|| panic!("the plugin's own item is missing: {items:?}"));
    assert_eq!(echoed["data"]["text"], "ping");
}

/// Rules and hooks match a plugin tool under its own name: a project deny
/// rule naming `hello_echo` refuses it even under bypassPermissions.
#[test]
fn a_deny_rule_names_a_plugin_tool_by_its_own_name() {
    let provider = echo_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"deny": ["hello_echo"]}}"#,
    )
    .unwrap();
    let id = new_session(&s, cwd.path());

    post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "echo please", "mode": "bypassPermissions"}),
    );
    let items = turn_done(&s, &id, 1);
    let result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert_eq!(result["data"]["is_error"], true, "{result}");
    assert!(
        !items.iter().any(|it| it["item"] == "hello.echoed"),
        "{items:?}"
    );
}

/// A project `PreToolUse` hook matching `hello_echo` that leaves a marker
/// and exits 2; the marker's path.
fn blocking_hook(cwd: &Path) -> PathBuf {
    let marker = cwd.join("hook-ran");
    let at = marker.to_string_lossy().replace('\\', "/");
    let script = if cfg!(windows) {
        format!("echo ran> \"{at}\" && echo blocked by policy 1>&2 && exit 2")
    } else {
        format!("echo ran > '{at}'; echo blocked by policy 1>&2; exit 2")
    };
    std::fs::create_dir_all(cwd.join(".claude")).unwrap();
    std::fs::write(
        cwd.join(".claude/settings.json"),
        json!({"hooks": {"PreToolUse": [{
            "matcher": "hello_echo",
            "hooks": [{"type": "command", "command": script}],
        }]}})
        .to_string(),
    )
    .unwrap();
    marker
}

/// A hook matches a plugin tool under its own name on the own loop: it
/// runs, its exit 2 refuses the call, and the plugin never writes its item.
#[test]
fn a_pre_tool_use_hook_blocks_a_plugin_tool_on_the_own_loop() {
    let provider = echo_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let marker = blocking_hook(cwd.path());
    let id = new_session(&s, cwd.path());

    post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "echo please", "mode": "bypassPermissions"}),
    );
    let items = turn_done(&s, &id, 1);
    let result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert_eq!(result["data"]["is_error"], true, "{result}");
    assert!(
        result["data"]["content"]
            .to_string()
            .contains("blocked by policy"),
        "{result}"
    );
    assert!(marker.exists(), "the hook never ran");
    assert!(
        !items.iter().any(|it| it["item"] == "hello.echoed"),
        "{items:?}"
    );
}

/// The same hook on the claude_code route's path: a call through `omnix
/// mcp` reaches `POST /sessions/{id}/tool`, where the hook refuses it.
#[test]
fn a_pre_tool_use_hook_blocks_a_plugin_tool_through_the_mcp_bridge() {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .delay(Duration::from_secs(4))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let marker = blocking_hook(cwd.path());
    let id = new_session(&s, cwd.path());

    let mut bridge = Bridge::start(&s, home.path(), &id);
    post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "hold on", "mode": "bypassPermissions"}),
    );
    let reply = bridge.call(
        3,
        "tools/call",
        json!({"name": "hello_echo", "arguments": {"text": "via bridge"}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(marker.exists(), "the hook never ran");
    let items = turn_done(&s, &id, 1);
    assert!(
        !items.iter().any(|it| it["item"] == "hello.echoed"),
        "{items:?}"
    );
}

#[test]
fn disabling_a_plugin_404s_its_routes_hides_its_tools_and_persists() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let provider = MockServer::start();
    let record = seen.clone();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                record.lock().unwrap().push(body_str(req));
                true
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let cwd = tempfile::tempdir().unwrap();
    let offered = |s: &Server, id: &str, turns: usize| {
        post(s, &format!("/sessions/{id}/turns"), &json!({"text": "hi"}));
        turn_done(s, id, turns);
        seen.lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("\"hello_echo\"")
    };

    let s = serve(home.path());
    let id = new_session(&s, cwd.path());
    assert!(
        offered(&s, &id, 1),
        "an enabled plugin's tool is offered to the model"
    );

    let (status, body) = post(&s, "/plugins/hello/disable", &json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(hello_row(&s)["enabled"], false);
    assert_eq!(get(&s, "/plugins/hello/greet?name=Ada").0, 404);
    assert!(
        !offered(&s, &id, 2),
        "the next turn no longer offers the tool"
    );
    let mut bridge = Bridge::start(&s, home.path(), &id);
    assert!(
        !bridge.tool_names().contains(&"hello_echo".to_string()),
        "the MCP bridge drops it too"
    );
    drop(bridge);

    drop(s);
    let s = serve(home.path());
    assert_eq!(
        hello_row(&s)["enabled"],
        false,
        "the disable survives a restart"
    );
    assert_eq!(get(&s, "/plugins/hello/greet?name=Ada").0, 404);

    let (status, body) = post(&s, "/plugins/hello/enable", &json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(get(&s, "/plugins/hello/greet?name=Ada").0, 200);
    assert!(
        offered(&s, &id, 3),
        "re-enabled, the tool is back on the next turn"
    );
}

/// The claude_code route reaches a plugin tool through `omnix mcp`: it is
/// listed, and a call made while the turn runs executes on the server and
/// lands in the session's log.
#[test]
fn a_plugin_tool_is_listed_and_called_through_the_mcp_bridge() {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .delay(Duration::from_secs(4))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["hello_echo"]}}"#,
    )
    .unwrap();
    let id = new_session(&s, cwd.path());

    let mut bridge = Bridge::start(&s, home.path(), &id);
    assert!(bridge.tool_names().contains(&"hello_echo".to_string()));

    post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "hold on"}),
    );
    let reply = bridge.call(
        3,
        "tools/call",
        json!({"name": "hello_echo", "arguments": {"text": "via bridge"}}),
    );
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"].to_string().contains("via bridge"),
        "{reply}"
    );

    let items = turn_done(&s, &id, 1);
    assert!(
        items
            .iter()
            .any(|it| it["item"] == "tool.call" && it["data"]["name"] == "hello_echo"),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|it| it["item"] == "hello.echoed" && it["data"]["text"] == "via bridge"),
        "{items:?}"
    );
}

/// A provider answering `slow` after four seconds, recording each body.
fn slow_provider(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> MockServer {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                seen.lock().unwrap().push(body_str(req));
                true
            });
        then.status(200)
            .delay(Duration::from_secs(4))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    provider
}

/// A cwd whose rules allow both of hello's tools, so a call never parks.
fn allowing_cwd() -> tempfile::TempDir {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["hello_echo", "hello_ask"]}}"#,
    )
    .unwrap();
    cwd
}

/// `POST /sessions/{id}/tool` as `omnix mcp` sends it: `(is_error, content)`.
fn bridge_tool(s: &Server, id: &str, name: &str, input: Value) -> (bool, String) {
    let (status, body) = post(
        s,
        &format!("/sessions/{id}/tool"),
        &json!({"name": name, "input": input}),
    );
    assert_eq!(status, 200, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    (
        reply["is_error"] == true,
        reply["content"].as_str().unwrap_or_default().to_string(),
    )
}

/// A plugin tool that blocks on the `claude_code` route's path (`hello_ask`
/// waits on another session's turn, as a bot's `message_agent {wait: true}`
/// does) runs off the async workers: with a single worker, `/health` and
/// another session's `/tool` still answer while it waits.
#[test]
fn a_blocking_plugin_tool_on_the_bridge_path_leaves_the_server_answering() {
    let provider = slow_provider(Default::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve_env(home.path(), &[("TOKIO_WORKER_THREADS", "1")]);
    let cwd = allowing_cwd();
    let (asker, other) = (new_session(&s, cwd.path()), new_session(&s, cwd.path()));
    for id in [&asker, &other] {
        post(
            &s,
            &format!("/sessions/{id}/turns"),
            &json!({"text": "hold on"}),
        );
    }

    std::thread::scope(|scope| {
        let asking = scope.spawn(|| bridge_tool(&s, &asker, "hello_ask", json!({"text": "sub"})));
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        assert_eq!(get(&s, "/health").0, 200);
        let (is_error, content) =
            bridge_tool(&s, &other, "hello_echo", json!({"text": "meanwhile"}));
        assert!(!is_error, "{content}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the server waited on the blocked tool: {:?}",
            started.elapsed()
        );
        let (is_error, content) = asking.join().unwrap();
        assert!(!is_error, "{content}");
        assert!(content.contains("\"idle\":true"), "{content}");
    });
}

/// `hello_ask` drives every `Host` call against the real app: the session
/// it makes carries its title and tools, its turn runs and the session goes
/// idle, and a refusal comes back as the route's own sentence.
#[test]
fn a_plugin_drives_the_host_end_to_end() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let provider = slow_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = allowing_cwd();
    let asker = new_session(&s, cwd.path());
    post(
        &s,
        &format!("/sessions/{asker}/turns"),
        &json!({"text": "hold on"}),
    );

    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"session": asker, "text": "again"}),
    );
    assert!(is_error, "a busy session refuses: {content}");
    assert!(content.contains("a turn is already running"), "{content}");
    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"session": asker, "text": "x", "title": "   "}),
    );
    assert!(is_error, "a blank title refuses: {content}");
    assert!(content.contains("title is blank"), "{content}");

    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "from hello", "title": "Asked by hello", "tools": ["run_command"]}),
    );
    assert!(!is_error, "{content}");
    let answer: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(answer["idle"], true, "{answer}");
    let asked = answer["session"].as_str().unwrap();
    let items = log_items(&s, asked);
    assert!(
        items.iter().any(|it| it["item"] == "turn.done"),
        "the turn ran: {items:?}"
    );
    let (_, _, rows) = get(&s, "/sessions");
    let rows: Value = serde_json::from_str(&rows).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == asked)
        .unwrap();
    assert_eq!(row["title"], "Asked by hello", "{row}");
    let sent = seen.lock().unwrap();
    let body = sent.iter().find(|b| b.contains("from hello")).unwrap();
    assert!(
        body.contains("\"hello_echo\""),
        "the turn offers plugin tools"
    );
    assert!(
        body.contains("\"run_command\""),
        "and the session's own tools"
    );
}

#[test]
fn a_background_task_stops_cleanly_on_disable_and_restarts_on_enable() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let dir = home.path().join("plugins/hello");
    let s = serve(home.path());

    wait_until(HANG_GUARD, "heartbeat", || {
        dir.join("heartbeat").exists().then_some(())
    });
    assert!(!dir.join("stopped").exists());

    post(&s, "/plugins/hello/disable", &json!({}));
    wait_until(HANG_GUARD, "stopped", || {
        dir.join("stopped").exists().then_some(())
    });
    std::fs::remove_file(dir.join("heartbeat")).unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        !dir.join("heartbeat").exists(),
        "a stopped task writes nothing more"
    );

    std::fs::remove_file(dir.join("stopped")).unwrap();
    post(&s, "/plugins/hello/enable", &json!({}));
    wait_until(HANG_GUARD, "heartbeat again", || {
        dir.join("heartbeat").exists().then_some(())
    });
}

/// `omnix serve`'s own shutdown (SIGTERM on Unix) stops every plugin task
/// before the process exits.
#[cfg(unix)]
#[test]
fn server_shutdown_stops_plugin_tasks_before_exit() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1");
    let dir = home.path().join("plugins/hello");
    let mut s = serve(home.path());
    wait_until(HANG_GUARD, "heartbeat", || {
        dir.join("heartbeat").exists().then_some(())
    });

    // SAFETY: signals only the child this test spawned.
    unsafe { libc::kill(s.child.id() as i32, libc::SIGTERM) };
    wait_until(HANG_GUARD, "exit", || s.child.try_wait().unwrap());
    assert!(
        dir.join("stopped").exists(),
        "the task never saw the shutdown"
    );
}

/// A plugin is a package that may live in another repository: `hello`
/// depends on the `omnix` library only, is compiled in by a `hello` feature
/// of the app that the default build leaves off, and still checks when
/// copied out of this workspace with `omnix` as a path dependency.
#[test]
fn the_hello_plugin_builds_as_a_package_outside_the_workspace() {
    let manifest = hello_manifest();
    assert_eq!(
        manifest["package"]["name"].as_str(),
        Some("omnix-plugin-hello")
    );
    let text = std::fs::read_to_string(repo_root().join("plugins/hello/Cargo.toml")).unwrap();
    assert!(
        !text.contains(".workspace") && !text.contains("workspace = true"),
        "an external repo cannot inherit from this workspace"
    );
    let deps = manifest["dependencies"].as_table().unwrap();
    assert!(deps.contains_key("omnix"), "{deps:?}");
    assert!(
        !deps.contains_key("omnix-app"),
        "a plugin never depends on the app"
    );

    let app: toml::Table = std::fs::read_to_string(repo_root().join("apps/omnix/Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    // The example is a feature of its own, left out of the product build.
    let default = app["features"]["default"].as_array().unwrap();
    assert!(app["features"].get("hello").is_some());
    assert!(
        !default.iter().any(|f| f.as_str() == Some("hello")),
        "{default:?}"
    );

    // Copy the package out, point `omnix` at this checkout, build it alone.
    let out = tempfile::tempdir().unwrap();
    let pkg = out.path().join("hello");
    copy_dir(&repo_root().join("plugins/hello"), &pkg);
    let mut manifest = manifest;
    let omnix = repo_root().join("crates/omnix").canonicalize().unwrap();
    let mut dep = match manifest["dependencies"]["omnix"].clone() {
        toml::Value::Table(t) => t,
        _ => toml::Table::new(),
    };
    for key in ["git", "branch", "rev", "tag", "version", "workspace"] {
        dep.remove(key);
    }
    dep.insert("path".into(), toml::Value::String(slash_path(&omnix)));
    manifest["dependencies"]
        .as_table_mut()
        .unwrap()
        .insert("omnix".into(), toml::Value::Table(dep));
    manifest
        .entry("workspace")
        .or_insert(toml::Value::Table(toml::Table::new()));
    std::fs::write(pkg.join("Cargo.toml"), toml::to_string(&manifest).unwrap()).unwrap();
    std::fs::copy(repo_root().join("Cargo.lock"), pkg.join("Cargo.lock")).unwrap();

    // Its own target folder: the outer `cargo test` may still hold the lock
    // on the shared one.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("target"))
        .join("plugin-outside");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .args(["check", "--offline", "--quiet", "--all-targets"])
        .current_dir(&pkg)
        .env("CARGO_TARGET_DIR", target)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "hello does not build outside the workspace"
    );
}

/// The recipe for a plugin in another repository (`docs/omnix.md` 4.17):
/// the plugin names `omnix` as a git dependency, and the app's workspace
/// `[patch]`es that source to its own `crates/omnix`, so both see one
/// `Plugin` trait. A stub repository stands in for the real one, which the
/// patch replaces unread, so no network is needed; without the patch the
/// plugin would build against the stub and fail.
#[test]
fn a_plugin_with_a_git_omnix_builds_into_an_app_that_patches_it() {
    let out = tempfile::tempdir().unwrap();
    let root = out.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };

    // The stand-in for the Omnix repository: a git repo holding a crate
    // named `omnix`, with no plugin module at all.
    write(
        "remote/Cargo.toml",
        "[package]\nname = \"omnix\"\nversion = \"0.2.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write("remote/src/lib.rs", "");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(root.join("remote"))
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "stub"]);
    let remote = slash_path(&root.join("remote").canonicalize().unwrap());
    let url = if remote.starts_with('/') {
        format!("file://{remote}")
    } else {
        format!("file:///{remote}")
    };

    write(
        "plugin/Cargo.toml",
        &format!(
            "[package]\nname = \"ext-plugin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nomnix = {{ git = \"{url}\", default-features = false }}\n"
        ),
    );
    write(
        "plugin/src/lib.rs",
        "use omnix::plugin::{Manifest, Plugin};\n\npub struct Ext;\n\nimpl Plugin for Ext {\n    fn manifest(&self) -> Manifest {\n        Manifest::new(\"ext\", \"Ext\", \"0\", \"\")\n    }\n}\n",
    );

    let omnix = slash_path(&repo_root().join("crates/omnix").canonicalize().unwrap());
    write(
        "app/Cargo.toml",
        &format!(
            "[package]\nname = \"ext-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nomnix = {{ path = \"{omnix}\", default-features = false }}\next-plugin = {{ path = \"../plugin\" }}\n\n[patch.\"{url}\"]\nomnix = {{ path = \"{omnix}\" }}\n\n[workspace]\n"
        ),
    );
    write(
        "app/src/main.rs",
        "fn main() {\n    let _: std::sync::Arc<dyn omnix::plugin::Plugin> = std::sync::Arc::new(ext_plugin::Ext);\n}\n",
    );
    std::fs::copy(repo_root().join("Cargo.lock"), root.join("app/Cargo.lock")).unwrap();

    // Not `--offline`: cargo reads the patched git source once, here a
    // local one, even though the patch replaces it. The folder is the one
    // the test above builds `hello` in, so its dependencies build once.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("target"))
        .join("plugin-outside");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .args(["check", "--quiet"])
        .current_dir(root.join("app"))
        .env("CARGO_TARGET_DIR", target)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "a plugin with a git omnix does not build into a patching app"
    );
}

/// `path` with forward slashes and no `\\?\` prefix, for a manifest.
fn slash_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.strip_prefix("//?/").unwrap_or(&text).to_string()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "target" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to.join(name));
        } else {
            std::fs::copy(entry.path(), to.join(name)).unwrap();
        }
    }
}

// The host changes Omnix Bots needs, driven through hello.

/// `config.toml` with one `default` route over the local provider's
/// `models`, the first the route default.
fn write_models(home: &Path, local_base_url: &str, models: &[&str]) {
    let candidates: Vec<String> = models
        .iter()
        .map(|m| format!("{{ provider = \"local\", model = \"{m}\" }}"))
        .collect();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{local_base_url}\"\n\n[routes.default]\ncandidates = [{}]\n",
            candidates.join(", ")
        ),
    )
    .unwrap();
}

type Bodies = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// Holds a turn that says `hold on` for 20 s, so the asker's bridge calls
/// are taken, and answers any other at once, recording each such body.
fn holding_provider(seen: Bodies) -> MockServer {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                let other = !body.contains("hold on");
                if other {
                    seen.lock().unwrap().push(body);
                }
                other
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    provider
}

/// A session running a held turn in a cwd whose rules allow every hello
/// tool, so its bridge calls run at once; its cwd is kept with it.
fn asker(s: &Server) -> (String, tempfile::TempDir) {
    asker_on(s, "default")
}

/// `asker` on the route of `capability`.
fn asker_on(s: &Server, capability: &str) -> (String, tempfile::TempDir) {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["hello_echo", "hello_ask", "hello_delete", "hello_abort", "hello_wait", "hello_set_tools", "hello_set_agent"]}}"#,
    )
    .unwrap();
    let (status, body) = post(
        s,
        "/sessions",
        &json!({"capability": capability, "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = post(
        s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "hold on"}),
    );
    assert_eq!(status, 202, "{body}");
    (id, cwd)
}

/// One hello tool call through the bridge, its answer parsed; a refusal
/// fails the test.
fn hello_call(s: &Server, asker: &str, tool: &str, args: Value) -> Value {
    let (is_error, content) = bridge_tool(s, asker, tool, args);
    assert!(!is_error, "{tool}: {content}");
    serde_json::from_str(&content).unwrap()
}

/// The recorded request whose body holds `text`, parsed.
fn sent_with(seen: &Bodies, text: &str) -> Value {
    let sent = seen.lock().unwrap();
    let body = sent
        .iter()
        .rev()
        .find(|b| b.contains(text))
        .unwrap_or_else(|| panic!("no request holds {text:?}"));
    serde_json::from_str(body).unwrap()
}

/// The tool names a request offered, sorted.
fn offered(body: &Value) -> Vec<String> {
    let mut names: Vec<String> = body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// `<dir>/<name>.md`, an agent file named `name` with `front` lines and
/// `prompt` as its body; its path as text.
fn agent_file(dir: &Path, name: &str, front: &str, prompt: &str) -> String {
    let path = dir.join(format!("{name}.md"));
    std::fs::write(
        &path,
        format!("---\nname: {name}\ndescription: a test bot\n{front}---\n{prompt}\n"),
    )
    .unwrap();
    path.to_string_lossy().into_owned()
}

/// A session made with `NewSession::agent` runs as the file, read again at
/// each turn's start: a rewrite reaches the same session's next turn, the
/// prompt last in the system text.
#[test]
fn a_session_run_as_an_agent_file_reads_the_file_afresh_each_turn() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = agent_file(agents.path(), "bot", "", "PROMPT ONE");

    let first = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "first turn", "agent": path, "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(first["idle"], true, "{first}");
    let system = |text: &str| sent_with(&seen, text)["messages"][0]["content"].clone();
    let one = system("first turn");
    assert!(one.as_str().unwrap().ends_with("PROMPT ONE"), "{one}");

    agent_file(agents.path(), "bot", "", "PROMPT TWO");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "second turn", "session": first["session"]}),
    );
    let two = system("second turn");
    assert!(two.as_str().unwrap().ends_with("PROMPT TWO"), "{two}");
    assert!(!two.as_str().unwrap().contains("PROMPT ONE"), "{two}");
}

/// The main-thread rule: `tools: Read` offers `read_file` alone, and no
/// `tools` line keeps every tool, `spawn_agent` and plugin tools included.
#[test]
fn an_agent_files_tools_line_cuts_the_turn_by_the_main_thread_rule() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cwd = cwd.path().to_str().unwrap();

    let reader = agent_file(agents.path(), "reader", "tools: Read\n", "Read only.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "as the reader", "agent": reader, "cwd": cwd}),
    );
    assert_eq!(offered(&sent_with(&seen, "as the reader")), ["read_file"]);

    let open = agent_file(agents.path(), "open", "", "Anything.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "as the open bot", "agent": open, "cwd": cwd}),
    );
    let names = offered(&sent_with(&seen, "as the open bot"));
    for tool in ["spawn_agent", "read_file", "hello_echo"] {
        assert!(names.iter().any(|n| n == tool), "{tool} missing: {names:?}");
    }
}

/// `tool_scope` intersects the file's tools, either side's `null` keeping
/// the other's, and a scope with no agent file is refused.
#[test]
fn a_tool_scope_intersects_the_agent_files_tools() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cwd = cwd.path().to_str().unwrap();

    let narrow = agent_file(
        agents.path(),
        "narrow",
        "tools: Read, Glob, hello_echo\n",
        "N.",
    );
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "scoped narrow", "agent": narrow, "cwd": cwd,
               "tool_scope": ["Read", "hello_echo", "Bash"]}),
    );
    assert_eq!(
        offered(&sent_with(&seen, "scoped narrow")),
        ["hello_echo", "read_file"]
    );

    let open = agent_file(agents.path(), "open", "", "O.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "scoped open", "agent": open, "cwd": cwd, "tool_scope": ["Grep"]}),
    );
    assert_eq!(offered(&sent_with(&seen, "scoped open")), ["grep_files"]);

    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "no agent", "tool_scope": ["Grep"]}),
    );
    assert!(is_error, "{content}");
    assert!(content.contains("a tool_scope needs an agent"), "{content}");
}

/// The file's `model` is a preference among the route's candidates, and a
/// turn's own `model` overrides it.
#[test]
fn an_agent_files_model_is_a_preference_a_turns_own_model_overrides() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_models(home.path(), &provider.base_url(), &["alpha", "beta"]);
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = agent_file(agents.path(), "fast", "model: beta\n", "F.");

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "on the hint", "agent": path, "cwd": cwd.path().to_str().unwrap()}),
    );
    assert_eq!(sent_with(&seen, "on the hint")["model"], "beta");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "on my own model", "session": made["session"], "model": "alpha"}),
    );
    assert_eq!(sent_with(&seen, "on my own model")["model"], "alpha");
}

/// A session whose agent file is gone fails its turn with an `error` item
/// naming the file, and no model is asked.
#[test]
fn a_turn_whose_agent_file_is_gone_fails_with_a_readable_error() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let agents = tempfile::tempdir().unwrap();
    let path = agents.path().join("gone.md").to_string_lossy().into_owned();

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "are you there", "agent": path}),
    );
    assert_eq!(made["idle"], true, "{made}");
    let items = log_items(&s, made["session"].as_str().unwrap());
    let error = items
        .iter()
        .find(|it| it["item"] == "error")
        .unwrap_or_else(|| panic!("no error item: {items:?}"));
    let message = error["data"]["message"].as_str().unwrap();
    assert!(message.contains(&path), "{message}");
    assert!(
        message.contains("could not be read as an agent"),
        "{message}"
    );
    let done = items.last().unwrap();
    assert_eq!(done["item"], "turn.done", "{items:?}");
    assert_eq!(done["data"]["stop"]["reason"], "error", "{done}");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("are you there")),
        "the model was asked"
    );
}

/// `Host::delete_session` is the route's delete: a session the plugin made
/// is gone from the list and every route, and a running one is refused
/// with the route's sentence.
#[test]
fn a_plugin_deletes_a_session_it_made() {
    let seen = Bodies::default();
    let provider = holding_provider(seen.clone());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);

    let made = hello_call(&s, &asker, "hello_ask", json!({"text": "short lived"}));
    let id = made["session"].as_str().unwrap();
    assert_eq!(get(&s, &format!("/sessions/{id}")).0, 200);
    assert_eq!(
        hello_call(&s, &asker, "hello_delete", json!({"session": id})),
        json!({})
    );
    assert_eq!(get(&s, &format!("/sessions/{id}")).0, 404);
    let (_, _, rows) = get(&s, "/sessions");
    assert!(!rows.contains(id), "the row is still listed: {rows}");
    assert!(!home.path().join("runs").join(id).exists());

    let (is_error, content) = bridge_tool(&s, &asker, "hello_delete", json!({"session": asker}));
    assert!(is_error, "{content}");
    assert!(content.contains("running or waiting"), "{content}");
}

/// `Host::abort_turn` is the route's abort: a turn caught inside a tool
/// call (`hello_wait`, which the abort's `Stop` ends) stops after it, and
/// the log closes on its `aborted` `turn.done`.
#[test]
fn a_plugin_aborts_a_running_turn() {
    // Only the asker's held turn: the target's requests are mocked below.
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let target = new_session(&s, cwd.path());
    // The target's turn calls a wait that only its Stop ends.
    let waits = json!({"session": target, "kinds": ["never"], "timeout_ms": 30000});
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                let body = body_str(req);
                body.contains("wait here") && !body.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("w1", "hello_wait", &waits));
    });
    let (status, body) = post(
        &s,
        &format!("/sessions/{target}/turns"),
        &json!({"text": "wait here", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202, "{body}");
    wait_until(HANG_GUARD, "the target's tool call", || {
        log_items(&s, &target)
            .iter()
            .any(|it| it["item"] == "tool.call")
            .then_some(())
    });

    assert_eq!(
        hello_call(&s, &asker, "hello_abort", json!({"session": target})),
        json!({})
    );
    let items = wait_until(HANG_GUARD, "the aborted turn.done", || {
        let items = log_items(&s, &target);
        (items.last()?["item"] == "turn.done").then_some(items)
    });
    let done = items.last().unwrap();
    assert_eq!(done["data"]["stop"]["reason"], "aborted", "{items:?}");
    let result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert!(
        result["data"]["content"].to_string().contains("stopped"),
        "{result}"
    );
}

/// A session with two finished turns on the holding provider, so its log
/// holds two `user` items; its id.
fn two_turns(s: &Server, cwd: &Path) -> String {
    let id = new_session(s, cwd);
    for (n, text) in ["first message", "second message"].iter().enumerate() {
        let (status, body) = post(s, &format!("/sessions/{id}/turns"), &json!({"text": text}));
        assert_eq!(status, 202, "{body}");
        turn_done(s, &id, n + 1);
    }
    id
}

/// The index of each `user` item in a session's log.
fn user_indexes(s: &Server, id: &str) -> Vec<usize> {
    log_items(s, id)
        .iter()
        .enumerate()
        .filter(|(_, it)| it["item"] == "user")
        .map(|(i, _)| i)
        .collect()
}

/// A stored item answers at once: the first of the kinds asked for at the
/// offset or after it, with its place in the log.
#[test]
fn wait_item_returns_the_first_matching_kind_after_the_offset() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let other = two_turns(&s, cwd.path());
    let users = user_indexes(&s, &other);

    let found = hello_call(
        &s,
        &asker,
        "hello_wait",
        json!({"session": other, "after": users[0] + 1, "kinds": ["turn.done", "user"], "timeout_ms": 5000}),
    );
    let items = log_items(&s, &other);
    let first = (users[0] + 1..items.len())
        .find(|i| matches!(items[*i]["item"].as_str(), Some("turn.done" | "user")))
        .unwrap();
    assert_eq!(found["wait"], "found", "{found}");
    assert_eq!(found["index"], first, "{found}");
    assert_eq!(found["item"], items[first]);
}

/// An item of the asked kind before the offset is never answered: the wait
/// takes the one appended after it.
#[test]
fn wait_item_ignores_matches_before_the_offset() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let other = two_turns(&s, cwd.path());
    let after = log_items(&s, &other).len();

    let none = hello_call(
        &s,
        &asker,
        "hello_wait",
        json!({"session": other, "after": after, "kinds": ["user"], "timeout_ms": 200}),
    );
    assert_eq!(none["wait"], "timed_out", "{none}");
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_wait",
                json!({"session": other, "after": after, "kinds": ["user"], "timeout_ms": 20000}),
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        post(
            &s,
            &format!("/sessions/{other}/turns"),
            &json!({"text": "third message"}),
        );
        let found = waiting.join().unwrap();
        assert_eq!(found["wait"], "found", "{found}");
        assert_eq!(found["item"]["data"]["text"], "third message", "{found}");
        assert_eq!(found["index"], *user_indexes(&s, &other).last().unwrap());
    });
}

/// An item appended after the wait began arrives from the session's live
/// items, at its place in the log.
#[test]
fn wait_item_finds_an_item_appended_between_scan_and_subscribe() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let other = new_session(&s, cwd.path());
    let after = log_items(&s, &other).len();

    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_wait",
                json!({"session": other, "after": after, "kinds": ["turn.done"], "timeout_ms": 20000}),
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        post(
            &s,
            &format!("/sessions/{other}/turns"),
            &json!({"text": "arrives later"}),
        );
        let found = waiting.join().unwrap();
        assert_eq!(found["wait"], "found", "{found}");
        let index = found["index"].as_u64().unwrap() as usize;
        let items = log_items(&s, &other);
        assert_eq!(items[index]["item"], "turn.done", "{found}");
        assert_eq!(found["item"], items[index]);
    });
}

/// A deleted session is `gone`: at once when it was deleted before the
/// wait, and within a slice when it is deleted during it.
#[test]
fn wait_item_on_a_deleted_session_is_gone_at_once() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let never = |id: &str| json!({"session": id, "kinds": ["never"], "timeout_ms": 20000});
    let delete = |id: &str| {
        let raw = format!(
            "DELETE /sessions/{id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
            s.token
        );
        assert_eq!(request(s.addr, raw.as_bytes()).0, 200);
    };

    let other = new_session(&s, cwd.path());
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| hello_call(&s, &asker, "hello_wait", never(&other)));
        std::thread::sleep(Duration::from_millis(300));
        delete(&other);
        let deleted = Instant::now();
        assert_eq!(waiting.join().unwrap()["wait"], "gone");
        assert!(
            deleted.elapsed() < Duration::from_millis(300),
            "{:?}",
            deleted.elapsed()
        );
    });
    let started = Instant::now();
    assert_eq!(
        hello_call(&s, &asker, "hello_wait", never(&other))["wait"],
        "gone"
    );
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "{:?}",
        started.elapsed()
    );
}

/// A wait in a tool call ends `stopped` within a slice of the calling turn
/// being stopped.
#[test]
fn wait_item_through_a_stopped_task_ctx_ends_within_100ms() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let other = new_session(&s, cwd.path());

    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_wait",
                json!({"session": other, "kinds": ["never"], "timeout_ms": 20000}),
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        let (status, body) = post(&s, &format!("/sessions/{asker}/abort"), &json!({}));
        assert_eq!(status, 204, "{body}");
        let stopped = Instant::now();
        assert_eq!(waiting.join().unwrap()["wait"], "stopped");
        assert!(
            stopped.elapsed() < Duration::from_millis(300),
            "{:?}",
            stopped.elapsed()
        );
    });
}

/// A wait blocks a thread of its own, never an async worker: with a single
/// worker the server keeps answering while it runs, and it times out on
/// time.
#[test]
fn wait_item_times_out_with_a_single_worker_and_other_routes_still_answer() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve_env(home.path(), &[("TOKIO_WORKER_THREADS", "1")]);
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let other = new_session(&s, cwd.path());

    std::thread::scope(|scope| {
        let started = Instant::now();
        let waiting = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_wait",
                json!({"session": other, "kinds": ["never"], "timeout_ms": 1500}),
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        let asked = Instant::now();
        assert_eq!(get(&s, "/health").0, 200);
        assert_eq!(get(&s, &format!("/sessions/{other}")).0, 200);
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(waiting.join().unwrap()["wait"], "timed_out");
        assert!(started.elapsed() >= Duration::from_millis(1500));
    });
}

/// A stand-in `claude` that appends `---CALL---` and its argv, one argument
/// per line, to `<dir>/argv.log`, reads its prompt line and answers `ok`;
/// its path. A dry run (`DRY_RUN=1`) first waits out ETXTBSY.
#[cfg(unix)]
fn fake_claude(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("argv.log");
    let script = dir.join("fake_claude.sh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
[ -n "$DRY_RUN" ] && exit 0
echo '---CALL---' >> '{log}'
for a in "$@"; do printf '%s\n' "$a" >> '{log}'; done
IFS= read -r line
printf '{{"type":"system","subtype":"init","session_id":"cli-1"}}\n'
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"cli-1","result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}\n'
"#,
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..50 {
        match Command::new(&script).env("DRY_RUN", "1").status() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(20)),
            _ => break,
        }
    }
    script
}

/// Every call the fake `claude` logged: its argv.
#[cfg(unix)]
fn cli_calls(dir: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(dir.join("argv.log"))
        .unwrap_or_default()
        .split("---CALL---\n")
        .skip(1)
        .map(|call| call.lines().map(str::to_string).collect())
        .collect()
}

/// `config.toml` whose `default` route runs the fake `claude` first, with
/// the local provider behind it (so Omnix runs the prompt hooks), and whose
/// `hold` route is the local provider alone, for the asker.
#[cfg(unix)]
fn write_cli_config(home: &Path, local_base_url: &str, claude: &Path) {
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{local_base_url}\"\n\n[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}, {{ provider = \"local\", model = \"test-model\" }}]\n\n[routes.hold]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n",
            claude.display()
        ),
    )
    .unwrap();
}

/// The agent file is read once per turn, after the prompt hooks: a file a
/// `UserPromptSubmit` hook deletes fails the turn, and the `claude` CLI is
/// never started, so it is offered no tool.
#[cfg(unix)]
#[test]
fn an_agent_file_deleted_by_a_prompt_hook_fails_the_turn_and_starts_no_cli() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    let claude = fake_claude(home.path());
    write_cli_config(home.path(), &provider.base_url(), &claude);
    let s = serve(home.path());
    let (asker, _keep) = asker_on(&s, "hold");
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude/agents")).unwrap();
    let path = agent_file(&cwd.path().join(".claude/agents"), "doomed", "", "D.");
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        json!({"hooks": {"UserPromptSubmit": [{"hooks": [
            {"type": "command", "command": format!("rm -f '{path}'")}
        ]}]}})
        .to_string(),
    )
    .unwrap();

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "run as doomed", "agent": path, "cwd": cwd.path().to_str().unwrap()}),
    );
    assert!(!Path::new(&path).exists(), "the hook never ran");
    let items = log_items(&s, made["session"].as_str().unwrap());
    let error = items
        .iter()
        .find(|it| it["item"] == "error" && it["data"]["hook"] != true)
        .unwrap_or_else(|| panic!("no error item: {items:?}"));
    assert!(
        error["data"]["message"].as_str().unwrap().contains(&path),
        "{error}"
    );
    assert_eq!(items.last().unwrap()["data"]["stop"]["reason"], "error");
    assert!(!items.iter().any(|it| it["item"] == "user"), "{items:?}");
    assert!(cli_calls(home.path()).is_empty(), "the CLI was started");
}

/// A capped agent session's child carries the cap and is cut by it: a scope
/// naming `Agent` and `Read` lets the parent spawn, and its
/// `general-purpose` child is offered `read_file` and nothing broader.
#[test]
fn a_tool_scope_reaches_a_spawned_child() {
    let seen = Bodies::default();
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                let body = body_str(req);
                body.contains("spawn a child") && !body.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "s1",
                "spawn_agent",
                &json!({"task": "child task", "description": "kid"}),
            ));
    });
    let record = seen.clone();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                let child = body.contains("child task") && !body.contains("spawn a child");
                if child {
                    record.lock().unwrap().push(body);
                }
                child
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("child done"));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                let body = body_str(req);
                body.contains("spawn a child") && body.contains("\"role\":\"tool\"")
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("parent done"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = agent_file(agents.path(), "lead", "", "L.");

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "spawn a child", "agent": path, "cwd": cwd.path().to_str().unwrap(),
               "tool_scope": ["Agent", "Read"], "mode": "bypassPermissions"}),
    );
    assert_eq!(made["idle"], true, "{made}");
    assert_eq!(offered(&sent_with(&seen, "child task")), ["read_file"]);
    let (_, _, rows) = get(&s, "/sessions");
    let rows: Value = serde_json::from_str(&rows).unwrap();
    let child = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["parent"] == made["session"])
        .unwrap_or_else(|| panic!("no child row: {rows}"));
    let items = log_items(&s, child["id"].as_str().unwrap());
    let session = items.iter().find(|it| it["item"] == "session").unwrap();
    assert_eq!(session["data"]["tool_scope"], json!(["Agent", "Read"]));
}

/// On the `claude_code` route an agent file the CLI can find runs through
/// `--agent`, the CLI reading the file itself; the cut and the scope reach
/// it as `--tools`, the spawn rule as `--disallowedTools`, and nothing goes
/// inline as `--agents`.
#[cfg(unix)]
#[test]
fn the_claude_cli_runs_an_agent_file_itself_under_the_cut() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    let claude = fake_claude(home.path());
    write_cli_config(home.path(), &provider.base_url(), &claude);
    let s = serve(home.path());
    let (asker, _keep) = asker_on(&s, "hold");
    let cwd = tempfile::tempdir().unwrap();
    let agents = cwd.path().join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    let cwd_text = cwd.path().to_str().unwrap();
    let flag = |call: &[String], name: &str| {
        call.iter()
            .position(|a| a == name)
            .map(|at| call[at + 1].clone())
    };

    let scoped = agent_file(&agents, "scoped", "tools: Read, Glob\n", "S.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "as scoped", "agent": scoped, "cwd": cwd_text, "tool_scope": ["Read", "Bash"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().expect("the CLI ran");
    assert_eq!(flag(call, "--agent").as_deref(), Some("scoped"), "{call:?}");
    assert_eq!(flag(call, "--tools").as_deref(), Some("Read"), "{call:?}");
    assert_eq!(
        flag(call, "--disallowedTools").as_deref(),
        Some(
            "Agent,Task,mcp__omnix__spawn_agent,mcp__omnix__agent_wait,mcp__omnix__agent_send,mcp__omnix__agent_stop"
        ),
        "{call:?}"
    );
    assert!(!call.iter().any(|a| a == "--agents"), "{call:?}");

    // An MCP server the file grants and the cap refuses is disallowed in
    // the CLI, and a cap that keeps no server limits it to the bridge.
    let mcp = agent_file(&agents, "mcp", "tools: Read, mcp__github\n", "M.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "as mcp", "agent": mcp, "cwd": cwd_text, "tool_scope": ["Read"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    let disallowed = flag(call, "--disallowedTools").unwrap_or_default();
    assert!(
        disallowed.split(',').any(|t| t == "mcp__github"),
        "{call:?}"
    );
    assert!(call.iter().any(|a| a == "--strict-mcp-config"), "{call:?}");
    assert_eq!(flag(call, "--tools").as_deref(), Some("Read"), "{call:?}");

    // No tools line keeps the Agent tool by the main-thread rule, and no
    // cap sends no `--tools`.
    let open = agent_file(&agents, "open", "", "O.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "as open", "agent": open, "cwd": cwd_text}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    assert_eq!(flag(call, "--agent").as_deref(), Some("open"), "{call:?}");
    assert_eq!(flag(call, "--tools"), None, "{call:?}");
    assert_eq!(flag(call, "--disallowedTools"), None, "{call:?}");
    assert!(!call.iter().any(|a| a == "--agents"), "{call:?}");
    assert!(!call.iter().any(|a| a == "--strict-mcp-config"), "{call:?}");
}

/// A Stop that lands while an own-loop turn waits on its final, text-only
/// reply ends the turn `aborted` once the reply is logged, never `end_turn`.
#[test]
fn a_plugin_aborts_a_turn_waiting_on_its_final_reply() {
    // Only the asker's held turn and the target's slow reply.
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("answer slowly"));
        then.status(200)
            .delay(Duration::from_secs(2))
            .header("content-type", "text/event-stream")
            .body(text_sse("late words"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let cwd = tempfile::tempdir().unwrap();
    let target = new_session(&s, cwd.path());
    let (status, body) = post(
        &s,
        &format!("/sessions/{target}/turns"),
        &json!({"text": "answer slowly"}),
    );
    assert_eq!(status, 202, "{body}");
    wait_until(HANG_GUARD, "the turn's request", || {
        log_items(&s, &target)
            .iter()
            .any(|it| it["item"] == "route")
            .then_some(())
    });

    assert_eq!(
        hello_call(&s, &asker, "hello_abort", json!({"session": target})),
        json!({})
    );
    let items = wait_until(HANG_GUARD, "the aborted turn.done", || {
        let items = log_items(&s, &target);
        (items.last()?["item"] == "turn.done").then_some(items)
    });
    assert_eq!(
        items.last().unwrap()["data"]["stop"]["reason"],
        "aborted",
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|it| it["item"] == "assistant" && it.to_string().contains("late words")),
        "the reply is kept: {items:?}"
    );
}

/// `Host::set_session_tools` reaches the session's next turn, narrowing or
/// widening it, leaves a turn already running with the tools it started
/// with, and refuses a session that is gone.
#[test]
fn a_plugin_sets_a_sessions_tools_from_its_next_turn() {
    let seen = Bodies::default();
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    let in_flight = |body: &str| body.contains("in flight") && !body.contains("\"role\":\"tool\"");
    let record = seen.clone();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                let other = !body.contains("hold on") && !in_flight(&body);
                if other {
                    record.lock().unwrap().push(body);
                }
                other
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = agent_file(agents.path(), "editable", "", "E.");
    let has = |names: &[String], tool: &str| names.iter().any(|n| n == tool);

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "turn one", "agent": path, "cwd": cwd.path().to_str().unwrap()}),
    );
    let id = made["session"].as_str().unwrap().to_string();
    let one = offered(&sent_with(&seen, "turn one"));
    // The running turn's first answer: a wait on itself that holds it.
    let record = seen.clone();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                let first = in_flight(&body);
                if first {
                    record.lock().unwrap().push(body);
                }
                first
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "w1",
                "hello_wait",
                &json!({"session": id, "kinds": ["never"], "timeout_ms": 1500}),
            ));
    });
    assert!(
        has(&one, "hello_echo") && !has(&one, "run_command"),
        "{one:?}"
    );

    let set = |tools: Value, scope: Value| {
        hello_call(
            &s,
            &asker,
            "hello_set_tools",
            json!({"session": id, "tools": tools, "tool_scope": scope}),
        )
    };
    set(json!([]), json!(["Read"]));
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": id, "text": "turn two"}),
    );
    assert_eq!(offered(&sent_with(&seen, "turn two")), ["read_file"]);

    set(json!(["run_command"]), Value::Null);
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": id, "text": "turn three"}),
    );
    let three = offered(&sent_with(&seen, "turn three"));
    assert!(
        has(&three, "run_command") && has(&three, "hello_echo"),
        "{three:?}"
    );

    // A change landing while a turn runs waits for the next one.
    std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_ask",
                json!({"session": id, "text": "in flight", "mode": "bypassPermissions"}),
            )
        });
        wait_until(HANG_GUARD, "the running turn's call", || {
            log_items(&s, &id)
                .iter()
                .any(|it| it["item"] == "tool.call" && it["data"]["name"] == "hello_wait")
                .then_some(())
        });
        set(json!([]), json!(["Read"]));
        running.join().unwrap();
    });
    let sent = seen.lock().unwrap().clone();
    let second = sent
        .iter()
        .rfind(|b| b.contains("in flight"))
        .expect("the running turn's second request");
    let second = offered(&serde_json::from_str(second).unwrap());
    assert!(
        has(&second, "run_command") && has(&second, "hello_echo"),
        "{second:?}"
    );
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": id, "text": "turn five"}),
    );
    assert_eq!(offered(&sent_with(&seen, "turn five")), ["read_file"]);

    // No `tool_scope` keeps the cap: only `null` clears it.
    hello_call(
        &s,
        &asker,
        "hello_set_tools",
        json!({"session": id, "tools": ["run_command"]}),
    );
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": id, "text": "turn six"}),
    );
    assert_eq!(offered(&sent_with(&seen, "turn six")), ["read_file"]);

    let (status, _, _) = request(
        s.addr,
        format!(
            "DELETE /sessions/{id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
            s.token
        )
        .as_bytes(),
    );
    assert_eq!(status, 200);
    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_set_tools",
        json!({"session": id, "tools": []}),
    );
    assert!(is_error, "{content}");
    assert!(content.contains("no such session"), "{content}");
}

/// A cap that keeps an MCP tool runs the file inline, its scoped `tools`
/// list the CLI's own cut, since the CLI's allow rules would let any tool
/// of the file's line through, its hooks and server objects carried whole;
/// a block in YAML Omnix cannot carry is refused at creation; a `*` cap
/// caps nothing.
#[cfg(unix)]
#[test]
fn a_cap_over_mcp_tools_goes_to_the_claude_cli_inline() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    let claude = fake_claude(home.path());
    write_cli_config(home.path(), &provider.base_url(), &claude);
    let s = serve(home.path());
    let (asker, _keep) = asker_on(&s, "hold");
    let cwd = tempfile::tempdir().unwrap();
    let agents = cwd.path().join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    let cwd_text = cwd.path().to_str().unwrap();
    let flag = |call: &[String], name: &str| {
        call.iter()
            .position(|a| a == name)
            .map(|at| call[at + 1].clone())
    };

    let open = agent_file(&agents, "wide", "", "W.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "inline cut", "agent": open, "cwd": cwd_text,
               "tool_scope": ["Read", "mcp__github__search"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().expect("the CLI ran");
    let defs: Value = serde_json::from_str(&flag(call, "--agents").expect("--agents")).unwrap();
    assert_eq!(
        defs["wide"]["tools"],
        json!(["Read", "mcp__github__search"]),
        "{defs}"
    );
    assert_eq!(flag(call, "--agent").as_deref(), Some("wide"), "{call:?}");
    assert!(!call.iter().any(|a| a == "--strict-mcp-config"), "{call:?}");

    // A cap with no MCP tool that keeps Agent goes inline too, so the
    // Omnix spawn tool reaches the CLI in place of its own Agent.
    let spawner = agent_file(&agents, "spawner", "tools: Read, Agent\n", "S.");
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "spawning without mcp", "agent": spawner, "cwd": cwd_text,
               "tool_scope": ["Read", "Agent"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    let defs: Value = serde_json::from_str(&flag(call, "--agents").expect("--agents")).unwrap();
    assert_eq!(
        defs["spawner"]["tools"],
        json!([
            "Read",
            "mcp__omnix__spawn_agent",
            "mcp__omnix__agent_wait",
            "mcp__omnix__agent_send",
            "mcp__omnix__agent_stop"
        ]),
        "{defs}"
    );
    let refused = flag(call, "--disallowedTools").unwrap_or_default();
    assert!(refused.split(',').any(|t| t == "Agent"), "{refused}");
    assert!(refused.split(',').any(|t| t == "Task"), "{refused}");
    assert!(!refused.contains("mcp__omnix__spawn_agent"), "{refused}");

    // A cap keeping Agent spawns through Omnix alone: the CLI's own Agent
    // and Task are refused, the bridge's spawn tool stays.
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "spawning cut", "agent": open, "cwd": cwd_text,
               "tool_scope": ["Agent", "Read", "mcp__github__search"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    let defs: Value = serde_json::from_str(&flag(call, "--agents").expect("--agents")).unwrap();
    assert_eq!(
        defs["wide"]["tools"],
        json!([
            "mcp__omnix__spawn_agent",
            "mcp__omnix__agent_wait",
            "mcp__omnix__agent_send",
            "mcp__omnix__agent_stop",
            "Read",
            "mcp__github__search"
        ]),
        "{defs}"
    );
    let refused: Vec<String> = flag(call, "--disallowedTools")
        .unwrap_or_default()
        .split(',')
        .map(String::from)
        .collect();
    assert!(refused.iter().any(|t| t == "Agent"), "{refused:?}");
    assert!(refused.iter().any(|t| t == "Task"), "{refused:?}");
    assert!(
        !refused.iter().any(|t| t == "mcp__omnix__spawn_agent"),
        "{refused:?}"
    );

    // A hooks block and a server object go inline whole: the definition
    // holds the same JSON the file's YAML reads as.
    let objects = agent_file(
        &agents,
        "objects",
        "hooks:\n  PreToolUse:\n    - matcher: Bash\n      hooks:\n        - type: command\n          command: ./guard.sh\nmcpServers:\n  - custom:\n      command: gh\n      args: [\"mcp\"]\n",
        "O.",
    );
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "carried inline", "agent": objects, "cwd": cwd_text,
               "tool_scope": ["Read", "mcp__custom"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    let defs: Value = serde_json::from_str(&flag(call, "--agents").expect("--agents")).unwrap();
    assert_eq!(
        defs["objects"]["hooks"],
        json!({"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "./guard.sh"}]}]}),
        "{defs}"
    );
    assert_eq!(
        defs["objects"]["mcpServers"],
        json!([{"custom": {"command": "gh", "args": ["mcp"]}}]),
        "{defs}"
    );
    assert_eq!(
        defs["objects"]["tools"],
        json!(["Read", "mcp__custom"]),
        "{defs}"
    );

    // A file naming an MCP server omnix would shadow the bridge: refused.
    let shadow = agent_file(&agents, "shadow", "mcpServers:\n  - omnix\n", "S.");
    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "never runs", "agent": shadow, "cwd": cwd_text}),
    );
    assert!(is_error, "{content}");
    assert!(
        content.contains("would shadow Omnix's own bridge"),
        "{content}"
    );

    // A block in YAML Omnix cannot carry is refused under such a cap.
    let anchored = agent_file(
        &agents,
        "anchored",
        "hooks:\n  PreToolUse: &guard\n    - matcher: Bash\n",
        "A.",
    );
    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "never runs", "agent": anchored, "cwd": cwd_text,
               "tool_scope": ["Read", "mcp__custom"]}),
    );
    assert!(is_error, "{content}");
    assert!(
        content.contains("YAML Omnix cannot carry inline"),
        "{content}"
    );

    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "star cap", "agent": open, "cwd": cwd_text, "tool_scope": ["*"]}),
    );
    let calls = cli_calls(home.path());
    let call = calls.last().unwrap();
    assert!(!call.iter().any(|a| a == "--strict-mcp-config"), "{call:?}");
    assert!(!call.iter().any(|a| a == "--agents"), "{call:?}");
    assert_eq!(flag(call, "--tools"), None, "{call:?}");
}

/// An MCP cap reaches a capped parent's children on the `claude_code`
/// route: a typed child and an untyped one each run inline with the cut
/// `tools` list.
#[cfg(unix)]
#[test]
fn an_mcp_cap_runs_every_child_inline_in_the_claude_cli() {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    let spawning = |req: &HttpMockRequest| {
        let body = body_str(req);
        body.contains("spawn kids").then_some(body)
    };
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                spawning(req).is_some_and(|b| !b.contains("\"role\":\"tool\""))
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "spawn-one",
                "spawn_agent",
                &json!({"task": "typed task", "description": "t", "subagent_type": "scout", "capability": "cli"}),
            ));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                spawning(req).is_some_and(|b| b.contains("spawn-one") && !b.contains("spawn-two"))
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "spawn-two",
                "spawn_agent",
                &json!({"task": "untyped task", "description": "u", "capability": "cli"}),
            ));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                spawning(req).is_some_and(|b| b.contains("spawn-two"))
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("both done"));
    });
    let home = tempfile::tempdir().unwrap();
    let claude = fake_claude(home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{}\"\n\n[providers.claude_code]\nbinary = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n\n[routes.cli]\ncandidates = [{{ provider = \"claude_code\", model = \"claude-test\" }}]\n",
            provider.base_url(),
            claude.display()
        ),
    )
    .unwrap();
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (lead_dir, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let agents = cwd.path().join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    agent_file(&agents, "scout", "", "Scout.");
    let lead = agent_file(lead_dir.path(), "lead", "", "Lead.");

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "spawn kids", "agent": lead, "cwd": cwd.path().to_str().unwrap(),
               "tool_scope": ["Agent", "Read", "mcp__github__search"], "mode": "bypassPermissions"}),
    );
    assert_eq!(made["idle"], true, "{made}");
    let calls = cli_calls(home.path());
    let untyped = calls
        .iter()
        .find(|c| {
            c.windows(2)
                .any(|w| w[0] == "--agent" && w[1] == "general-purpose")
        })
        .unwrap();
    let at = untyped.iter().position(|a| a == "--agents").unwrap();
    let defs: Value = serde_json::from_str(&untyped[at + 1]).unwrap();
    assert_eq!(
        defs["general-purpose"]["prompt"],
        "You are a general-purpose subagent of this session."
    );
    for name in ["scout", "general-purpose"] {
        let call = calls
            .iter()
            .find(|c| c.windows(2).any(|w| w[0] == "--agent" && w[1] == name))
            .unwrap_or_else(|| panic!("no CLI ran as {name}: {calls:?}"));
        let at = call
            .iter()
            .position(|a| a == "--agents")
            .unwrap_or_else(|| panic!("{name} went without --agents: {call:?}"));
        let defs: Value = serde_json::from_str(&call[at + 1]).unwrap();
        assert_eq!(
            defs[name]["tools"],
            json!([
                "mcp__omnix__spawn_agent",
                "mcp__omnix__agent_wait",
                "mcp__omnix__agent_send",
                "mcp__omnix__agent_stop",
                "Read",
                "mcp__github__search"
            ]),
            "{name}: {defs}"
        );
        assert!(
            defs[name]["disallowedTools"]
                .as_array()
                .is_some_and(|d| d.iter().any(|t| t == "Agent")),
            "{name} may not spawn: {defs}"
        );
        assert!(
            defs[name]["prompt"].as_str().is_some_and(|p| !p.is_empty()),
            "{name} has no prompt: {defs}"
        );
    }
}

/// A file the CLI cannot find goes inline even with no cap, and a block it
/// cannot carry fails the turn there too, never dropped silently.
#[cfg(unix)]
#[test]
fn an_uncarried_block_fails_every_inline_turn() {
    let provider = holding_provider(Bodies::default());
    let home = tempfile::tempdir().unwrap();
    let claude = fake_claude(home.path());
    write_cli_config(home.path(), &provider.base_url(), &claude);
    let s = serve(home.path());
    let (asker, _keep) = asker_on(&s, "hold");
    let (elsewhere, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = agent_file(
        elsewhere.path(),
        "hidden",
        "hooks:\n  PreToolUse: &guard\n    - matcher: Bash\n",
        "H.",
    );

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "no cap at all", "agent": path, "cwd": cwd.path().to_str().unwrap()}),
    );
    let items = log_items(&s, made["session"].as_str().unwrap());
    let error = items
        .iter()
        .find(|it| it["item"] == "error" && it["data"]["hook"] != true)
        .unwrap_or_else(|| panic!("no error item: {items:?}"));
    assert!(
        error["data"]["message"]
            .as_str()
            .unwrap()
            .contains("YAML Omnix cannot carry inline"),
        "{error}"
    );
    assert_eq!(items.last().unwrap()["data"]["stop"]["reason"], "error");
    assert!(cli_calls(home.path()).is_empty(), "the CLI was started");
}

/// A provider that holds `hold on` for 20 s, answers the first request of
/// a turn whose text is one of `waits` with a `hello_wait` on `on` that
/// only the turn's Stop or `timeout_ms` ends, and answers any other at
/// once with `ok`, recording each body it answers.
fn waiting_provider(seen: Bodies, waits: &'static [&'static str]) -> MockServer {
    let provider = MockServer::start();
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("hold on"));
        then.status(200)
            .delay(Duration::from_secs(20))
            .header("content-type", "text/event-stream")
            .body(text_sse("slow"));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                let body = body_str(req);
                let other = !body.contains("hold on") && !first_of(&body, waits);
                if other {
                    seen.lock().unwrap().push(body);
                }
                other
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("ok"));
    });
    provider
}

/// Whether `body` is the first request of a turn whose text is one of
/// `waits`: it holds the text and no tool result yet.
fn first_of(body: &str, waits: &[&str]) -> bool {
    waits.iter().any(|w| body.contains(w)) && !body.contains("\"role\":\"tool\"")
}

/// Answers the first request of a turn whose text is `text` with a
/// `hello_wait` on `on` for `timeout_ms`.
fn wait_on_first(provider: &MockServer, text: &'static str, on: &str, timeout_ms: u64) {
    let input = json!({"session": on, "kinds": ["never"], "timeout_ms": timeout_ms});
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| first_of(&body_str(req), &[text]));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("w1", "hello_wait", &input));
    });
}

/// Waits until `id`'s log holds a `hello_wait` call.
fn wait_for_call(s: &Server, id: &str) {
    wait_until(
        Duration::from_secs(10),
        "the turn's hello_wait call",
        || {
            log_items(s, id)
                .iter()
                .any(|it| it["item"] == "tool.call" && it["data"]["name"] == "hello_wait")
                .then_some(())
        },
    );
}

/// A disable aborts the turns the plugin started through its `Host`, and
/// no other: hello's running turn ends `aborted`, while a turn the user
/// started, in a session hello ran an earlier turn in, runs on. A stopped
/// plugin's `Ctx` refuses `abort_turn` itself (`plugin.rs`'s
/// `a_stopped_task_ctx_is_refused_and_its_wait_ends_at_once`), so the host
/// is the one that ends them.
#[test]
fn disabling_a_plugin_aborts_the_turns_it_started_and_no_other() {
    let provider = waiting_provider(Bodies::default(), &["wait here", "spare me"]);
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, keep) = asker(&s);
    wait_on_first(&provider, "wait here", &asker, 30000);
    wait_on_first(&provider, "spare me", &asker, 30000);
    let target = new_session(&s, keep.path());
    let spared = new_session(&s, keep.path());
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": spared, "text": "quick"}),
    );
    let (status, body) = post(
        &s,
        &format!("/sessions/{spared}/turns"),
        &json!({"text": "spare me", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 202, "{body}");
    wait_for_call(&s, &spared);

    std::thread::scope(|scope| {
        let asked = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_ask",
                json!({"session": target, "text": "wait here", "mode": "bypassPermissions"}),
            )
        });
        wait_for_call(&s, &target);
        let (status, body) = post(&s, "/plugins/hello/disable", &json!({}));
        assert_eq!(status, 200, "{body}");
        let items = wait_until(HANG_GUARD, "the aborted turn.done", || {
            let items = log_items(&s, &target);
            (items.last()?["item"] == "turn.done").then_some(items)
        });
        assert_eq!(
            items.last().unwrap()["data"]["stop"]["reason"],
            "aborted",
            "{items:?}"
        );
        assert_eq!(asked.join().unwrap()["idle"], true);
    });

    // An abort would end the spared turn's wait within 100 ms.
    std::thread::sleep(Duration::from_millis(1000));
    let items = log_items(&s, &spared);
    let done = items.iter().filter(|it| it["item"] == "turn.done").count();
    assert_eq!(done, 1, "only hello's earlier turn ended: {items:?}");
    assert!(
        !items.iter().any(|it| it["item"] == "tool.result"),
        "{items:?}"
    );
    assert!(
        !log_items(&s, &asker)
            .iter()
            .any(|it| it["item"] == "turn.done"),
        "the asker's own turn runs on"
    );
}

/// `Host::set_session_agent` points a session at a moved agent file from
/// its next turn on, keeping its history: a turn in flight keeps the file
/// it started with, the next turn runs as the new file and records its
/// path and hash, and a session that is gone is refused.
#[test]
fn a_renamed_agent_file_reaches_the_sessions_next_turn() {
    let seen = Bodies::default();
    let provider = waiting_provider(seen.clone(), &["in flight"]);
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let (asker, _keep) = asker(&s);
    let (agents, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let old = agent_file(agents.path(), "old", "", "PROMPT OLD");

    let made = hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"text": "turn one", "agent": old, "cwd": cwd.path().to_str().unwrap()}),
    );
    let id = made["session"].as_str().unwrap().to_string();
    wait_on_first(&provider, "in flight", &id, 1500);
    let system = |text: &str| {
        sent_with(&seen, text)["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let recorded = |text: &str| {
        log_items(&s, &id)
            .into_iter()
            .find(|it| it["item"] == "user" && it["data"]["text"] == text)
            .unwrap()["data"]["main_agent"]
            .clone()
    };

    // The rename lands while a turn runs: that turn keeps the old file.
    let mut new = String::new();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            hello_call(
                &s,
                &asker,
                "hello_ask",
                json!({"session": id, "text": "in flight", "mode": "bypassPermissions"}),
            )
        });
        wait_for_call(&s, &id);
        // Checked against the next turn: no agent then means no cap.
        assert_eq!(
            hello_call(
                &s,
                &asker,
                "hello_set_agent",
                json!({"session": id, "agent": null}),
            ),
            json!({})
        );
        let (is_error, content) = bridge_tool(
            &s,
            &asker,
            "hello_set_tools",
            json!({"session": id, "tools": [], "tool_scope": ["Read"]}),
        );
        assert!(is_error, "{content}");
        assert!(content.contains("a tool_scope needs an agent"), "{content}");
        new = agent_file(agents.path(), "new", "", "PROMPT NEW");
        assert_eq!(
            hello_call(
                &s,
                &asker,
                "hello_set_agent",
                json!({"session": id, "agent": new}),
            ),
            json!({})
        );
        running.join().unwrap();
    });
    let items = log_items(&s, &id);
    assert_eq!(items.last().unwrap()["item"], "turn.done", "{items:?}");
    assert_ne!(
        items.last().unwrap()["data"]["stop"]["reason"],
        "error",
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|it| it["item"] == "session.agent" && it["data"]["path"] == new.as_str()),
        "{items:?}"
    );
    let second = seen
        .lock()
        .unwrap()
        .iter()
        .rfind(|b| b.contains("in flight"))
        .cloned()
        .expect("the running turn's second request");
    let second: Value = serde_json::from_str(&second).unwrap();
    let second = second["messages"][0]["content"].as_str().unwrap();
    assert!(second.ends_with("PROMPT OLD"), "{second}");
    let in_flight = recorded("in flight");
    assert_eq!(in_flight["agent"]["path"], old.as_str(), "{in_flight}");

    // The old file is gone, as a rename leaves it; the next turn runs as
    // the new one and records it.
    std::fs::remove_file(&old).unwrap();
    hello_call(
        &s,
        &asker,
        "hello_ask",
        json!({"session": id, "text": "turn three"}),
    );
    let three = system("turn three");
    assert!(three.ends_with("PROMPT NEW"), "{three}");
    let next = recorded("turn three");
    assert_eq!(next["agent"]["path"], new.as_str(), "{next}");
    assert!(
        next["hash"].as_str().is_some_and(|h| !h.is_empty()),
        "{next}"
    );
    assert_ne!(next["hash"], in_flight["hash"], "{next}");

    let (status, _, _) = request(
        s.addr,
        format!(
            "DELETE /sessions/{id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
            s.token
        )
        .as_bytes(),
    );
    assert_eq!(status, 200);
    let (is_error, content) = bridge_tool(
        &s,
        &asker,
        "hello_set_agent",
        json!({"session": id, "agent": new}),
    );
    assert!(is_error, "{content}");
    assert!(content.contains("no such session"), "{content}");
}

// ---- A plugin answers an approval in a session it drives.

/// A provider that asks for one `apply_patch` of new.txt, then answers
/// `done` once the call's result is in the transcript.
fn patch_provider() -> MockServer {
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| !body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    mock
}

/// The `tool_call_id` of the call `id` parks on, once the row reads parked.
fn parked_call(s: &Server, id: &str) -> String {
    wait_until(HANG_GUARD, "the approval", || {
        let items = log_items(s, id);
        let asked = items
            .iter()
            .rev()
            .find(|it| it["item"] == "approval.needed")?;
        let parked = get(s, &format!("/sessions/{id}/wait?until=parked&timeout=1")).0 == 200;
        parked.then(|| asked["data"]["tool_call_id"].as_str().unwrap().to_string())
    })
}

/// hello's `start` route: a session it makes, with a turn it starts.
fn hello_started(s: &Server, cwd: &Path) -> String {
    let (status, body) = post(
        s,
        "/plugins/hello/start",
        &json!({"text": "add a file", "cwd": cwd.to_str().unwrap()}),
    );
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_string()
}

fn decision_of(items: &[Value]) -> Value {
    items
        .iter()
        .find(|it| it["item"] == "decision")
        .cloned()
        .unwrap_or_else(|| panic!("no decision in {items:?}"))
}

/// `Host::decide` through hello's own route: an allow in a session hello
/// made runs the call, is logged with `origin: "plugin:hello"`, and is
/// never remembered though the plugin asked.
#[test]
fn a_plugin_allows_a_call_parked_in_a_session_it_made() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let id = hello_started(&s, cwd.path());
    let call = parked_call(&s, &id);

    let (status, body) = post(
        &s,
        "/plugins/hello/answer",
        &json!({"session": id, "turn": "", "tool_call_id": call, "allow": true, "remember": true}),
    );
    assert_eq!(status, 204, "{body}");
    let items = turn_done(&s, &id, 1);
    let decision = decision_of(&items);
    assert_eq!(decision["data"]["allow"], true, "{decision}");
    assert_eq!(decision["data"]["remember"], false, "{decision}");
    assert_eq!(decision["data"]["origin"], "plugin:hello", "{decision}");
    assert!(cwd.path().join("new.txt").exists(), "{items:?}");
}

/// `POST /plugins/{id}/decide`, the desktop bundle's `api.decide`: a
/// denial with a note in a session hello made keeps the note on the
/// `decision` and in the call's result, and the call never runs.
#[test]
fn a_plugin_denies_with_a_note_through_its_decide_route() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let id = hello_started(&s, cwd.path());
    let call = parked_call(&s, &id);

    let note = "not in this folder";
    let (status, body) = post(
        &s,
        "/plugins/hello/decide",
        &json!({"session": id, "turn": "", "tool_call_id": call, "allow": false, "note": note}),
    );
    assert_eq!(status, 204, "{body}");
    let items = turn_done(&s, &id, 1);
    let decision = decision_of(&items);
    assert_eq!(decision["data"]["allow"], false, "{decision}");
    assert_eq!(decision["data"]["note"], note, "{decision}");
    assert_eq!(decision["data"]["origin"], "plugin:hello", "{decision}");
    let result = items.iter().find(|it| it["item"] == "tool.result").unwrap();
    assert!(
        result["data"]["content"].to_string().contains(note),
        "{result}"
    );
    assert!(!cwd.path().join("new.txt").exists());
}

/// A session the plugin neither made nor started a turn in is not its to
/// answer: both its route and `Host::decide` are refused with a 403, and
/// the park is left for the user's own card.
#[test]
fn a_plugin_cannot_decide_in_a_session_it_does_not_drive() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let id = new_session(&s, cwd.path());
    let (status, body) = post(
        &s,
        &format!("/sessions/{id}/turns"),
        &json!({"text": "add a file"}),
    );
    assert_eq!(status, 202, "{body}");
    let call = parked_call(&s, &id);

    let ask = json!({"session": id, "tool_call_id": call, "allow": true});
    let (status, body) = post(&s, "/plugins/hello/decide", &ask);
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("hello"), "{body}");
    let (status, body) = post(&s, "/plugins/hello/answer", &ask);
    assert_eq!(status, 403, "{body}");
    assert!(
        !log_items(&s, &id).iter().any(|it| it["item"] == "decision"),
        "a refused decide logs nothing"
    );

    let (status, body) = post(
        &s,
        &format!("/sessions/{id}/decisions"),
        &json!({"turn": "", "tool_call_id": call, "allow": false}),
    );
    assert_eq!(status, 204, "the park is still the user's: {body}");
    let decision = decision_of(&turn_done(&s, &id, 1));
    assert!(decision["data"]["origin"].is_null(), "{decision}");
}

/// A disabled plugin decides nothing: its decide route is a 404 like its
/// other routes, `GET decide` is the host's name and never the plugin's,
/// and a stopped `Ctx` refuses `Host::decide` (`plugin.rs`'s
/// `a_stopped_task_ctx_is_refused_and_its_wait_ends_at_once`).
#[test]
fn a_disabled_plugin_cannot_decide() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let id = hello_started(&s, cwd.path());
    let call = parked_call(&s, &id);
    let (status, _, _) = get(&s, "/plugins/hello/decide");
    assert_eq!(status, 404);

    let (status, body) = post(&s, "/plugins/hello/disable", &json!({}));
    assert_eq!(status, 200, "{body}");
    let ask = json!({"session": id, "tool_call_id": call, "allow": true});
    let (status, body) = post(&s, "/plugins/hello/decide", &ask);
    assert_eq!(status, 404, "{body}");
    assert!(
        !log_items(&s, &id).iter().any(|it| it["item"] == "decision"),
        "a disabled plugin logs no decision"
    );
}

/// A child agent of a session a plugin drives is the plugin's to answer
/// too (the lineage walk, `Sessions::drives`): hello's session spawns a
/// background child whose `apply_patch` parks, and hello's decide route
/// allows it.
#[test]
fn a_plugin_decides_for_a_child_agent_of_a_session_it_drives() {
    const CHILD: &str = "CHILD_TASK_FOR_HOST_DECIDE";
    let patch = "*** Begin Patch\n*** Add File: child.txt\n+hi\n*** End Patch\n";
    let provider = MockServer::start();
    let tool_role = |req: &HttpMockRequest| body_str(req).contains("\"role\":\"tool\"");
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                !tool_role(req) && !body_str(req).contains(CHILD)
            });
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse(
                "s1",
                "spawn_agent",
                &json!({"task": CHILD, "background": true}),
            ));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| !tool_role(req) && body_str(req).contains(CHILD));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("p1", "apply_patch", &json!({"patch": patch})));
    });
    provider.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(tool_role);
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let root = hello_started(&s, cwd.path());

    let spawn = parked_call(&s, &root);
    let (status, body) = post(
        &s,
        "/plugins/hello/decide",
        &json!({"session": root, "tool_call_id": spawn, "allow": true}),
    );
    assert_eq!(status, 204, "{body}");
    let child = wait_until(HANG_GUARD, "the child's id", || {
        log_items(&s, &root)
            .iter()
            .find(|it| it["item"] == "tool.result" && it["data"]["id"] == spawn.as_str())
            .and_then(|it| it["data"]["content"]["child_id"].as_str().map(String::from))
    });

    let call = parked_call(&s, &child);
    let (status, body) = post(
        &s,
        "/plugins/hello/decide",
        &json!({"session": child, "tool_call_id": call, "allow": true}),
    );
    assert_eq!(status, 204, "{body}");
    let items = turn_done(&s, &child, 1);
    let decision = decision_of(&items);
    assert_eq!(decision["data"]["origin"], "plugin:hello", "{decision}");
    assert!(cwd.path().join("child.txt").exists(), "{items:?}");
}

/// `GET /plugins/{id}/owns/{session}` answers
/// whether the plugin drives a session by the decide route's rule, which
/// the desktop asks before it opens a session for a bundle's
/// `api.openSession`: 204 for a session hello made, 403 for the user's,
/// 404 for a malformed id, another method or a disabled plugin.
#[test]
fn a_plugin_owns_a_session_it_drives_and_no_other() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let s = serve(home.path());
    let cwd = tempfile::tempdir().unwrap();
    let mine = hello_started(&s, cwd.path());
    let users = new_session(&s, cwd.path());

    let (status, _, body) = get(&s, &format!("/plugins/hello/owns/{mine}"));
    assert_eq!(status, 204, "{body}");
    let (status, _, body) = get(&s, &format!("/plugins/hello/owns/{users}"));
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("hello"), "{body}");
    let (status, _, _) = get(&s, "/plugins/hello/owns/..%2Fsecrets");
    assert_eq!(status, 404);
    let (status, _, _) = get(&s, "/plugins/hello/owns/not-a-run");
    assert_eq!(status, 404);
    let (status, body) = post(&s, &format!("/plugins/hello/owns/{mine}"), &json!({}));
    assert_eq!(status, 404, "owns is the host's under every method: {body}");

    let (status, body) = post(&s, "/plugins/hello/disable", &json!({}));
    assert_eq!(status, 200, "{body}");
    let (status, _, _) = get(&s, &format!("/plugins/hello/owns/{mine}"));
    assert_eq!(status, 404, "a disabled plugin owns nothing");
}

/// Who drives a session
/// survives a restart, and never reaches a fork. The `session` item of a
/// session hello made carries `plugin: "hello"`; so does the `user` item of
/// a turn hello started, in hello's session and in one the user made; a
/// fork of either drops it, so `owns` and `decide` refuse the fork; and a
/// fresh server on the same home answers both from the log, the user's
/// own session still refused.
#[test]
fn a_plugins_ownership_survives_a_restart_and_never_reaches_a_fork() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let cwd = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let finished = |s: &Server, id: &str| {
        let call = parked_call(s, id);
        let (status, body) = post(
            s,
            "/plugins/hello/decide",
            &json!({"session": id, "tool_call_id": call, "allow": true}),
        );
        assert_eq!(status, 204, "{body}");
        turn_done(s, id, 1);
    };
    let (mine, driven, users) = {
        let s = serve(home.path());
        let mine = hello_started(&s, cwd.path());
        let users = new_session(&s, cwd.path());
        let driven = new_session(&s, other.path());
        let (status, body) = post(
            &s,
            "/plugins/hello/start",
            &json!({"text": "add a file", "session": driven}),
        );
        assert_eq!(status, 200, "{body}");
        // `start` answers before its turn logs the `user`
        // item, so the item is polled for, bounded, never read once.
        let item = |id: &str, kind: &str| {
            wait_until(HANG_GUARD, kind, || {
                log_items(&s, id).into_iter().find(|it| it["item"] == kind)
            })
        };
        assert_eq!(item(&mine, "session")["data"]["plugin"], "hello");
        assert_eq!(item(&mine, "user")["data"]["plugin"], "hello");
        assert!(item(&driven, "session")["data"]["plugin"].is_null());
        assert_eq!(item(&driven, "user")["data"]["plugin"], "hello");
        assert!(item(&users, "session")["data"]["plugin"].is_null());
        finished(&s, &mine);
        finished(&s, &driven);

        for source in [&mine, &driven] {
            let (status, body) = post(&s, &format!("/sessions/{source}/fork"), &json!({}));
            assert_eq!(status, 200, "{body}");
            let fork = serde_json::from_str::<Value>(&body).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(
                log_items(&s, &fork)
                    .iter()
                    .all(|it| it["data"].get("plugin").is_none()),
                "a fork carries no plugin"
            );
            let (status, _, body) = get(&s, &format!("/plugins/hello/owns/{fork}"));
            assert_eq!(status, 403, "a fork is the user's: {body}");
            let (status, body) = post(
                &s,
                "/plugins/hello/decide",
                &json!({"session": fork, "tool_call_id": "c1", "allow": true}),
            );
            assert_eq!(status, 403, "{body}");
        }
        (mine, driven, users)
    };

    let s = serve(home.path());
    for id in [&mine, &driven] {
        let (status, _, body) = get(&s, &format!("/plugins/hello/owns/{id}"));
        assert_eq!(status, 204, "the log says hello drives it: {body}");
        let (status, body) = post(
            &s,
            "/plugins/hello/decide",
            &json!({"session": id, "tool_call_id": "c1", "allow": true}),
        );
        assert_ne!(status, 403, "decide reads the log too: {body}");
    }
    let (status, _, body) = get(&s, &format!("/plugins/hello/owns/{users}"));
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(
        &s,
        "/plugins/hello/decide",
        &json!({"session": users, "tool_call_id": "c1", "allow": true}),
    );
    assert_eq!(status, 403, "{body}");
}

/// A mods folder with one mod whose `tool.check` asks every
/// call with `decider: "person"`.
fn person_mods() -> tempfile::TempDir {
    let mods = tempfile::tempdir().unwrap();
    let dir = mods.path().join("person");
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        r#"{"name": "person", "version": "1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.ts"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/register.ts"),
        "export const register = on => { on('tool.check', ($, e) => ({ decision: 'ask', decider: 'person', reason: 'a person decides' })) }",
    )
    .unwrap();
    mods
}

/// A `decider: "person"` park is a plugin's to decide only in a
/// session it created. In the user's session, where it only started a
/// turn, its decide is a 403 and the park stays the user's; in its own
/// session its allow runs the call.
#[test]
fn a_plugin_decides_a_person_park_only_in_a_session_it_created() {
    let provider = patch_provider();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &provider.base_url());
    let mods = person_mods();
    let s = serve_env(
        home.path(),
        &[("OMNIX_MOD_DIRS", mods.path().to_str().unwrap())],
    );

    let users_cwd = tempfile::tempdir().unwrap();
    let users = new_session(&s, users_cwd.path());
    let (status, body) = post(
        &s,
        "/plugins/hello/start",
        &json!({"text": "add a file", "session": users}),
    );
    assert_eq!(status, 200, "{body}");
    let call = parked_call(&s, &users);
    let asked = log_items(&s, &users)
        .into_iter()
        .find(|it| it["item"] == "approval.needed")
        .unwrap();
    assert_eq!(asked["data"]["decider"], "person", "{asked}");
    let ask = json!({"session": users, "tool_call_id": call, "allow": true});
    let (status, body) = post(&s, "/plugins/hello/decide", &ask);
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&s, "/plugins/hello/answer", &ask);
    assert_eq!(status, 403, "{body}");
    assert!(!users_cwd.path().join("new.txt").exists());
    let (status, body) = post(
        &s,
        &format!("/sessions/{users}/decisions"),
        &json!({"turn": "", "tool_call_id": call, "allow": false}),
    );
    assert_eq!(status, 204, "the park is still the user's: {body}");
    turn_done(&s, &users, 1);

    let mine_cwd = tempfile::tempdir().unwrap();
    let mine = hello_started(&s, mine_cwd.path());
    let call = parked_call(&s, &mine);
    let (status, body) = post(
        &s,
        "/plugins/hello/decide",
        &json!({"session": mine, "tool_call_id": call, "allow": true}),
    );
    assert_eq!(status, 204, "{body}");
    turn_done(&s, &mine, 1);
    assert!(mine_cwd.path().join("new.txt").exists());
}

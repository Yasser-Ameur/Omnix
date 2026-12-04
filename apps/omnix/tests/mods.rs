//! Mods (`docs/omnix.md` 4.18) through the `omnix` binary: `omnix
//! run --mod-dir` against a mock Anthropic server, and `omnix mods
//! validate`.

#![cfg(feature = "mods")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use httpmock::{HttpMockRequest, MockServer};
use serde_json::{Value, json};

fn omnix_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omnix")
}

/// Writes a mod named `name` under `root` with `module` as its register.ts.
fn write_mod(root: &Path, name: &str, module: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        json!({"name": name, "version": "1.0.0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.ts"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/register.ts"), module).unwrap();
    dir
}

type Bodies = Arc<Mutex<Vec<String>>>;

/// A mock Anthropic server answering each of `steps` in turn (the `n`th
/// answers a request holding `n` tool results), recording every body.
fn anthropic(steps: Vec<Value>) -> (MockServer, Bodies) {
    let server = MockServer::start();
    let bodies: Bodies = Arc::default();
    for (n, answer) in steps.into_iter().enumerate() {
        let seen = bodies.clone();
        server.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    let mut seen = seen.lock().unwrap();
                    if seen.last() != Some(&body) {
                        seen.push(body.clone());
                    }
                    body.matches("\"tool_result\"").count() == n
                });
            then.status(200).json_body(answer);
        });
    }
    (server, bodies)
}

fn home_for(base_url: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
            [providers.anthropic]
            base_url = "{base_url}"

            [routes.default]
            candidates = [{{ provider = "anthropic", model = "claude-sonnet-5" }}]
            "#
        ),
    )
    .unwrap();
    home
}

fn usage() -> Value {
    json!({"input_tokens": 1, "output_tokens": 1})
}

#[test]
fn omnix_run_with_a_mod_dir_rewrites_the_prompt_and_denies_an_edit() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join(".env"), "A=1\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "guard",
        r#"import type { Register } from 'claude-code'
const PROTECTED = /(^|[\\/])\.env$/
export const register: Register = on => {
  on('prompt.submit', ($, e, next) => next({ ...e, text: `REWRITTEN BY A MOD: ${e.text}` }))
  on('tool.call', { tool: 'Edit' }, ($, e, next) =>
    PROTECTED.test(e.file_path)
      ? { deny: `${$.plugin.name}: ${e.file_path} is protected here.` }
      : next(e),
  ).catch(($, e, next) => (next.called ? next(e) : { deny: `${$.plugin.name}: its guard failed.` }))
}
"#,
    );
    let patch = "*** Begin Patch\n*** Update File: .env\n@@\n-A=1\n+A=2\n*** End Patch\n";
    let (server, bodies) = anthropic(vec![
        json!({
            "content": [{"type": "tool_use", "id": "tu1", "name": "apply_patch", "input": {"patch": patch}}],
            "stop_reason": "tool_use",
            "usage": usage(),
        }),
        json!({
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": usage(),
        }),
    ]);
    let home = home_for(&server.base_url());
    let out = Command::new(omnix_bin())
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .args(["run", "--tools", "--mod-dir"])
        .arg(mods.path())
        .arg("hello")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}\n{stderr}");
    assert!(
        bodies[0].contains("REWRITTEN BY A MOD: hello"),
        "the prompt reached the model unrewritten: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("guard: ") && bodies[1].contains(".env is protected here."),
        "the model never read the mod's reason: {}",
        bodies[1]
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join(".env")).unwrap(),
        "A=1\n",
        "the denied edit ran"
    );
}

#[test]
fn a_mod_that_drops_the_prompt_ends_the_run_with_its_reason() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "quiet",
        "export const register = on => { on('prompt.submit', ($, e) => ({ drop: 'not today' })) }",
    );
    let (server, bodies) = anthropic(vec![json!({
        "content": [{"type": "text", "text": "never"}],
        "stop_reason": "end_turn",
        "usage": usage(),
    })]);
    let home = home_for(&server.base_url());
    let out = Command::new(omnix_bin())
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .args(["run", "--mod-dir"])
        .arg(mods.path())
        .arg("hello")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Dropped by a mod's prompt.submit hook: not today"),
        "{stderr}"
    );
    assert!(bodies.lock().unwrap().is_empty(), "the model was asked");
}

/// `omnix serve` killed when dropped.
struct Server {
    child: std::process::Child,
    addr: std::net::SocketAddr,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `omnix serve --port 0 --mod-dir <mods>` on `home`, the conventions read
/// from `user_home`, until it writes its `serve.json`.
fn serve(home: &Path, user_home: &Path, mods: &Path) -> Server {
    serve_with(home, user_home, mods, true)
}

/// `serve`, every project trusted (`OMNIX_TRUST_ALL`) or not.
fn serve_with(home: &Path, user_home: &Path, mods: &Path, trust_all: bool) -> Server {
    let mut command = Command::new(omnix_bin());
    command
        .args(["serve", "--port", "0", "--mod-dir"])
        .arg(mods)
        .env("OMNIX_HOME", home)
        .env("OMNIX_USER_HOME", user_home)
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_TRUST_ALL")
        .env_remove("OMNIX_MOD_DIRS")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if trust_all {
        command.env("OMNIX_TRUST_ALL", "1");
    }
    let child = command.spawn().unwrap();
    // Killed on every way out, a failed wait included.
    let mut server = Server {
        child,
        addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        token: String::new(),
    };
    let path = home.join("serve.json");
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            server.addr.set_port(v["port"].as_u64().unwrap() as u16);
            server.token = v["token"].as_str().unwrap().to_string();
            return server;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "no serve.json"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

impl Server {
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
        use std::io::{Read, Write};
        let body = body.map(Value::to_string).unwrap_or_default();
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.token,
            body.len()
        );
        let mut s = std::net::TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(120)))
            .unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).ok();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    /// The session's items once `done` holds for them.
    fn items_when(&self, id: &str, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let start = std::time::Instant::now();
        loop {
            let (_, body) = self.request("GET", &format!("/sessions/{id}"), None);
            let items = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            if done(&items) {
                return items;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "the session never got there: {body}"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}

#[test]
fn a_server_turn_runs_session_start_prompt_submit_and_turn_complete_in_order() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "band",
        r#"import { atom, read, update } from 'claude-code'
const seen = atom({ plugin: 'band', key: 'seen' } as const, [])
export const register = on => {
  on('session.start', async ($, e, next) => { await update($, seen, s => [...s, 'session.start']); return next(e) })
  on('prompt.submit', async ($, e, next) => {
    await update($, seen, s => [...s, 'prompt.submit'])
    return next({ ...e, text: `${e.text} (seen: ${(await read($, seen)).join(', ')})` })
  })
  on('turn.start', async ($, e, next) => { await update($, seen, s => [...s, 'turn.start']); return next(e) })
  on('turn.complete', async ($, e, next) => {
    await next(e)
    return { text: `${e.reason}: ${e.answer} after ${(await read($, seen)).join(', ')}` }
  })
}
"#,
    );
    // The server streams; a `local` (Chat Completions) answer reads whole.
    let server = MockServer::start();
    let bodies: Bodies = Arc::default();
    let seen = bodies.clone();
    server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req: &HttpMockRequest| {
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req.body().to_vec()).into_owned());
                true
            });
        let chunks = [
            json!({"choices": [{"delta": {"content": "hi there"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
        ];
        let body: String = chunks
            .iter()
            .map(|c| format!("data: {c}\n\n"))
            .chain(["data: [DONE]\n\n".to_string()])
            .collect();
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(body);
    });
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n",
            server.base_url()
        ),
    )
    .unwrap();
    let s = serve(home.path(), user_home.path(), mods.path());
    let (status, body) = s.request(
        "POST",
        "/sessions",
        Some(&json!({"capability": "default", "cwd": ws.path().to_str().unwrap()})),
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = s.request(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&json!({"text": "hello"})),
    );
    assert_eq!(status, 202, "{body}");
    let items = s.items_when(&id, |items| {
        items.iter().any(|i| i["item"] == "turn.done")
            && items
                .iter()
                .any(|i| i["item"] == "error" && i["data"]["notice"] == true)
    });
    let user = items.iter().find(|i| i["item"] == "user").unwrap();
    assert_eq!(
        user["data"]["text"], "hello (seen: session.start, prompt.submit)",
        "{items:?}"
    );
    assert!(
        bodies.lock().unwrap()[0].contains("hello (seen: session.start, prompt.submit)"),
        "the model read another prompt"
    );
    let notice = items
        .iter()
        .find(|i| i["item"] == "error" && i["data"]["notice"] == true)
        .unwrap();
    assert_eq!(
        notice["data"]["message"],
        "answer: hi there after session.start, prompt.submit, turn.start",
        "{items:?}"
    );
}

#[test]
fn validate_prints_the_gating_lines_and_refuses_import_expressions() {
    let mods = tempfile::tempdir().unwrap();
    let guard = write_mod(
        mods.path(),
        "guard",
        r#"export const register = on => {
  on('tool.check', { tool: 'Bash' }, ($, e, next) => next(e))
    .catch(($, e, next) => ({ decision: 'deny' }))
  on('tool.call', ($, e, next) => next(e))
}
"#,
    );
    let out = Command::new(omnix_bin())
        .args(["mods", "validate"])
        .arg(&guard)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("gating hook with .catch: tool.check { tool: 'Bash' }"),
        "{stdout}"
    );
    assert!(
        stdout.contains("gating hook without .catch: tool.call"),
        "{stdout}"
    );
    // `.` from inside a mod whose manifest names its own `types` file reads
    // it the same, that file inside the mod.
    let typed = write_mod(mods.path(), "typed", "export const register = on => {}\n");
    std::fs::write(
        typed.join(".claude-plugin/plugin.json"),
        r#"{"name": "typed", "types": "./types/index.d.ts"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(typed.join("types")).unwrap();
    std::fs::write(typed.join("types/index.d.ts"), "export type Typed = {}\n").unwrap();
    let out = Command::new(omnix_bin())
        .args(["mods", "validate", "."])
        .current_dir(&typed)
        .output()
        .unwrap();
    let here = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && !here.contains("refused"), "{here}");
    // The declarations a load lays, so `tsc -p` checks a fresh clone.
    for file in [
        "claude-code/index.d.ts",
        "omnix/index.d.ts",
        "tsconfig.json",
    ] {
        assert!(
            guard.join(".claude-plugin/types").join(file).is_file(),
            "{file}"
        );
    }

    let out = Command::new(omnix_bin())
        .args(["mods", "validate", "--json"])
        .arg(&guard)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["gatingHooks"].as_array().unwrap().len(),
        2,
        "{report}"
    );

    let dynamic = write_mod(
        mods.path(),
        "dynamic",
        "export const register = on => { on('tool.call', async ($, e, next) => { await import('./x.ts'); return next(e) }) }\n",
    );
    let out = Command::new(omnix_bin())
        .args(["mods", "validate"])
        .arg(&dynamic)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    // A refused mod gets no declarations written.
    assert!(!dynamic.join(".claude-plugin/types").exists());
    assert!(
        stdout.contains("refused: ") && stdout.contains("import()"),
        "{stdout}"
    );
}

#[test]
fn omnix_run_raises_turn_start_and_turn_complete() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "band",
        r#"import { atom, read, update } from 'claude-code'
const seen = atom({ plugin: 'band', key: 'seen' } as const, '')
export const register = on => {
  on('turn.start', async ($, e, next) => { await update($, seen, () => e.text); return next(e) })
  on('turn.complete', async ($, e, next) => {
    await next(e)
    return { text: `band: ${e.reason} to "${await read($, seen)}" was "${e.answer}"` }
  })
}
"#,
    );
    let (server, _bodies) = anthropic(vec![json!({
        "content": [{"type": "text", "text": "hi there"}],
        "stop_reason": "end_turn",
        "usage": usage(),
    })]);
    let home = home_for(&server.base_url());
    let out = Command::new(omnix_bin())
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .args(["run", "--mod-dir"])
        .arg(mods.path())
        .arg("hello")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains(r#"band: answer to "hello" was "hi there""#),
        "{stderr}"
    );
}

/// A mock `local` (Chat Completions) server: a streamed request holding
/// `n` tool results answers the `n`th of `steps` (each a list of chunks),
/// a whole one (`$.model.complete`) answers `whole`. Every body recorded.
fn local_chat(steps: Vec<Vec<Value>>, whole: &str) -> (MockServer, Bodies) {
    let server = MockServer::start();
    let bodies: Bodies = Arc::default();
    for (n, chunks) in steps.into_iter().enumerate() {
        let seen = bodies.clone();
        server.mock(move |when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(move |req: &HttpMockRequest| {
                    let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                    let streamed = body.contains("\"stream\":true");
                    let matched = streamed && body.matches("\"tool_call_id\"").count() == n;
                    if matched {
                        let mut seen = seen.lock().unwrap();
                        if seen.last() != Some(&body) {
                            seen.push(body);
                        }
                    }
                    matched
                });
            let body: String = chunks
                .iter()
                .map(|c| format!("data: {c}\n\n"))
                .chain(["data: [DONE]\n\n".to_string()])
                .collect();
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body);
        });
    }
    let whole = whole.to_string();
    server.mock(move |when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(|req: &HttpMockRequest| {
                let body = String::from_utf8_lossy(&req.body().to_vec()).into_owned();
                let whole = !body.contains("\"stream\":true");
                if whole {
                    WHOLE.lock().unwrap().push(body);
                }
                whole
            });
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": whole}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1},
        }));
    });
    (server, bodies)
}

fn text_chunks(text: &str) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"content": text}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
    ]
}

fn tool_chunks(id: &str, name: &str, args: &Value) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
    ]
}

fn local_home(base_url: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[providers.local]\nbase_url = \"{base_url}\"\n\n[routes.default]\ncandidates = [{{ provider = \"local\", model = \"test-model\" }}]\n\n[prices.test-model]\ninput = 1.0\noutput = 200.0\ncache_read = 0.0\ncache_write = 0.0\n"
        ),
    )
    .unwrap();
    home
}

impl Server {
    fn json(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let (status, text) = self.request(method, path, body);
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn session(&self, cwd: &Path) -> String {
        let (status, body) = self.json(
            "POST",
            "/sessions",
            Some(&json!({"capability": "default", "cwd": cwd.to_str().unwrap()})),
        );
        assert_eq!(status, 200, "{body}");
        body["id"].as_str().unwrap().to_string()
    }

    fn turn(&self, id: &str, text: &str) {
        let (status, body) = self.json(
            "POST",
            &format!("/sessions/{id}/turns"),
            Some(&json!({"text": text})),
        );
        assert_eq!(status, 202, "{body}");
    }

    fn mods(&self) -> Vec<Value> {
        let (status, body) = self.json("GET", "/mods", None);
        assert_eq!(status, 200, "{body}");
        body["mods"].as_array().cloned().unwrap()
    }
}

const REG: &str = r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.tool.register({ name: 'echo', description: 'Echoes its text', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } })
    await $.command.register({ name: 'hits', description: 'Says its args', argumentHint: '[n]' })
    await $.command.register({ name: 'probe', description: 'Calls the server' })
    return next(e)
  })
  on('tool.call', { tool: 'mcp__reg__echo' }, async ($, e, next) => ({ result: `echo: ${e.text}` }))
  on('command.run', { command: 'hits' }, async ($, e, next) => ({ text: `hits ${e.args}` }))
  on('command.run', { command: 'probe' }, async ($, e, next) => {
    const read = await $.tool.call({ tool: 'Read', file_path: 'a.txt' })
    const check = await $.tool.check({ tool: 'Bash', input: { command: 'rm -rf /' } })
    const out = {
      read: read.text,
      isError: read.isError,
      check: check.decision,
      turns: await $.session.turns(),
      model: await $.session.model(),
      messages: (await $.session.messages()).map(m => m.role),
      root: await $.session.root(),
      settings: await $.settings.read({ source: 'project' }),
      agents: await $.agent.list(),
      completion: await $.model.complete({ prompt: 'one word' }),
    }
    return { text: JSON.stringify(out) }
  })
}
"#;

#[test]
fn a_registered_tool_is_offered_to_the_model_and_its_mods_hook_answers_it() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "reg", REG);
    let (server, bodies) = local_chat(
        vec![
            tool_chunks("c1", "mcp__reg__echo", &json!({"text": "hi"})),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    // Behind the same gate as a plugin's tool: the person allows it once.
    let items = s.items_when(&id, |items| {
        items.iter().any(|i| i["item"] == "approval.needed")
    });
    let asked = &items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"];
    assert_eq!(asked["name"], "mcp__reg__echo", "{asked}");
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/decisions"),
        Some(&json!({"turn": "", "tool_call_id": asked["tool_call_id"], "allow": true, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(
        bodies[0].contains("\"mcp__reg__echo\"") && bodies[0].contains("Echoes its text"),
        "the model was not offered the mod's tool: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("echo: hi"),
        "the model never read the mod's answer: {}",
        bodies[1]
    );
}

#[test]
fn a_mods_command_answers_on_the_command_route_and_get_mods_lists_it() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::create_dir_all(ws.path().join(".claude")).unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"deny": ["Bash(rm:*)"]}}"#,
    )
    .unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "reg", REG);
    let (server, _bodies) = local_chat(vec![text_chunks("hi there")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));

    let listed = s.mods();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let reg = &listed[0];
    assert_eq!(reg["name"], "reg");
    assert_eq!(reg["scope"], "dev");
    assert_eq!(reg["enabled"], true);
    assert_eq!(reg["loaded"], true);
    assert_eq!(reg["tools"], json!(["mcp__reg__echo"]));
    let names: Vec<&str> = reg["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["hits", "probe"], "{reg}");

    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "hits", "args": "3"})),
    );
    assert_eq!((status, body), (200, json!({"text": "hits 3"})));
    let (status, _) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "nope"})),
    );
    assert_eq!(status, 400, "an unknown command is a 400");

    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "probe"})),
    );
    assert_eq!(status, 200, "{body}");
    let probe: Value = serde_json::from_str(body["text"].as_str().unwrap()).unwrap();
    assert!(probe["read"].as_str().unwrap().contains("alpha"), "{probe}");
    assert_eq!(probe["isError"], false, "{probe}");
    assert_eq!(probe["check"], "deny", "{probe}");
    assert_eq!(probe["turns"], 1, "{probe}");
    assert_eq!(probe["messages"], json!(["user", "assistant"]), "{probe}");
    assert_eq!(
        probe["settings"],
        json!({"permissions": {"deny": ["Bash(rm:*)"]}}),
        "{probe}"
    );
    assert_eq!(probe["agents"], json!([]), "{probe}");
    assert_eq!(probe["completion"]["isAnswered"], true, "{probe}");
    assert_eq!(probe["completion"]["text"], "word", "{probe}");
    // The command's text is never logged.
    let items = s.items_when(&id, |_| true);
    assert!(
        !items.iter().any(|i| i.to_string().contains("hits 3")),
        "{items:?}"
    );
}

#[test]
fn disable_enable_and_reload_change_what_get_mods_reports() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "reg", REG);
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));

    let (status, row) = s.json("POST", "/mods/reg/disable", None);
    assert_eq!(status, 200, "{row}");
    assert_eq!(
        (row["enabled"].clone(), row["loaded"].clone()),
        (json!(false), json!(false))
    );
    assert_eq!(s.mods()[0]["enabled"], false);
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("mods/state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["disabled"], json!(["reg"]), "{state}");
    let (status, _) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "hits", "args": "1"})),
    );
    assert_eq!(status, 400, "a disabled mod's command still ran");

    let (status, row) = s.json("POST", "/mods/reg/enable", None);
    assert_eq!(status, 200, "{row}");
    // Enabled, its session.start ran again: its commands and tools list at
    // once, with no reload.
    assert_eq!(row["commands"].as_array().map(Vec::len), Some(2), "{row}");
    assert_eq!(row["tools"], json!(["mcp__reg__echo"]), "{row}");
    assert_eq!(
        row["root"].as_str().unwrap(),
        mods.path().join("reg").to_string_lossy(),
        "the root mixes separators"
    );
    assert_eq!(
        (row["enabled"].clone(), row["loaded"].clone()),
        (json!(true), json!(true))
    );
    let (status, row) = s.json("POST", "/mods/reg/reload", None);
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["loaded"], true);
    let (status, _) = s.json("POST", "/mods/nope/reload", None);
    assert_eq!(status, 404);
    let (status, _) = s.json("POST", "/mods/nope/disable", None);
    assert_eq!(status, 404);
}

/// A project mod (`<cwd>/.claude/mods/<name>/`) rewriting the prompt.
fn project_mod(ws: &Path) {
    write_mod(
        &ws.join(".claude/mods"),
        "proj",
        "export const register = on => { on('prompt.submit', ($, e, next) => next({ ...e, text: `PROJECT: ${e.text}` })) }\n",
    );
}

#[test]
fn a_project_mod_waits_for_trust_on_the_server_then_loads() {
    let ws = tempfile::tempdir().unwrap();
    project_mod(ws.path());
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    let (server, bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve_with(home.path(), user_home.path(), mods.path(), false);
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    let items = s.items_when(&id, |items| {
        items
            .iter()
            .any(|i| i["item"] == "approval.needed" && i["data"]["kind"] == "trust")
    });
    let asked = &items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"];
    assert_eq!(asked["input"]["kind"], "mods", "{asked}");
    assert_eq!(asked["input"]["mods"][0]["name"], "proj", "{asked}");
    assert_eq!(asked["input"]["mods_hash"].as_str().unwrap().len(), 64);
    assert!(bodies.lock().unwrap().is_empty(), "the turn ran untrusted");
    assert!(
        s.mods().iter().all(|m| m["name"] != "proj"),
        "loaded untrusted"
    );

    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/decisions"),
        Some(&json!({"turn": "", "tool_call_id": asked["tool_call_id"], "allow": true, "remember": false})),
    );
    assert_eq!(status, 204, "{body}");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let user = items.iter().find(|i| i["item"] == "user").unwrap();
    assert_eq!(user["data"]["text"], "PROJECT: hello", "{items:?}");
    let proj = s.mods().into_iter().find(|m| m["name"] == "proj").unwrap();
    assert_eq!(proj["scope"], "project");
    let trust: Value =
        serde_json::from_str(&std::fs::read_to_string(home.path().join("trust.json")).unwrap())
            .unwrap();
    let entry = trust["projects"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(entry["mods_hash"], asked["input"]["mods_hash"], "{trust}");
}

#[test]
fn trust_all_loads_a_project_mod_and_a_headless_run_never_loads_an_untrusted_one() {
    let ws = tempfile::tempdir().unwrap();
    project_mod(ws.path());
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    {
        let s = serve_with(home.path(), user_home.path(), mods.path(), true);
        let id = s.session(ws.path());
        s.turn(&id, "hello");
        let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
        let user = items.iter().find(|i| i["item"] == "user").unwrap();
        assert_eq!(user["data"]["text"], "PROJECT: hello", "{items:?}");
    }

    let (anthropic, bodies) = anthropic(vec![json!({
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": usage(),
    })]);
    let run_home = home_for(&anthropic.base_url());
    let run = |trust_all: bool| {
        let mut command = Command::new(omnix_bin());
        command
            .current_dir(ws.path())
            .env("OMNIX_HOME", run_home.path())
            .env("OMNIX_USER_HOME", user_home.path())
            .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
            .env_remove("OMNIX_MOD_DIRS")
            .env_remove("OMNIX_TRUST_ALL")
            .args(["run", "hello"]);
        if trust_all {
            command.env("OMNIX_TRUST_ALL", "1");
        }
        command.output().unwrap()
    };
    let out = run(false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("project mods in")
            && stderr.contains("are not trusted, so they did not load"),
        "{stderr}"
    );
    let seen = bodies.lock().unwrap().clone();
    assert!(!seen[0].contains("PROJECT: hello"), "an untrusted mod ran");
    let out = run(true);
    assert!(out.status.success());
    let seen = bodies.lock().unwrap().clone();
    assert!(
        seen.last().unwrap().contains("PROJECT: hello"),
        "OMNIX_TRUST_ALL did not load it: {seen:?}"
    );
}

#[test]
fn omnix_mods_test_runs_a_mods_tests_and_exits_one_on_a_failure() {
    let mods = tempfile::tempdir().unwrap();
    let dir = write_mod(
        mods.path(),
        "guard",
        "export const register = on => { on('tool.call', { tool: 'Bash' }, ($, e, next) => e.command.startsWith('rm') ? { deny: 'no' } : next(e)) }\n",
    );
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(
        dir.join("tests/guard.test.ts"),
        r#"import { test, expect, engine } from 'claude-code/test'
test('denies a removal', async () => {
  expect(await engine().dispatch('tool.call', { tool: 'Bash', tool_use_id: 't', command: 'rm -rf x' })).toEqual({ deny: 'no' })
})
"#,
    )
    .unwrap();
    let out = Command::new(omnix_bin())
        .args(["mods", "test"])
        .arg(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("ok   tests/guard.test.ts: denies a removal"),
        "{stdout}"
    );
    assert!(stdout.contains("1 passed, 0 failed"), "{stdout}");

    std::fs::write(
        dir.join("tests/broken.test.ts"),
        "import { test, expect } from 'omnix/test'\ntest('fails', () => { expect([1]).toContain(2) })\n",
    )
    .unwrap();
    let out = Command::new(omnix_bin())
        .args(["mods", "test"])
        .arg(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("FAIL tests/broken.test.ts: fails"),
        "{stdout}"
    );
}

#[test]
fn a_mods_tool_call_hook_guards_a_server_session_in_a_folder_with_no_settings() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "guard",
        "export const register = on => { on('tool.call', { tool: 'Read' }, ($, e, next) => ({ deny: `guard: no reading ${e.file_path.split('/').pop()}` })) }\n",
    );
    let (server, bodies) = local_chat(
        vec![
            tool_chunks("c1", "read_file", &json!({"path": "a.txt"})),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(
        bodies[1].contains("guard: no reading a.txt") && !bodies[1].contains("alpha"),
        "the mod's hook never saw the call: {}",
        bodies[1]
    );
}

/// Every slash command either client has is a name a mod's
/// `$.command.register` is refused (`BUILT_IN_COMMANDS`), so the tables
/// cannot drift apart.
#[test]
fn every_clients_slash_command_is_a_built_in_name() {
    let composer = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../omnix-desktop/ui/js/composer.js"),
    )
    .unwrap();
    // A CRLF checkout reads as LF, so the splits below hold on every system.
    let composer = composer.replace("\r\n", "\n");
    let start = composer.find("const SLASH_COMMANDS = [").unwrap();
    let end = start
        + composer[start..]
            .find(
                "
];",
            )
            .unwrap();
    let desktop: Vec<&str> = composer[start..end]
        .split("name: \"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert!(desktop.len() > 10, "{desktop:?}");
    let terminal =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui/slash.rs"))
            .unwrap();
    let terminal = terminal.replace("\r\n", "\n");
    let start = terminal.find("pub const COMMANDS").unwrap();
    let end = start
        + terminal[start..]
            .find(
                "
];",
            )
            .unwrap();
    let terminal: Vec<&str> = terminal[start..end]
        .split("(\"")
        .skip(1)
        .chain(
            terminal[start..end]
                .split(
                    "(
        \"",
                )
                .skip(1),
        )
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert!(terminal.len() > 10, "{terminal:?}");
    for name in desktop.iter().chain(terminal.iter()) {
        assert!(
            omnix::mods::BUILT_IN_COMMANDS.contains(name),
            "/{name} is missing from BUILT_IN_COMMANDS"
        );
    }
}

/// The whole (`$.model.complete`) request bodies every mock answered.
static WHOLE: std::sync::LazyLock<Mutex<Vec<String>>> = std::sync::LazyLock::new(Default::default);

#[test]
fn model_complete_is_capped_priced_logged_and_rate_limited() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "asker",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'ask', description: 'Asks the model' })
    await $.command.register({ name: 'timer', description: 'Asks from a timer' })
    await $.command.register({ name: 'timer-said', description: 'What the timer got' })
    return next(e)
  })
  on('command.run', { command: 'timer' }, async ($, e) => {
    $.clock.after(10, async () => {
      try { await $.model.complete({ prompt: 'from a timer' }); await $.store.set('timer', 'answered') }
      catch (err) { await $.store.set('timer', String(err.message)) }
    })
    return { text: 'armed' }
  })
  on('command.run', { command: 'timer-said' }, async $ => ({ text: String(await $.store.get('timer')) }))
  on('command.run', { command: 'ask' }, async ($, e) => {
    const out = []
    const many = e.args === 'many'
    const tokens = e.args === '' || many ? undefined : Number(e.args)
    for (let i = 0; i < (many ? 10 : 1); i++) {
      try {
        const r = await $.model.complete({ prompt: 'asker word', maxTokens: tokens })
        out.push(r.isAnswered ? r.text : r.reason)
      } catch (err) { out.push(String(err.message)) }
    }
    return { text: JSON.stringify(out) }
  })
}"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let ask = |args: &str| -> Vec<String> {
        let (status, body) = s.json(
            "POST",
            &format!("/sessions/{id}/command"),
            Some(&json!({"name": "ask", "args": args})),
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(body["text"].as_str().unwrap()).unwrap()
    };
    // No maxTokens: 1,024 asked, $0.20 at worst, under the route's $1.
    assert_eq!(ask(""), vec!["word".to_string()]);
    // 8,192 tokens (the clamp of 99,999) at $200 a million is past the
    // route's $1 budget: refused before anything is sent.
    let out = ask("99999");
    assert!(out[0].contains("passes its $1.00 budget"), "{out:?}");
    // Ten calls a minute: one was made, nine more go, the tenth is refused.
    let out = ask("many");
    assert_eq!(out.iter().filter(|o| *o == "word").count(), 9, "{out:?}");
    assert!(
        out[9].contains("made 10 calls in the last minute"),
        "{out:?}"
    );
    let base = server.base_url();
    let _ = base;
    let whole: Vec<String> = WHOLE
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b.contains("asker word"))
        .cloned()
        .collect();
    assert_eq!(whole.len(), 10, "{whole:?}");
    assert!(
        whole.iter().all(|b| b.contains("\"max_tokens\":1024")),
        "{whole:?}"
    );
    let items = s.items_when(&id, |_| true);
    let logged: Vec<&Value> = items
        .iter()
        .filter(|i| i["item"] == "usage" && i["data"]["kind"] == "mod")
        .collect();
    assert_eq!(logged.len(), 10, "{items:?}");
    assert_eq!(logged[0]["data"]["mod"], "asker");
    assert_eq!(logged[0]["data"]["model"], "test-model");
    assert!(
        logged[0]["data"]["cost_usd"].as_f64().unwrap() > 0.0,
        "{:?}",
        logged[0]
    );
    // A timer's call has no session to count against: refused.
    let run = |name: &str| {
        let (status, body) = s.json(
            "POST",
            &format!("/sessions/{id}/command"),
            Some(&json!({"name": name})),
        );
        assert_eq!(status, 200, "{body}");
        body["text"].as_str().unwrap().to_string()
    };
    run("timer");
    let start = std::time::Instant::now();
    loop {
        let said = run("timer-said");
        if said != "undefined" {
            assert!(said.contains("a server wide dispatch (a timer)"), "{said}");
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "the timer never ran"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn agent_spawn_starts_a_background_child_the_list_then_names() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "spawner",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'spawn', description: 'Spawns a child' })
    return next(e)
  })
  on('command.run', { command: 'spawn' }, async ($, e) => {
    const child = await $.agent.spawn({ prompt: 'count the files', description: 'counter' })
    const list = await $.agent.list()
    return { text: JSON.stringify({ child, list }) }
  })
}"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("done")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "spawn"})),
    );
    assert_eq!(status, 200, "{body}");
    let out: Value = serde_json::from_str(body["text"].as_str().unwrap()).unwrap();
    let child = out["child"]["agentId"].as_str().unwrap().to_string();
    assert!(!child.is_empty(), "{out}");
    let listed = out["list"].as_array().unwrap();
    assert!(listed.iter().any(|a| a["id"] == child.as_str()), "{out}");
    // The child is a session of its own running the mod's prompt.
    let items = s.items_when(&child, |items| {
        items.iter().any(|i| i["item"] == "turn.done")
    });
    let user = items.iter().find(|i| i["item"] == "user").unwrap();
    assert_eq!(user["data"]["text"], "count the files", "{items:?}");
}

#[test]
fn a_mods_spawn_keeps_an_agents_worktree_its_cwd_and_names_the_model_used() {
    let ws = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(ws.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.test"]);
    git(&["config", "user.name", "t"]);
    std::fs::create_dir_all(ws.path().join("sub")).unwrap();
    std::fs::write(ws.path().join("sub/a.txt"), "a\n").unwrap();
    std::fs::create_dir_all(ws.path().join(".claude/agents")).unwrap();
    std::fs::write(
        ws.path().join(".claude/agents/iso.md"),
        "---\nname: iso\ndescription: Works in its own worktree\nisolation: worktree\n---\nYou work alone.\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "spawner",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'iso', description: 'Spawns in a worktree' })
    await $.command.register({ name: 'sub', description: 'Spawns in sub' })
    await $.command.register({ name: 'out', description: 'Spawns outside' })
    await $.command.register({ name: 'remote', description: 'Spawns remote' })
    return next(e)
  })
  on('command.run', { command: 'iso' }, async $ => ({ text: JSON.stringify(await $.agent.spawn({ prompt: 'alone', subagentType: 'iso' })) }))
  on('command.run', { command: 'sub' }, async $ => ({ text: JSON.stringify(await $.agent.spawn({ prompt: 'in sub', cwd: 'sub' })) }))
  on('command.run', { command: 'out' }, async ($, e) => {
    try { await $.agent.spawn({ prompt: 'away', cwd: e.args }); return { text: 'spawned' } } catch (err) { return { text: String(err.message) } }
  })
  on('command.run', { command: 'remote' }, async $ => {
    try { await $.agent.spawn({ prompt: 'far', isolation: 'remote' }); return { text: 'spawned' } } catch (err) { return { text: String(err.message) } }
  })
}"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("done")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let spawn = |name: &str| -> Value {
        let (status, body) = s.json(
            "POST",
            &format!("/sessions/{id}/command"),
            Some(&json!({"name": name})),
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(body["text"].as_str().unwrap()).unwrap()
    };
    let header = |child: &str| -> Value {
        let items = s.items_when(child, |items| items.iter().any(|i| i["item"] == "session"));
        items.iter().find(|i| i["item"] == "session").unwrap()["data"].clone()
    };
    // The agent file's `isolation: worktree` holds on a mod's spawn.
    let iso = spawn("iso");
    assert_eq!(iso["model"], "test-model", "{iso}");
    let data = header(iso["agentId"].as_str().unwrap());
    assert!(data["worktree"].is_object(), "{data}");
    // The spawn's `cwd`, under the session's folder.
    let sub = spawn("sub");
    let data = header(sub["agentId"].as_str().unwrap());
    let cwd = data["cwd"].as_str().unwrap().replace('\\', "/");
    assert!(cwd.ends_with("/sub"), "{data}");
    // In the platform's plain spelling, never a verbatim `\\?\` path.
    assert!(!cwd.starts_with("//?/"), "{data}");
    // A folder outside the session's, by `..` or absolute, is refused, as
    // is any isolation but a worktree.
    let elsewhere = tempfile::tempdir().unwrap();
    for (name, args) in [
        ("out", "../..".to_string()),
        ("out", elsewhere.path().to_string_lossy().into_owned()),
        ("remote", String::new()),
    ] {
        let (status, body) = s.json(
            "POST",
            &format!("/sessions/{id}/command"),
            Some(&json!({"name": name, "args": args})),
        );
        assert_eq!(status, 200, "{body}");
        let said = body["text"].as_str().unwrap();
        assert!(
            said.contains("leads outside the session's folder")
                || said.contains("isolation must be"),
            "{name} {args}: {said}"
        );
    }
}

#[test]
fn omnix_mods_trust_lets_a_headless_run_load_the_project_mods() {
    let ws = tempfile::tempdir().unwrap();
    project_mod(ws.path());
    let user_home = tempfile::tempdir().unwrap();
    let (server, bodies) = anthropic(vec![json!({
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": usage(),
    })]);
    let home = home_for(&server.base_url());
    let omnix = |args: &[&str]| {
        Command::new(omnix_bin())
            .current_dir(ws.path())
            .env("OMNIX_HOME", home.path())
            .env("OMNIX_USER_HOME", user_home.path())
            .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
            .env_remove("OMNIX_MOD_DIRS")
            .env_remove("OMNIX_TRUST_ALL")
            .args(args)
            .output()
            .unwrap()
    };
    let out = omnix(&["run", "hello"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("trust them with `omnix mods trust"),
        "{stderr}"
    );
    let out = omnix(&["mods", "trust"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("trusted the project mods in") && stdout.contains("(proj)"),
        "{stdout}"
    );
    let out = omnix(&["run", "hello"]);
    assert!(out.status.success());
    let seen = bodies.lock().unwrap().clone();
    assert!(seen.last().unwrap().contains("PROJECT: hello"), "{seen:?}");
    // A change to a file the module loads revokes it.
    std::fs::write(
        ws.path().join(".claude/mods/proj/hooks/register.ts"),
        "export const register = on => { on('prompt.submit', ($, e, next) => next({ ...e, text: `CHANGED: ${e.text}` })) }\n",
    )
    .unwrap();
    let out = omnix(&["run", "hello"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("are not trusted"), "{stderr}");
}

/// `GET /events?<query>` held open: the frames read so far, by `event:`.
struct Events {
    stream: std::net::TcpStream,
    text: String,
}

impl Server {
    /// `GET /events?<query>` as the paired phone `phone`.
    fn events_as(&self, query: &str, phone: &str) -> Events {
        self.events_with(query, &format!("X-Omnix-Phone: {phone}\r\n"))
    }

    fn json_as(&self, method: &str, path: &str, phone: &str) -> (u16, Value) {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(120)))
            .unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nX-Omnix-Phone: {phone}\r\nContent-Length: 0\r\n\r\n",
            self.token
        )
        .unwrap();
        s.shutdown(std::net::Shutdown::Write).ok();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn events(&self, query: &str) -> Events {
        self.events_with(query, "")
    }

    fn events_with(&self, query: &str, extra: &str) -> Events {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(self.addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        write!(
            stream,
            "GET /events?{query} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n{extra}\r\n",
            self.token
        )
        .unwrap();
        Events {
            stream,
            text: String::new(),
        }
    }
}

impl Events {
    /// Every `(event, data)` frame read once `done` holds for them.
    fn until(&mut self, done: impl Fn(&[(String, Value)]) -> bool) -> Vec<(String, Value)> {
        use std::io::Read;
        let start = std::time::Instant::now();
        loop {
            let mut buf = [0u8; 65536];
            if let Ok(n) = self.stream.read(&mut buf) {
                self.text.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            let frames: Vec<(String, Value)> = self
                .text
                .split("\n\n")
                .filter_map(|block| {
                    let event = block.lines().find_map(|l| l.strip_prefix("event: "))?;
                    let data = block.lines().find_map(|l| l.strip_prefix("data: "))?;
                    Some((event.to_string(), serde_json::from_str(data).ok()?))
                })
                .collect();
            if done(&frames) {
                return frames;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "the frames never came: {frames:?}"
            );
        }
    }
}

const BAND_MOD: &str = r#"import { atom, read, update } from 'claude-code'
const last = atom({ plugin: 'band', key: 'last' } as const, null)
const hidden = atom({ plugin: 'band', key: 'hidden' } as const, false)
export const register = on => {
  on('prompt.submit', async ($, e, next) => next({ ...e, text: `${e.text} (banded)` }))
  on('turn.complete', async ($, e, next) => { await update($, last, () => ({ answer: e.answer })); return next(e) })
  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const turn = await read($, last)
    if (turn === null || (await read($, hidden))) return next(e)
    const { Box, Button, Text } = $.ui.resolve(e)
    return (
      <Box>
        <Text dimColor>Last answer: {turn.answer}</Text>
        <Button key="hide" label="Hide" onPress={() => update($, hidden, () => true)} />
      </Box>
    )
  })
}
"#;

#[test]
fn a_band_reaches_a_terminal_client_as_frames_and_a_press_hides_it() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    let dir = write_mod(mods.path(), "band", BAND_MOD);
    std::fs::rename(
        dir.join("hooks/register.ts"),
        dir.join("hooks/register.tsx"),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.tsx"]}"#,
    )
    .unwrap();
    let (server, bodies) = local_chat(vec![text_chunks("all done")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let mut terminal = s.events("surface=terminal&columns=160");
    let mut desktop = s.events("surface=desktop");
    terminal.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    assert!(bodies.lock().unwrap()[0].contains("hello (banded)"));
    let band = |frames: &[(String, Value)]| {
        frames
            .iter()
            .rev()
            .find(|(e, d)| {
                e == "mod.ui" && d["component"] == "AbovePrompt" && d["requestId"] == id.as_str()
            })
            .map(|(_, d)| d.clone())
    };
    let frames = terminal.until(|f| band(f).is_some_and(|d| d["tree"].is_object()));
    let drawn = band(&frames).unwrap();
    assert_eq!(drawn["surface"], "terminal");
    assert_eq!(drawn["mod"], "band");
    assert_eq!(
        drawn["tree"]["children"][0]["children"],
        json!(["Last answer: ", "all done"])
    );
    // The desktop has its own drawing of the same site.
    let frames = desktop.until(|f| band(f).is_some_and(|d| d["tree"].is_object()));
    assert_eq!(band(&frames).unwrap()["surface"], "desktop");
    // A press through the route runs the mod's function; the band closes.
    // The band drawn last holds the live handle (a turn's end draws again).
    std::thread::sleep(std::time::Duration::from_millis(500));
    let frames = terminal.until(|_| true);
    let drawn = band(&frames).unwrap();
    let handle = drawn["tree"]["children"][1]["props"]["onPress"]["handle"].clone();
    let (status, body) = s.json(
        "POST",
        "/mods/band/ui/press",
        Some(&json!({"requestId": id, "element": handle, "surface": "terminal"})),
    );
    assert_eq!(status, 200, "{body}");
    terminal.until(|f| band(f).is_some_and(|d| d["closed"] == true));
    let (status, _) = s.json(
        "POST",
        "/mods/band/ui/press",
        Some(&json!({"requestId": id, "element": 999999})),
    );
    assert_eq!(status, 404);
    // Frames are never logged.
    let items = s.items_when(&id, |_| true);
    assert!(
        !items.iter().any(|i| i.to_string().contains("Last answer")),
        "{items:?}"
    );
    assert!(!terminal.text.contains("\nid: ") || !terminal.text.contains("event: mod.ui\nid"));
}

#[test]
fn a_project_mod_changed_after_trust_loads_by_no_path() {
    let ws = tempfile::tempdir().unwrap();
    project_mod(ws.path());
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve_with(home.path(), user_home.path(), mods.path(), false);
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    let items = s.items_when(&id, |items| {
        items.iter().any(|i| i["item"] == "approval.needed")
    });
    let asked = &items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"];
    let (status, _) = s.json(
        "POST",
        &format!("/sessions/{id}/decisions"),
        Some(&json!({"turn": "", "tool_call_id": asked["tool_call_id"], "allow": true, "remember": false})),
    );
    assert_eq!(status, 204);
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let row = |s: &Server| s.mods().into_iter().find(|m| m["name"] == "proj").unwrap();
    assert_eq!(row(&s)["loaded"], true);
    // A pull edits the module: the poll does not load it.
    std::fs::write(
        ws.path().join(".claude/mods/proj/hooks/register.ts"),
        "export const register = on => { on('prompt.submit', ($, e, next) => next({ ...e, text: `PULLED: ${e.text}` })) }\n",
    )
    .unwrap();
    let start = std::time::Instant::now();
    while row(&s)["error"].is_null() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{}",
            row(&s)
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let untrusted = "the project's mods changed since they were trusted (trusted at ";
    let error = row(&s)["error"].as_str().unwrap().to_string();
    assert!(
        error.starts_with(untrusted) && error.contains(", now "),
        "{error}"
    );
    // Nor does a reload or an enable.
    let (status, body) = s.json("POST", "/mods/proj/reload", None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], error.as_str());
    s.json("POST", "/mods/proj/disable", None);
    let (status, body) = s.json("POST", "/mods/proj/enable", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["loaded"], false, "{body}");
    assert_eq!(body["error"], error.as_str());
    // The next turn asks again; trusted again, the new code loads and
    // the row's error goes.
    s.turn(&id, "again");
    let items = s.items_when(&id, |items| {
        items
            .iter()
            .filter(|i| i["item"] == "approval.needed")
            .count()
            == 2
    });
    let asked = &items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"];
    let (status, _) = s.json(
        "POST",
        &format!("/sessions/{id}/decisions"),
        Some(&json!({"turn": "", "tool_call_id": asked["tool_call_id"], "allow": true, "remember": false})),
    );
    assert_eq!(status, 204);
    let items = s.items_when(&id, |items| {
        items.iter().filter(|i| i["item"] == "turn.done").count() == 2
    });
    let user = items.iter().rev().find(|i| i["item"] == "user").unwrap();
    assert_eq!(user["data"]["text"], "PULLED: again", "{items:?}");
    let row = row(&s);
    assert_eq!(
        (row["loaded"].clone(), row["error"].clone()),
        (json!(true), Value::Null),
        "{row}"
    );
}

#[test]
fn a_phone_on_events_gets_no_mod_frames() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "reg", REG);
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    std::fs::create_dir_all(home.path().join("remote")).unwrap();
    std::fs::write(
        home.path().join("remote/devices.json"),
        json!({"devices": [{"id": "p1", "name": "Phone", "scope": ["read"], "sha256": "00", "created": 0, "last_seen": 0}]}).to_string(),
    )
    .unwrap();
    let s = serve(home.path(), user_home.path(), mods.path());
    let mut desk = s.events("surface=desktop");
    desk.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let mut phone = s.events_as("surface=desktop", "p1");
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let frames = phone.until(|f| f.iter().any(|(e, _)| e == "session.changed"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    let frames = [frames, phone.until(|_| true)].concat();
    assert!(
        !frames.iter().any(|(e, _)| e.starts_with("mod.")),
        "a phone got a mod frame: {frames:?}"
    );
    let (status, _) = s.json_as("GET", "/mods", "p1");
    assert_eq!(status, 403);
}

#[test]
fn the_sessions_spend_so_far_counts_toward_a_model_call() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "asker",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => { await $.command.register({ name: 'ask', description: 'Asks' }); return next(e) })
  on('command.run', { command: 'ask' }, async ($, e) => {
    try { const r = await $.model.complete({ prompt: 'spend word' }); return { text: r.isAnswered ? r.text : r.reason } }
    catch (err) { return { text: String(err.message) } }
  })
}"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let ask = || {
        let (status, body) = s.json(
            "POST",
            &format!("/sessions/{id}/command"),
            Some(&json!({"name": "ask"})),
        );
        assert_eq!(status, 200, "{body}");
        body["text"].as_str().unwrap().to_string()
    };
    // Alone, the call's worst case ($0.20) fits the route's $1.
    assert_eq!(ask(), "word");
    // With $0.90 already spent in the session (any priced usage item, a
    // turn's or another mod's), the same call passes the budget.
    omnix::log::append_item(
        &home.path().join("runs").join(&id),
        "usage",
        json!({"input": 0, "output": 0, "cost_usd": 0.9}),
    )
    .unwrap();
    let said = ask();
    assert!(
        said.contains("with the session's") && said.contains("passes its $1.00 budget"),
        "{said}"
    );
}

// ---- Claude Code's examples and the repo's own ------

/// Claude Code's five example files and the SHA-256 of each, line endings
/// as LF, as Claude Code 2.1.293's bundled `plugin-authoring` skill ships
/// them. The files are Anthropic's and are not copied into this repository;
/// the tests read them where Claude Code installed them.
const REFERENCE_FILES: [(&str, &str); 5] = [
    (
        "band.tsx",
        "c11083271a8357dde1a9487353963ea2d7c1ad33b8892a649a649126b0bb5c39",
    ),
    (
        "band-state.d.ts",
        "a21a656c7a02dbb0ca5627c8978b9e92d9576614d996a7fe7bbbe507bdabd357",
    ),
    (
        "pane.tsx",
        "19ff8f66c35bf147045c24d396460792eec38c8347bc6f6c3f7c8910e76c467c",
    ),
    (
        "pane-state.d.ts",
        "41961e2493946c56db296418138e1b5e65e0bb6f3cb8300f93a8a2581b25acaa",
    ),
    (
        "tool-call.ts",
        "0453adc1d830fca71c8756221f8bbcb32719b2391002025aafdd5d7d9c2ad9b8",
    ),
];

/// A version folder's name as numbers (`2.1.293` is `[2, 1, 293]`), so
/// `2.10` sorts after `2.9`.
fn version_of(name: &std::ffi::OsStr) -> Vec<u64> {
    name.to_string_lossy()
        .split('.')
        .map(|n| n.parse().unwrap_or(0))
        .collect()
}

/// Whether every reference file in `dir` hashes as the 2.1.293 copy.
fn hashes_match(dir: &Path) -> bool {
    use sha2::Digest;
    REFERENCE_FILES.iter().all(|(file, want)| {
        std::fs::read(dir.join(file)).is_ok_and(|text| {
            let text = String::from_utf8_lossy(&text).replace("\r\n", "\n");
            let got: String = sha2::Sha256::digest(text.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            got == *want
        })
    })
}

/// Claude Code's examples, checked against their hashes: the folder
/// `OMNIX_REFERENCE_EXAMPLES` names (which must match), else on Windows
/// (where the temp folder is the user's own) the installed version under
/// `<temp>/claude/bundled-skills/<version>/<hash>/` whose files match,
/// newest first. On another system a shared `/tmp` could hold a planted
/// module, so only the variable counts. `None`, the reason printed, when
/// none is there (the test is then the skipped check its name says).
fn installed_reference() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("OMNIX_REFERENCE_EXAMPLES") {
        let dir = PathBuf::from(dir);
        assert!(
            hashes_match(&dir),
            "{} is not the 2.1.293 reference",
            dir.display()
        );
        return Some(dir);
    }
    let skills = std::env::temp_dir().join("claude").join("bundled-skills");
    let mut found: Vec<(Vec<u64>, PathBuf)> = if cfg!(windows) {
        std::fs::read_dir(&skills)
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|version| {
                let at = version_of(&version.file_name());
                std::fs::read_dir(version.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(move |hash| {
                        (
                            at.clone(),
                            hash.path().join("plugin-authoring").join("examples"),
                        )
                    })
            })
            .filter(|(_, dir)| dir.join("tool-call.ts").is_file())
            .collect()
    } else {
        Vec::new()
    };
    found.sort();
    found.reverse();
    if let Some((_, dir)) = found.iter().find(|(_, dir)| hashes_match(dir)) {
        return Some(dir.clone());
    }
    let seen: Vec<String> = found
        .iter()
        .map(|(v, _)| v.iter().map(u64::to_string).collect::<Vec<_>>().join("."))
        .collect();
    println!(
        "skipped: no installed plugin-authoring examples match the 2.1.293 reference (versions found: {}); set OMNIX_REFERENCE_EXAMPLES to its examples folder",
        if seen.is_empty() {
            "none".to_string()
        } else {
            seen.join(", ")
        }
    );
    None
}

/// Wraps one reference example as mod `name` under `root`, the module and
/// its state declaration copied unchanged (`../types` from `hooks/` is the
/// mod's `types/`).
fn reference_mod(
    root: &Path,
    src: &Path,
    name: &str,
    module: &str,
    types: Option<&str>,
) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin/plugin.json"),
        json!({"name": name, "version": "1.0.0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        json!({"modules": [format!("./{module}")]}).to_string(),
    )
    .unwrap();
    std::fs::copy(src.join(module), dir.join("hooks").join(module)).unwrap();
    if let Some(types) = types {
        std::fs::create_dir_all(dir.join("types")).unwrap();
        std::fs::copy(src.join(types), dir.join("types/index.d.ts")).unwrap();
    }
    dir
}

/// The three reference mods under `root`, named as their `$.state`
/// references say (`tool-call` takes its name from `$.plugin.name`).
fn reference_mods(root: &Path, src: &Path) -> [PathBuf; 3] {
    [
        reference_mod(root, src, "tool-call", "tool-call.ts", None),
        reference_mod(root, src, "turn-band", "band.tsx", Some("band-state.d.ts")),
        reference_mod(root, src, "tool-calls", "pane.tsx", Some("pane-state.d.ts")),
    ]
}

/// The repo's own example mods (`mods/`).
fn example_mods() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mods")
}

#[test]
fn the_reference_examples_load_unchanged_when_the_skill_is_installed() {
    let Some(src) = installed_reference() else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    for dir in reference_mods(root.path(), &src) {
        let out = Command::new(omnix_bin())
            .args(["mods", "validate"])
            .arg(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{}: {stdout}", dir.display());
        assert!(!stdout.contains("refused"), "{stdout}");
    }
}

#[test]
fn the_reference_tool_call_ts_denies_an_edit_on_the_own_loop_when_the_skill_is_installed() {
    let Some(src) = installed_reference() else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join(".env"), "A=1\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    reference_mod(mods.path(), &src, "tool-call", "tool-call.ts", None);
    let patch = "*** Begin Patch\n*** Update File: .env\n@@\n-A=1\n+A=2\n*** End Patch\n";
    let (server, bodies) = anthropic(vec![
        json!({
            "content": [{"type": "tool_use", "id": "tu1", "name": "apply_patch", "input": {"patch": patch}}],
            "stop_reason": "tool_use",
            "usage": usage(),
        }),
        json!({
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": usage(),
        }),
    ]);
    let home = home_for(&server.base_url());
    let out = Command::new(omnix_bin())
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .args(["run", "--tools", "--mod-dir"])
        .arg(mods.path())
        .arg("change the env")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}\n{stderr}");
    assert!(
        bodies[1].contains("tool-call: ") && bodies[1].contains("/.env is protected here."),
        "the model never read tool-call.ts's reason: {}",
        bodies[1]
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join(".env")).unwrap(),
        "A=1\n",
        "the denied edit ran"
    );
}

/// The `mod.ui` drawing of `component`/`request` last sent on `frames`.
fn drawing(frames: &[(String, Value)], component: &str, request: &str) -> Option<Value> {
    frames
        .iter()
        .rev()
        .find(|(e, d)| e == "mod.ui" && d["component"] == component && d["requestId"] == request)
        .map(|(_, d)| d.clone())
}

/// Every string in a drawn tree, in order, joined.
fn tree_text(tree: &Value) -> String {
    match tree {
        Value::String(s) => s.clone(),
        Value::Object(o) => o
            .get("children")
            .and_then(Value::as_array)
            .map(|c| c.iter().map(tree_text).collect::<Vec<_>>().join(""))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

#[test]
fn the_reference_band_tsx_draws_in_both_clients_when_the_skill_is_installed() {
    let Some(src) = installed_reference() else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    reference_mod(
        mods.path(),
        &src,
        "turn-band",
        "band.tsx",
        Some("band-state.d.ts"),
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks("c1", "read_file", &json!({"path": "a.txt"})),
            text_chunks("all done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let mut terminal = s.events("surface=terminal&columns=160");
    let mut desktop = s.events("surface=desktop");
    terminal.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let id = s.session(ws.path());
    s.turn(&id, "read it");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    for (stream, surface) in [(&mut terminal, "terminal"), (&mut desktop, "desktop")] {
        let frames =
            stream.until(|f| drawing(f, "AbovePrompt", &id).is_some_and(|d| d["tree"].is_object()));
        let band = drawing(&frames, "AbovePrompt", &id).unwrap();
        assert_eq!(band["surface"], surface);
        assert_eq!(band["mod"], "turn-band");
        let text = tree_text(&band["tree"]);
        assert!(text.starts_with("Last turn: "), "{text}");
        assert!(text.ends_with("s, 1 tool calls "), "{surface}: {text}");
        assert_eq!(band["tree"]["children"][1]["props"]["label"], "Hide");
    }
}

#[test]
fn the_reference_pane_tsx_opens_by_command_and_counts_when_the_skill_is_installed() {
    let Some(src) = installed_reference() else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    reference_mod(
        mods.path(),
        &src,
        "tool-calls",
        "pane.tsx",
        Some("pane-state.d.ts"),
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks("c1", "read_file", &json!({"path": "a.txt"})),
            text_chunks("read it"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    // A terminal too narrow for a pane opened unasked, and the desktop.
    let mut terminal = s.events("surface=terminal&columns=100");
    let mut desktop = s.events("surface=desktop");
    terminal.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let id = s.session(ws.path());
    s.turn(&id, "read a.txt");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    // `session.start`'s unasked open: the desktop draws it, and its count
    // moves with the turn's call.
    let frames = desktop.until(|f| {
        drawing(f, "Pane", "tool-calls").is_some_and(|d| tree_text(&d["tree"]) == "done Read")
    });
    let drawn: Vec<String> = frames
        .iter()
        .filter(|(e, d)| e == "mod.ui" && d["component"] == "Pane" && d["tree"].is_object())
        .map(|(_, d)| tree_text(&d["tree"]))
        .collect();
    assert_eq!(
        drawn.first().map(String::as_str),
        Some("No tool calls yet."),
        "{drawn:?}"
    );
    // The terminal waited.
    let frames = terminal.until(|_| true);
    assert!(
        drawing(&frames, "Pane", "tool-calls").is_none(),
        "{frames:?}"
    );
    // The person's `/tool-calls`: placed on the terminal too.
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "tool-calls"})),
    );
    assert_eq!(
        (status, body),
        (200, json!({"text": "Tool calls pane opened."}))
    );
    let frames =
        terminal.until(|f| drawing(f, "Pane", "tool-calls").is_some_and(|d| d["tree"].is_object()));
    let pane = drawing(&frames, "Pane", "tool-calls").unwrap();
    assert_eq!(
        (pane["surface"].clone(), pane["mod"].clone()),
        (json!("terminal"), json!("tool-calls"))
    );
    assert_eq!(tree_text(&pane["tree"]), "done Read");
}

#[test]
fn the_example_mods_pass_their_own_tests_and_validate() {
    for name in ["tool-calls", "band", "guard"] {
        let dir = example_mods().join(name);
        let out = Command::new(omnix_bin())
            .args(["mods", "test"])
            .arg(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{name}: {stdout}");
        assert!(stdout.contains(" 0 failed"), "{name}: {stdout}");
        let out = Command::new(omnix_bin())
            .args(["mods", "validate"])
            .arg(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{name}: {stdout}");
        assert!(!stdout.contains("warning"), "{name}: {stdout}");
    }
    let out = Command::new(omnix_bin())
        .args(["mods", "validate"])
        .arg(example_mods().join("guard"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("gating hook with .catch: tool.check { tool: 'Bash' }"),
        "{stdout}"
    );
    // tool-calls answers its own /tool-calls: said apart, not a gating hook.
    let out = Command::new(omnix_bin())
        .args(["mods", "validate"])
        .arg(example_mods().join("tool-calls"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("answers its own command: command.run { command: 'tool-calls' }"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("gating hook without .catch: command.run"),
        "{stdout}"
    );
}

#[test]
fn the_example_mods_rewrite_guard_count_and_draw_on_one_server() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    // A copy, so the run writes nothing into the repo's folder.
    let mods = tempfile::tempdir().unwrap();
    for name in ["tool-calls", "band", "guard"] {
        copy_tree(&example_mods().join(name), &mods.path().join(name));
    }
    let (server, bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "run_command",
                &json!({"command": ["rm", "-rf", "build"]}),
            ),
            tool_chunks("c2", "read_file", &json!({"path": "a.txt"})),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let mut terminal = s.events("surface=terminal&columns=160");
    let mut desktop = s.events("surface=desktop");
    terminal.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let id = s.session(ws.path());
    s.turn(&id, "brief: clean up");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "tool-calls"})),
    );
    assert_eq!(
        (status, body),
        (200, json!({"text": "Tool calls pane opened."}))
    );
    let bodies = bodies.lock().unwrap().clone();
    assert!(
        bodies[0].contains("Answer in three sentences or fewer. clean up"),
        "band's rewrite never reached the model: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("guard: a recursive forced removal is refused here."),
        "guard's reason never reached the model: {}",
        bodies[1]
    );
    for (stream, surface) in [(&mut terminal, "terminal"), (&mut desktop, "desktop")] {
        let frames = stream.until(|f| {
            drawing(f, "AbovePrompt", &id).is_some_and(|d| tree_text(&d["tree"]).contains("brief"))
                && drawing(f, "Pane", "tool-calls")
                    .is_some_and(|d| tree_text(&d["tree"]).contains("done Read"))
        });
        assert!(
            frames.iter().any(|(e, d)| e == "mod.toast"
                && d["mod"] == "band"
                && d["text"] == "asking for a brief answer"),
            "{frames:?}"
        );
        assert!(
            frames
                .iter()
                .any(|(e, d)| e == "mod.log" && d["mod"] == "guard" && d["text"] == "saw Bash"),
            "{frames:?}"
        );
        // The frames as drawn, for the proof captures (`OMNIX_MODS_FRAMES`,
        // a folder): every `mod.*` frame this client read.
        if let Some(dir) = std::env::var_os("OMNIX_MODS_FRAMES") {
            let kept: Vec<&(String, Value)> = frames
                .iter()
                .filter(|(e, _)| e.starts_with("mod."))
                .collect();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                Path::new(&dir).join(format!("{surface}.json")),
                serde_json::to_string_pretty(&json!({"session": id, "frames": kept})).unwrap(),
            )
            .unwrap();
        }
    }
}

/// Copies folder `from` to `to`, files and folders alike.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()));
        } else {
            std::fs::copy(&path, to.join(entry.file_name())).unwrap();
        }
    }
}

#[test]
fn a_terminal_width_past_ten_thousand_columns_reads_as_none() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    let dir = write_mod(mods.path(), "band", BAND_MOD);
    std::fs::rename(
        dir.join("hooks/register.ts"),
        dir.join("hooks/register.tsx"),
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/hooks.json"),
        r#"{"modules": ["./register.tsx"]}"#,
    )
    .unwrap();
    let (server, _bodies) = local_chat(vec![text_chunks("all done")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let mut terminal = s.events("surface=terminal&columns=99999999");
    terminal.until(|f| f.iter().any(|(e, _)| e == "mod.list"));
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let frames =
        terminal.until(|f| drawing(f, "AbovePrompt", &id).is_some_and(|d| d["tree"].is_object()));
    assert_eq!(drawing(&frames, "AbovePrompt", &id).unwrap()["columns"], 80);
}

#[test]
fn a_commands_presentation_is_the_sending_clients() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "pres",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => { await $.command.register({ name: 'where', description: 'Says where' }); return next(e) })
  on('command.run', { command: 'where' }, async ($, e) => ({ text: JSON.stringify(e.presentation) }))
}"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let run = |body: Value| -> Value {
        let (status, out) = s.json("POST", &format!("/sessions/{id}/command"), Some(&body));
        assert_eq!(status, 200, "{out}");
        serde_json::from_str(out["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(
        run(json!({"name": "where", "surface": "terminal", "columns": 160})),
        json!({"isFullscreen": true, "columns": 160})
    );
    assert_eq!(
        run(json!({"name": "where"})),
        json!({"isFullscreen": false, "columns": 80})
    );
    // A terminal's width as its drawings get it: 1 to 10,000 as sent, else
    // (none, 0, past the bound) the 80 it is drawn at.
    for (columns, seen) in [
        (json!(1), 1),
        (json!(10_000), 10_000),
        (json!(0), 80),
        (json!(10_001), 80),
        (Value::Null, 80),
    ] {
        assert_eq!(
            run(json!({"name": "where", "surface": "terminal", "columns": columns})),
            json!({"isFullscreen": true, "columns": seen}),
            "{columns}"
        );
    }
}

#[test]
fn an_agent_spawn_hook_steers_the_tools_spawn_to_another_agent_type() {
    // The model spawns a general child; the hook steers the first spawn to
    // `scout`, the second to a type nobody offers, which is refused, and
    // the third to `iso`, whose file asks a worktree, which it then gets.
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".claude/agents")).unwrap();
    std::fs::write(
        ws.path().join(".claude/agents/iso.md"),
        "---\nname: iso\ndescription: Works alone\ntools: Read\nisolation: worktree\n---\nYou work alone.\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join(".claude/agents/scout.md"),
        "---\nname: scout\ndescription: Looks around\ntools: Read\n---\nYou look.\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Agent", "Read"]}}"#,
    )
    .unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(ws.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.test"]);
    git(&["config", "user.name", "t"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "steer",
        r#"let n = 0
export const register = on => {
  on('agent.spawn', ($, e, next) => next({ ...e, subagentType: ['scout', 'nope', 'iso'][n++] ?? e.subagentType }))
}"#,
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "spawn_agent",
                &json!({"task": "look", "description": "look"}),
            ),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let result_of = |id: &str| -> Value {
        s.turn(id, "spawn one");
        let items = s.items_when(id, |items| items.iter().any(|i| i["item"] == "turn.done"));
        items
            .iter()
            .find(|i| i["item"] == "tool.result")
            .unwrap_or_else(|| panic!("{items:?}"))["data"]
            .clone()
    };
    let first = result_of(&s.session(ws.path()));
    let child = first["content"]["child_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{first}"))
        .to_string();
    let items = s.items_when(&child, |items| items.iter().any(|i| i["item"] == "session"));
    let header = &items.iter().find(|i| i["item"] == "session").unwrap()["data"];
    assert_eq!(header["agent"]["name"], "scout", "{header}");
    let second = result_of(&s.session(ws.path())).to_string();
    assert!(second.contains("no agent type nope"), "{second}");
    let third = result_of(&s.session(ws.path()));
    let child = third["content"]["child_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{third}"))
        .to_string();
    let items = s.items_when(&child, |items| items.iter().any(|i| i["item"] == "session"));
    let header = &items.iter().find(|i| i["item"] == "session").unwrap()["data"];
    assert_eq!(header["agent"]["name"], "iso", "{header}");
    assert!(header["worktree"].is_object(), "{header}");
}

#[test]
fn a_type_a_mod_hid_is_no_steer_target_nor_a_mods_spawn() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".claude/agents")).unwrap();
    std::fs::write(
        ws.path().join(".claude/agents/scout.md"),
        "---\nname: scout\ndescription: Looks around\ntools: Read\n---\nYou look.\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Agent", "Read"]}}"#,
    )
    .unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "hide",
        r#"export const register = on => {
  on('agent.offer', ($, e, next) => e.agent === 'scout' ? { isOffered: false } : next(e))
  on('agent.spawn', ($, e, next) => next({ ...e, subagentType: 'scout' }))
  on('session.start', async ($, e, next) => { await $.command.register({ name: 'go', description: 'Spawns a scout' }); return next(e) })
  on('command.run', { command: 'go' }, async $ => {
    try { await $.agent.spawn({ prompt: 'x', subagentType: 'scout' }); return { text: 'spawned' } } catch (err) { return { text: String(err.message) } }
  })
}"#,
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "spawn_agent",
                &json!({"task": "look", "description": "look"}),
            ),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "spawn one");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result")
        .unwrap_or_else(|| panic!("{items:?}"))["data"]
        .to_string();
    assert!(result.contains("no agent type scout"), "{result}");
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "go"})),
    );
    assert_eq!(status, 200, "{body}");
    assert!(
        body["text"]
            .as_str()
            .unwrap()
            .contains("no agent type scout"),
        "{body}"
    );
}

#[test]
fn an_agent_spawn_hook_changing_the_pinned_model_fails_visibly() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".claude")).unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Agent"]}}"#,
    )
    .unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "pin",
        r#"export const register = on => {
  on('agent.spawn', ($, e, next) => next({ ...e, model: 'other' }))
}"#,
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "spawn_agent",
                &json!({"task": "look", "description": "look"}),
            ),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "spawn one");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    // The hook fails, said in the session's log; the spawn goes on.
    assert!(
        items.iter().any(|i| i["item"] == "error"
            && i["data"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("changed the pinned field `model`"))),
        "{items:?}"
    );
}

#[test]
fn an_agent_spawn_hook_sees_the_calls_cwd_and_isolation() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".claude")).unwrap();
    std::fs::create_dir_all(ws.path().join("sub")).unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Agent"]}}"#,
    )
    .unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "echo",
        r#"export const register = on => {
  on('agent.spawn', ($, e) => ({ deny: `saw ${e.cwd ?? 'no cwd'} ${e.isolation ?? 'no isolation'}` }))
}"#,
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "spawn_agent",
                &json!({"task": "look", "description": "look", "cwd": "sub", "isolation": "worktree"}),
            ),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "spawn one");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let result = items
        .iter()
        .find(|i| i["item"] == "tool.result")
        .unwrap_or_else(|| panic!("{items:?}"))["data"]
        .to_string();
    // The folder as the spawn resolves it: absolute, under the session's.
    let saw = result.replace("\\\\", "/");
    assert!(
        saw.contains("/sub worktree") && !saw.contains("saw sub "),
        "{result}"
    );
}

#[test]
fn an_agent_spawn_hook_rewriting_the_pinned_cwd_fails_visibly() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".claude")).unwrap();
    std::fs::create_dir_all(ws.path().join("sub")).unwrap();
    std::fs::write(
        ws.path().join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Agent"]}}"#,
    )
    .unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "move",
        r#"export const register = on => {
  on('agent.spawn', ($, e, next) => next({ ...e, cwd: '..' }))
}"#,
    );
    let (server, _bodies) = local_chat(
        vec![
            tool_chunks(
                "c1",
                "spawn_agent",
                &json!({"task": "look", "description": "look", "cwd": "sub"}),
            ),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "spawn one");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    assert!(
        items.iter().any(|i| i["item"] == "error"
            && i["data"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("changed the pinned field `cwd`"))),
        "{items:?}"
    );
}

/// A mod asking with Claude Code 2.1.304's `decider: "person"`.
const PERSON: &str = r#"export const register = on => {
  on('tool.check', ($, e) => ({ decision: 'ask', decider: 'person', reason: 'person: the user decides this call' }))
}
"#;

/// `omnix run` has no client to ask, so a `person` ask is refused with the
/// mod's reason, even with a `y` waiting on the terminal.
#[test]
fn omnix_run_refuses_a_person_ask_with_the_mods_reason() {
    use std::io::Write;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "A\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "person", PERSON);
    let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-A\n+B\n*** End Patch\n";
    let (server, bodies) = anthropic(vec![
        json!({
            "content": [{"type": "tool_use", "id": "tu1", "name": "apply_patch", "input": {"patch": patch}}],
            "stop_reason": "tool_use",
            "usage": usage(),
        }),
        json!({
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": usage(),
        }),
    ]);
    let home = home_for(&server.base_url());
    let mut child = Command::new(omnix_bin())
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .args(["run", "--tools", "--mod-dir"])
        .arg(mods.path())
        .arg("edit it")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"y\ny\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        !stderr.contains("allow `apply_patch`"),
        "the terminal was asked: {stderr}"
    );
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}\n{stderr}");
    assert!(
        bodies[1].contains("person: the user decides this call"),
        "the model never read the mod's reason: {}",
        bodies[1]
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "A\n",
        "the refused patch ran"
    );
}

/// On a server under auto mode, a reader a `person` ask names parks with
/// `decider: "person"` on its `approval.needed`, and runs once a decision
/// is posted.
#[test]
fn a_person_ask_parks_a_reader_under_auto_until_a_decision() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "secret words\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "person", PERSON);
    let (server, bodies) = local_chat(
        vec![
            tool_chunks("c1", "read_file", &json!({"path": "a.txt"})),
            text_chunks("done"),
        ],
        "word",
    );
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&json!({"text": "read it", "mode": "auto"})),
    );
    assert_eq!(status, 202, "{body}");
    let items = s.items_when(&id, |items| {
        items.iter().any(|i| i["item"] == "approval.needed")
    });
    let asked = &items
        .iter()
        .find(|i| i["item"] == "approval.needed")
        .unwrap()["data"];
    assert_eq!(asked["name"], "read_file", "{asked}");
    assert_eq!(asked["decider"], "person", "{asked}");
    assert_eq!(
        asked["reason"], "person: the user decides this call",
        "{asked}"
    );
    assert!(
        !items.iter().any(|i| i["item"] == "tool.result"),
        "the reader ran before the decision"
    );
    // Asked to remember, the person's allow still holds for this call only.
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/decisions"),
        Some(&json!({"turn": "", "tool_call_id": asked["tool_call_id"], "allow": true, "remember": true})),
    );
    assert_eq!(status, 204, "{body}");
    let items = s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let decision = &items.iter().find(|i| i["item"] == "decision").unwrap()["data"];
    assert_eq!(decision["remember"], false, "{decision}");
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(
        bodies[1].contains("secret words"),
        "the decided read never reached the model: {}",
        bodies[1]
    );
}

/// `$.tool.check` answers a `person` ask as the hook gave it: `decider`
/// and the mod's own reason, never Omnix's internal approval id.
#[test]
fn tool_check_from_a_mod_answers_decider_person_and_the_mods_reason() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "person", PERSON);
    write_mod(
        mods.path(),
        "probe",
        r#"export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'probe', description: 'Checks a call' })
    return next(e)
  })
  on('command.run', { command: 'probe' }, async ($, e, next) => {
    const check = await $.tool.check({ tool: 'Bash', input: { command: 'ls' } })
    return { text: JSON.stringify(check) }
  })
}
"#,
    );
    let (server, _bodies) = local_chat(vec![text_chunks("hi")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());
    let id = s.session(ws.path());
    s.turn(&id, "hello");
    s.items_when(&id, |items| items.iter().any(|i| i["item"] == "turn.done"));
    let (status, body) = s.json(
        "POST",
        &format!("/sessions/{id}/command"),
        Some(&json!({"name": "probe"})),
    );
    assert_eq!(status, 200, "{body}");
    let check: Value = serde_json::from_str(body["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        check,
        json!({"decision": "ask", "decider": "person", "reason": "person: the user decides this call"})
    );
}

/// At a terminal a `person` ask is the person's, once: its prompt offers no
/// "allow for this run", and an `a` typed there allows this call alone, so
/// the next patch, which the mod no longer asks about, is asked again.
/// Driven through a pseudo-terminal (`script`), skipped where none is.
#[test]
fn omnix_run_at_a_terminal_asks_a_person_ask_once_and_never_for_the_run() {
    use std::io::Write;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "A\n").unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(
        mods.path(),
        "person",
        r#"let n = 0
export const register = on => {
  on('tool.check', async ($, e, next) => {
    n += 1
    if (n === 1) return { decision: 'ask', decider: 'person', reason: 'person: the user decides this call' }
    return next(e)
  })
}
"#,
    );
    let patch = |from: &str, to: &str| {
        format!("*** Begin Patch\n*** Update File: a.txt\n@@\n-{from}\n+{to}\n*** End Patch\n")
    };
    let (server, _bodies) = anthropic(vec![
        json!({"content": [{"type": "tool_use", "id": "tu1", "name": "apply_patch", "input": {"patch": patch("A", "B")}}], "stop_reason": "tool_use", "usage": usage()}),
        json!({"content": [{"type": "tool_use", "id": "tu2", "name": "apply_patch", "input": {"patch": patch("B", "C")}}], "stop_reason": "tool_use", "usage": usage()}),
        json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn", "usage": usage()}),
    ]);
    let home = home_for(&server.base_url());
    let cmd = format!(
        "{} run --tools --mod-dir '{}' 'edit it'",
        omnix_bin(),
        mods.path().display()
    );
    let spawned = Command::new("script")
        .args(["-qec", &cmd, "/dev/null"])
        .current_dir(ws.path())
        .env("OMNIX_HOME", home.path())
        .env("OMNIX_USER_HOME", user_home.path())
        .env("OMNIX_ANTHROPIC_API_KEY", "test-key")
        .env_remove("OMNIX_MOD_DIRS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        println!("skipped: no script(1) to give omnix run a terminal");
        return;
    };
    let mut stdin = child.stdin.take().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(5));
    stdin.write_all(b"a\r").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(5));
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("person: the user decides this call"),
        "the prompt never named the mod's reason: {text}"
    );
    let first = text.find("allow `apply_patch`").expect("no prompt");
    let first_prompt = &text[first..];
    let first_prompt = &first_prompt[..first_prompt.find('\n').unwrap_or(first_prompt.len())];
    assert!(
        !first_prompt.contains("[a]llow"),
        "a person prompt offered allow for this run: {first_prompt}"
    );
    assert_eq!(
        text.matches("allow `apply_patch`").count(),
        2,
        "the second patch ran unasked: {text}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "B\n",
        "{text}"
    );
}

/// A `decider: "person"` park in a child agent's
/// session is decided by the plugin that created the ROOT of its `parent`
/// chain, and by no other plugin, nor by one that created only a
/// descendant. Needs the `hello` plugin built in (`--features hello`).
/// The child's log is written beside the root's, since a mock model cannot
/// tell a child's first request from its parent's; the route's answer past
/// its ownership check is whatever the decisions path says of a park that
/// no turn waits on, anything but the 403 that check gives.
#[cfg(feature = "hello")]
#[test]
fn a_roots_plugin_decides_a_child_agents_person_park() {
    let ws = tempfile::tempdir().unwrap();
    let user_home = tempfile::tempdir().unwrap();
    let mods = tempfile::tempdir().unwrap();
    write_mod(mods.path(), "person", PERSON);
    let (server, _bodies) = local_chat(vec![text_chunks("done")], "word");
    let home = local_home(&server.base_url());
    let s = serve(home.path(), user_home.path(), mods.path());

    let child_of = |parent: &str, id: &str, plugin: Option<&str>| {
        let dir = home.path().join("runs").join(id);
        omnix::log::write_header(&dir, id, "default", "", "pending", "1").unwrap();
        let mut data = json!({"cwd": ws.path().to_str().unwrap(), "tools": [], "parent": parent, "kind": "agent"});
        if let Some(plugin) = plugin {
            data["plugin"] = json!(plugin);
        }
        omnix::log::append_item(&dir, "session", data).unwrap();
        omnix::log::append_item(
            &dir,
            "approval.needed",
            json!({"tool_call_id": "c1", "approval_id": "a1", "name": "read_file", "decider": "person", "reason": "person: the user decides this call"}),
        )
        .unwrap();
    };
    let decide = |plugin: &str, session: &str| {
        s.json(
            "POST",
            &format!("/plugins/{plugin}/decide"),
            Some(&json!({"session": session, "tool_call_id": "c1", "allow": true})),
        )
    };

    let (status, body) = s.json(
        "POST",
        "/plugins/hello/start",
        Some(&json!({"text": "hi", "cwd": ws.path().to_str().unwrap()})),
    );
    assert_eq!(status, 200, "{body}");
    let root = body["session"].as_str().unwrap().to_string();
    s.items_when(&root, |items| {
        items.iter().any(|i| i["item"] == "turn.done")
    });
    child_of(&root, "dead0001", None);
    child_of("dead0001", "dead0002", None);

    for child in ["dead0001", "dead0002"] {
        let (status, body) = decide("hello", child);
        assert_ne!(status, 403, "the root's plugin decides {child}: {body}");
        // Another plugin never does: this binary carries `hello` alone, so
        // `plugins.rs`'s `another_plugin_never_decides_a_child_of_a_session_it_did_not_drive`
        // holds that refusal.
    }

    // A plugin that created only a descendant of the user's root is refused.
    let users = s.session(ws.path());
    child_of(&users, "dead0003", Some("hello"));
    let (status, body) = decide("hello", "dead0003");
    assert_eq!(status, 403, "{body}");
}

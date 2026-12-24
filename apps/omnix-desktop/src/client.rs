//! A thin blocking HTTP client over `omnix serve` (`docs/omnix.md` 4.10). Every Tauri command in `commands.rs` is
//! a direct call over one of these methods plus the bearer token from
//! `~/.omnix/serve.json`; nothing here decides anything the server did not
//! already decide.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// `~/.omnix/serve.json`, written by `omnix serve` on boot and deleted on a
/// clean exit (`docs/omnix.md` 4.10).
#[derive(Debug, Clone, Deserialize)]
pub struct ServeInfo {
    pub port: u16,
    pub token: String,
    #[allow(dead_code)] // read for completeness; this client never signals the pid
    pub pid: u32,
}

/// One turn's body for `POST /sessions/{id}/turns`: the composer's text,
/// picker choice and strip, each optional field left off the body when
/// unset and `attachments` left off when empty. It reads the same named
/// keys `ui/js/api.js` passes to the `send_turn` command.
#[derive(Debug, Deserialize, Serialize)]
pub struct TurnRequest {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "no_attachments")]
    pub attachments: Option<Vec<Value>>,
}

fn no_attachments(list: &Option<Vec<Value>>) -> bool {
    list.as_ref().is_none_or(Vec::is_empty)
}

/// Reads `<home>/serve.json`. `None` for a missing file, never an error: a
/// fresh install has no server running, and that is the normal case
/// `ensure_server` starts from.
pub fn read_serve_info(home: &Path) -> Result<Option<ServeInfo>> {
    let path = home.join("serve.json");
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(Some(serde_json::from_str(&text)?))
}

/// A connection to `omnix serve`: the base address and the per boot token
/// every route but `/health` needs as `Authorization: Bearer <token>`.
/// Clones share the pair, so a server restarted by the supervisor
/// (`lifecycle.rs`) reaches every holder through one [`Client::repoint`].
#[derive(Clone)]
pub struct Client {
    conn: Arc<RwLock<(String, String)>>,
    http: reqwest::blocking::Client,
}

impl Client {
    pub fn new(info: &ServeInfo) -> Result<Client> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the HTTP client")?;
        Ok(Client {
            conn: Arc::new(RwLock::new((
                format!("http://127.0.0.1:{}", info.port),
                info.token.clone(),
            ))),
            http,
        })
    }

    fn base(&self) -> String {
        self.conn.read().unwrap().0.clone()
    }

    fn token(&self) -> String {
        self.conn.read().unwrap().1.clone()
    }

    /// Points this client, and every clone of it, at `other`'s server.
    pub fn repoint(&self, other: &Client) {
        let next = other.conn.read().unwrap().clone();
        *self.conn.write().unwrap() = next;
    }

    fn get(&self, path: &str) -> Result<Value> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .send()
            .with_context(|| format!("GET {path}"))?;
        expect_ok(resp)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let resp = self
            .http
            .post(format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .json(body)
            .send()
            .with_context(|| format!("POST {path}"))?;
        expect_ok(resp)
    }

    /// `GET /health` with a short timeout, used only to decide whether a
    /// server is already up; a connection refused is "not healthy", not an
    /// error the caller needs to see.
    pub fn health(&self) -> bool {
        let short = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build();
        let Ok(short) = short else { return false };
        short
            .get(format!("{}/health", self.base()))
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// `GET /health`: version, providers and open sessions, for the sidebar
    /// footer's server version in the built app.
    /// Distinct from the boolean `health` above, which only
    /// decides whether to spawn a server and never carries the body.
    pub fn health_full(&self) -> Result<Value> {
        self.get("/health")
    }

    /// `GET /account`: how each provider is signed in, `{providers:
    /// [{id, kind, plan?, logged_in}]}`, for the sidebar's account row.
    pub fn account(&self) -> Result<Value> {
        self.get("/account")
    }

    /// `GET /routes`: the routing table with scores and cooldowns.
    pub fn routes(&self) -> Result<Value> {
        self.get("/routes")
    }

    /// `GET /sessions/{id}/wait?until=&timeout=`: `{id, state}` once `until`
    /// is reached, or the same shape at a 408 timeout, both a normal
    /// return, since a caller polls for either the same way `apps/omnix`'s
    /// own client does (`docs/omnix.md` 4.10). A 404 (an id this server never
    /// logged) is the one status this treats as an error.
    pub fn wait_session(&self, id: &str, until: &str, timeout: Option<u64>) -> Result<Value> {
        let mut path = format!("/sessions/{id}/wait?until={until}");
        if let Some(secs) = timeout {
            path.push_str(&format!("&timeout={secs}"));
        }
        let resp = self
            .http
            .get(format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .send()
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if status.as_u16() == 200 || status.as_u16() == 408 {
            return serde_json::from_str(&text)
                .with_context(|| format!("parse response body: {text}"));
        }
        bail!("GET {path}: status {status}: {text}")
    }

    /// Opens the server wide `GET /events` firehose as a blocking response
    /// read line by line on the caller's thread (`events.rs`'s `spawn_all`),
    /// the same shape `open_events` opens for one session.
    pub fn open_sessions_stream(&self) -> Result<reqwest::blocking::Response> {
        let resp = self
            .http
            .get(format!("{}/events", self.base()))
            .bearer_auth(self.token())
            .send()
            .context("GET /events")?;
        if !resp.status().is_success() {
            bail!("GET /events: status {}", resp.status().as_u16());
        }
        Ok(resp)
    }

    /// `GET /sessions/{id}/log?after=&limit=`: one page
    /// of the log, `{items, more}`, each item `{item, data, seq}`.
    pub fn session_log(&self, id: &str, after: u64, limit: u64) -> Result<Value> {
        self.get(&format!("/sessions/{id}/log?after={after}&limit={limit}"))
    }

    /// `POST /sessions/{id}/compact`: `{compacted}`, a 409
    /// while a turn runs.
    pub fn compact(&self, id: &str) -> Result<Value> {
        self.post(&format!("/sessions/{id}/compact"), &json!({}))
    }

    /// `POST /sessions/{id}/shell`: logs a `!` line's card,
    /// `{command, output, exit_code, interrupted}`, which the composer ran
    /// in the session's terminal; a 204 is `Null`.
    pub fn shell(&self, id: &str, card: &Value) -> Result<Value> {
        self.post(&format!("/sessions/{id}/shell"), card)
    }

    /// `GET /sessions`: `[{id, capability, model?, cost_usd?, started_at}]`.
    pub fn sessions(&self) -> Result<Value> {
        self.get("/sessions")
    }

    /// Whether `token` is actually accepted by the server right now. A bare
    /// `health()` only proves something is listening on the port and
    /// answering `/health`, which needs no token (`docs/omnix.md` 4.16); it
    /// says nothing about whether *this* token is the one that server
    /// issued. A serve.json left over from a server that has since restarted
    /// with a fresh token reads as healthy but is stale, and every
    /// authenticated route then 401s forever. `GET /sessions` is the
    /// cheapest authenticated route every server exposes, so it is the one
    /// used to tell "healthy" from "healthy and mine".
    pub fn authenticated(&self) -> bool {
        self.sessions().is_ok()
    }

    /// `GET /sessions/{id}`: the log items for one session.
    pub fn session(&self, id: &str) -> Result<Value> {
        self.get(&format!("/sessions/{id}"))
    }

    /// `POST /sessions`: `{capability, cwd?}` -> `{id}`.
    pub fn create_session(&self, capability: &str, cwd: Option<&str>) -> Result<String> {
        let body = json!({"capability": capability, "cwd": cwd});
        let value = self.post("/sessions", &body)?;
        value["id"]
            .as_str()
            .map(str::to_string)
            .context("`/sessions` response had no `id`")
    }

    /// `POST /sessions/{id}/turns`: `{text, model?, effort?, attachments?}`,
    /// the composer's picker choice and strip for this turn (docs/omnix.md
    /// 4.10), answered `{turn}`, the id a steer's `expected_turn` names.
    /// Any other status names the server's own body, so a refused
    /// attachment's reason reaches the strip and a 409 (a turn already
    /// running) reaches a queued message, which goes back in the queue.
    pub fn send_turn(&self, id: &str, turn: &TurnRequest) -> Result<Value> {
        let body = serde_json::to_value(turn)?;
        let resp = self
            .http
            .post(format!("{}/sessions/{id}/turns", self.base()))
            .bearer_auth(self.token())
            .json(&body)
            .send()
            .with_context(|| format!("POST /sessions/{id}/turns"))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if status.as_u16() != 202 {
            bail!("POST /sessions/{id}/turns: status {status} {text}")
        }
        serde_json::from_str(&text).with_context(|| format!("parse response body: {text}"))
    }

    /// `GET /sessions/{id}/attachments/{file}`: one stored attachment's
    /// bytes and its `Content-Type`.
    pub fn attachment(&self, id: &str, file: &str) -> Result<(String, Vec<u8>)> {
        self.get_bytes(&format!("/sessions/{id}/attachments/{file}"))
    }

    /// `GET path`: the answer's `Content-Type` and bytes, or its status.
    fn get_bytes(&self, path: &str) -> Result<(String, Vec<u8>)> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .send()
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GET {path}: status {status}");
        }
        let mime = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        Ok((mime, resp.bytes()?.to_vec()))
    }

    /// Any route under `/plugins` (`src/plugins.rs`): the method, path and
    /// JSON body as the UI names them, answered as `expect_ok` reads it.
    pub fn plugin_request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .with_context(|| format!("bad method {method}"))?;
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base()))
            .bearer_auth(self.token());
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req.send().with_context(|| format!("{method} {path}"))?;
        expect_ok(resp)
    }

    /// `POST /shutdown`: the server answers 202 and
    /// then runs its clean exit path.
    pub fn shutdown(&self) -> Result<Value> {
        self.request("post", "/shutdown", None, Duration::from_secs(2))
    }

    /// One request with its own `timeout` (the Settings page's routes,
    /// `desk.rs`), answered as `expect_ok` reads it.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let method = reqwest::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
            .with_context(|| format!("bad method {method}"))?;
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .timeout(timeout);
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req.send().with_context(|| format!("{method} {path}"))?;
        expect_ok(resp)
    }

    /// One file of a plugin's embedded bundle, `GET /plugins/{id}/ui/{file}`:
    /// its `Content-Type` and bytes.
    pub fn plugin_asset(&self, path: &str) -> Result<(String, Vec<u8>)> {
        self.get_bytes(path)
    }

    /// `POST /sessions/{id}/decisions`: `{turn, tool_call_id, allow, remember}`.
    pub fn decide(
        &self,
        id: &str,
        turn: &str,
        tool_call_id: &str,
        allow: bool,
        remember: bool,
        note: Option<&str>,
    ) -> Result<()> {
        let mut body = json!({
            "turn": turn,
            "tool_call_id": tool_call_id,
            "allow": allow,
            "remember": remember,
        });
        if let Some(note) = note {
            body["note"] = json!(note);
        }
        self.post(&format!("/sessions/{id}/decisions"), &body)?;
        Ok(())
    }

    /// `POST /sessions/{id}/rename`: `{title}` -> `{id, title}`, the title
    /// as the server stored it (trimmed).
    pub fn rename_session(&self, id: &str, title: &str) -> Result<Value> {
        self.post(&format!("/sessions/{id}/rename"), &json!({"title": title}))
    }

    /// `POST /sessions/{id}/sandbox`: `{mode}` -> `{id,
    /// sandbox}`, the session's commands' mode from their next call on.
    pub fn set_sandbox(&self, id: &str, mode: &str) -> Result<Value> {
        self.post(&format!("/sessions/{id}/sandbox"), &json!({"mode": mode}))
    }

    /// `POST /sessions/{id}/fork`: `{at_item}` forks the
    /// log up to and including that item, `None` the whole log; `{id}`,
    /// the new session.
    pub fn fork_session(&self, id: &str, at_item: Option<u64>) -> Result<Value> {
        let body = match at_item {
            Some(at) => json!({"at_item": at}),
            None => json!({}),
        };
        self.post(&format!("/sessions/{id}/fork"), &body)
    }

    /// `POST /sessions/{id}/turns/{turn}/undo` (or `/redo`):
    /// `{files}`, the cwd-relative files written back.
    pub fn undo_turn(&self, id: &str, turn: &str, redo: bool) -> Result<Value> {
        let verb = if redo { "redo" } else { "undo" };
        self.post(&format!("/sessions/{id}/turns/{turn}/{verb}"), &json!({}))
    }

    /// `DELETE /sessions/{id}` (`?force=1` stops a running turn first):
    /// `{deleted: [ids]}`, the session and every child agent under it.
    pub fn delete_session(&self, id: &str, force: bool) -> Result<Value> {
        let path = if force {
            format!("/sessions/{id}?force=1")
        } else {
            format!("/sessions/{id}")
        };
        let resp = self
            .http
            .delete(format!("{}{path}", self.base()))
            .bearer_auth(self.token())
            .send()
            .with_context(|| format!("DELETE {path}"))?;
        expect_ok(resp)
    }

    /// `POST /sessions/{id}/abort`: stops the turn after the current tool call.
    pub fn abort(&self, id: &str) -> Result<()> {
        self.post(&format!("/sessions/{id}/abort"), &json!({}))?;
        Ok(())
    }

    /// `POST /sessions/{id}/steer`: a message for the running turn, taken at
    /// its next model step boundary; an error naming status 409 when no
    /// turn runs or `expected_turn` names another one. `effort`
    /// raises the rest of the running turn.
    pub fn steer(
        &self,
        id: &str,
        text: &str,
        expected_turn: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let body = steer_body(text, expected_turn, effort);
        self.post(&format!("/sessions/{id}/steer"), &body)?;
        Ok(())
    }

    /// Opens the SSE stream for one session as a blocking response whose
    /// body is read line by line on the caller's thread (`events.rs` runs
    /// this on its own thread, per 4.12's `events(id)` command), replaying
    /// only the items above `after`, sent as `Last-Event-ID`
    /// (none for 0, the whole log). A 404 is `Gone`: the
    /// session was deleted, so a reconnect stops.
    pub fn open_events(&self, id: &str, after: u64) -> Result<reqwest::blocking::Response> {
        let mut request = self
            .http
            .get(format!("{}/sessions/{id}/events", self.base()))
            .bearer_auth(self.token());
        if after > 0 {
            request = request.header("Last-Event-ID", after.to_string());
        }
        let resp = request
            .send()
            .with_context(|| format!("GET /sessions/{id}/events"))?;
        if resp.status().as_u16() == 404 {
            return Err(Gone.into());
        }
        if !resp.status().is_success() {
            bail!(
                "GET /sessions/{id}/events: status {}",
                resp.status().as_u16()
            );
        }
        Ok(resp)
    }

    // --- Terminal pane ---

    /// `POST /sessions/{id}/terminals`: opens a pty for that session, `{id,
    /// shell, cwd}`.
    pub fn open_terminal(&self, session_id: &str) -> Result<Value> {
        self.post(&format!("/sessions/{session_id}/terminals"), &json!({}))
    }

    /// `POST /terminals/{id}/input`: `data` already base64, straight from the
    /// client's own encoding, so this never decodes or re-encodes it.
    pub fn terminal_input(&self, terminal_id: &str, data_b64: &str) -> Result<()> {
        self.post(
            &format!("/terminals/{terminal_id}/input"),
            &json!({"data": data_b64}),
        )?;
        Ok(())
    }

    pub fn terminal_resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.post(
            &format!("/terminals/{terminal_id}/resize"),
            &json!({"cols": cols, "rows": rows}),
        )?;
        Ok(())
    }

    pub fn terminal_close(&self, terminal_id: &str) -> Result<()> {
        self.post(&format!("/terminals/{terminal_id}/close"), &json!({}))?;
        Ok(())
    }

    /// Opens the terminal's own SSE output stream, same shape as
    /// `open_events` above.
    pub fn open_terminal_events(&self, terminal_id: &str) -> Result<reqwest::blocking::Response> {
        let resp = self
            .http
            .get(format!("{}/terminals/{terminal_id}/events", self.base()))
            .bearer_auth(self.token())
            .send()
            .with_context(|| format!("GET /terminals/{terminal_id}/events"))?;
        if !resp.status().is_success() {
            bail!(
                "GET /terminals/{terminal_id}/events: status {}",
                resp.status().as_u16()
            );
        }
        Ok(resp)
    }
}

/// A 2xx response is parsed as JSON (empty body reads as `Value::Null`); any
/// other status is an error carrying the body, so a failed call's message
/// names what the server actually said.
/// A session's stream answered 404: the session was deleted.
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the session is gone")
    }
}

impl std::error::Error for Gone {}

fn expect_ok(resp: reqwest::blocking::Response) -> Result<Value> {
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        bail!("server returned status {status}: {text}");
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("parse response body: {text}"))
}

/// Where the `omnix` binary is looked for when no server answers `/health`:
/// `OMNIX_BIN` first, then a binary named `omnix` (`omnix.exe` on Windows)
/// beside the running app's own executable (4.12: "starts it as a sidecar
/// when none runs").
pub fn find_omnix_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("OMNIX_BIN") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().context("resolve the current executable")?;
    let dir = exe
        .parent()
        .context("the current executable has no parent directory")?;
    let name = if cfg!(windows) { "omnix.exe" } else { "omnix" };
    let candidate = dir.join(name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        bail!(
            "no `omnix` binary found beside {} and OMNIX_BIN is not set",
            exe.display()
        )
    }
}

/// The `omnix serve` this app started: the process and its process tree
/// (`omnix::process::Tree`: a kill on close Job Object on Windows, its own
/// process group elsewhere). The server's own clean shutdown ends its
/// terminals and subscription CLIs; the tree kill is the backstop when it
/// cannot (a crash, a server past its stop budget). On Windows the job
/// holds every descendant, so the kill, or dropping this and closing the
/// job, ends them all and an app that dies takes its server with it. On
/// Unix the kill signals the server's process group only: terminals run in
/// their own session and the CLIs and the account probe in their own
/// groups, so they are not covered there.
pub struct Spawned {
    pub child: std::process::Child,
    tree: omnix::process::Tree,
}

impl Spawned {
    pub fn spawn(cmd: &mut std::process::Command) -> std::io::Result<Spawned> {
        let (child, tree) = omnix::process::Tree::spawn(cmd)?;
        Ok(Spawned { child, tree })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The exit status once the server has exited, `None` while it runs.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Ends the whole tree and reaps the server.
    pub fn kill(&mut self) {
        self.tree.kill();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads `serve.json` and checks it is both healthy and still authenticates
/// this token; if either fails, spawns the `omnix` binary with `serve` and
/// waits up to five seconds for a *different* server (a different pid than
/// whatever was stale) to appear, answer healthy and authenticate (4.12,
/// mirroring `apps/omnix/src/tui/client.rs::ensure_server`).
///
/// The pid check matters on its own: a server that restarted between one
/// launch and the next leaves the previous serve.json in place for a moment, and
/// without it the wait loop below could read that same stale file back and
/// declare success before the new process has written its own.
///
/// Returns the spawned child only when this call actually spawned one, so
/// the caller (`main.rs`'s exit handling) kills only a process it started
/// and never a server it merely found already running.
pub fn ensure_server(home: &Path) -> Result<(ServeInfo, Client, Option<Spawned>)> {
    let stale = read_serve_info(home)?;
    if let Some(info) = &stale
        && let Ok(client) = Client::new(info)
        && client.health()
        && client.authenticated()
    {
        return Ok((info.clone(), client, None));
    }

    let binary = find_omnix_binary()?;
    // `--port 0` binds an ephemeral port (`apps/omnix/src/serve.rs`) rather
    // than the CLI's own fixed default (31339), so two homes can each run
    // their own server at once instead of colliding on the same port; the
    // real port this app then talks to is whatever `serve.json` reports
    // once the wait loop below finds it, never this flag's own value.
    //
    // `command` gives the server a hidden console, which every console
    // program it starts inherits, so none of them opens a window either
    // (`DETACHED_PROCESS` would leave it no console at all, and each such
    // grandchild would open its own). On Windows it also runs in a Job
    // Object that kills it when its last handle closes: the handle is kept
    // with the child ([`Spawned`]) for as long as the app holds it, so an
    // app killed or crashed takes its server with it, where
    // `shutdown_spawned_server` never runs.
    //
    // Its stdout and stderr (the listening line, sweep notices, a panic's
    // backtrace) are copied into `<home>/logs/serve.log`,
    // rotated as the app's own log is.
    let mut cmd = omnix::process::command(&binary);
    cmd.arg("serve").args(["--port", "0"]);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child =
        Spawned::spawn(&mut cmd).with_context(|| format!("spawn `{}` serve", binary.display()))?;
    let log = crate::lifecycle::serve_log(home);
    if let Err(e) = &log {
        eprintln!("serve.log could not be opened, its output is dropped: {e}");
    }
    let drain = |reader: Box<dyn std::io::Read + Send>| match &log {
        Ok(log) => crate::lifecycle::pipe_to_log(reader, log.clone()),
        // Still read, or a full pipe would stall the server.
        Err(_) => {
            let mut reader = reader;
            std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
        }
    };
    if let Some(out) = child.child.stdout.take() {
        drain(Box::new(out));
    }
    if let Some(err) = child.child.stderr.take() {
        drain(Box::new(err));
    }

    // Only the child's own serve.json counts: another server that took the home meanwhile is not the one this
    // app started, stops or supervises. A child that exits or never answers
    // is killed and reaped before the error, never left running unowned.
    // A child that lost the home's `serve.lock` to a server that started
    // meanwhile exits at once; that server, healthy and authenticated, is
    // then the one found, as if it had been running before (no child).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(info)) = read_serve_info(home)
            && info.pid == child.id()
            && let Ok(client) = Client::new(&info)
            && client.health()
            && client.authenticated()
        {
            return Ok((info, client, Some(child)));
        }
        if let Some(status) = child.exited() {
            if let Some(found) = running_server(home, child.id()) {
                child.kill();
                return Ok(found);
            }
            if Instant::now() >= deadline {
                child.kill();
                bail!("`omnix serve` exited before it answered ({status}); see logs/serve.log");
            }
        } else if Instant::now() >= deadline {
            child.kill();
            bail!("`omnix serve` did not become healthy within five seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A healthy, authenticated server at `home` that is not `ours`, with no
/// child: the one a lost `serve.lock` race left running.
fn running_server(home: &Path, ours: u32) -> Option<(ServeInfo, Client, Option<Spawned>)> {
    let info = read_serve_info(home).ok().flatten()?;
    let client = Client::new(&info).ok()?;
    (info.pid != ours && client.health() && client.authenticated()).then_some((info, client, None))
}

/// Kills the `omnix serve` process this app itself spawned (never
/// one it merely found running: `spawned` is only ever `Some` when
/// `ensure_server` reports a child it started) and removes the serve.json
/// that child wrote, matched by pid so a server that raced in a replacement
/// file after the kill is not the one deleted.
pub fn shutdown_spawned_server(home: &Path, spawned: &mut Option<Spawned>) {
    let Some(mut child) = spawned.take() else {
        return;
    };
    let pid = child.id();
    child.kill();
    if let Ok(Some(info)) = read_serve_info(home)
        && info.pid == pid
    {
        let _ = std::fs::remove_file(home.join("serve.json"));
    }
}

/// `POST /sessions/{id}/steer`'s body: the text, then `expected_turn` and
/// `effort` only when given.
fn steer_body(text: &str, expected_turn: Option<&str>, effort: Option<&str>) -> Value {
    let mut body = json!({ "text": text });
    if let Some(turn) = expected_turn {
        body["expected_turn"] = json!(turn);
    }
    if let Some(effort) = effort {
        body["effort"] = json!(effort);
    }
    body
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_steer_carries_effort_only_when_it_raises_the_turn() {
        assert_eq!(steer_body("go", None, None), json!({"text": "go"}));
        assert_eq!(
            steer_body("ultrathink", Some("t1"), Some("xhigh")),
            json!({"text": "ultrathink", "expected_turn": "t1", "effort": "xhigh"})
        );
    }

    #[test]
    fn a_missing_serve_json_reads_as_none_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let info = read_serve_info(dir.path()).unwrap();
        assert!(info.is_none());
    }

    #[test]
    fn a_well_formed_serve_json_parses_port_token_and_pid() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("serve.json"),
            r#"{"port": 31339, "token": "abc", "pid": 42}"#,
        )
        .unwrap();
        let info = read_serve_info(dir.path()).unwrap().unwrap();
        assert_eq!(info.port, 31339);
        assert_eq!(info.token, "abc");
        assert_eq!(info.pid, 42);
    }

    /// A tiny HTTP server for the tests below: `/health` and `/sessions`
    /// (the two routes `ensure_server`'s reuse check calls) each answer
    /// however `health_body` and `sessions_status` say to, every other path
    /// gets a 404. Kept minimal on purpose: these tests are about
    /// `ensure_server`'s own decision, not about exercising a real router.
    fn spawn_fake_omnix(health_body: &'static str, sessions_status: &'static str) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                use std::io::{BufRead, BufReader, Read, Write};
                let mut reader = BufReader::new(&stream);
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                // Drain the rest of the request before closing, or Windows
                // sends a hard reset instead of a clean FIN and the client
                // can read a reset in place of the response.
                let mut buf = [0u8; 1024];
                let _ = reader.read(&mut buf);
                let body = if request_line.contains("/sessions") {
                    format!(
                        "HTTP/1.1 {sessions_status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{health_body}",
                        health_body.len()
                    )
                };
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    /// A child that lost `serve.lock` exits; a healthy,
    /// authenticated server at the home with another pid is then the one
    /// found, with no child, and our own pid or a dead server is not.
    #[test]
    fn a_server_that_won_the_lock_is_found_when_ours_exits() {
        let port = spawn_fake_omnix("{}", "200 OK");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"port": {port}, "token": "abc", "pid": 7}}"#),
        )
        .unwrap();
        let (info, _client, child) = running_server(dir.path(), 8).unwrap();
        assert_eq!((info.port, info.pid), (port, 7));
        assert!(child.is_none(), "the found server is not ours to stop");
        assert!(running_server(dir.path(), 7).is_none(), "our own pid");
        let rejecting = spawn_fake_omnix("{}", "401 Unauthorized");
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"port": {rejecting}, "token": "abc", "pid": 7}}"#),
        )
        .unwrap();
        assert!(running_server(dir.path(), 8).is_none(), "not authenticated");
    }

    #[test]
    fn ensure_server_reuses_a_healthy_server_without_spawning_one() {
        // A server that answers /health and authenticates at the recorded
        // port means ensure_server must return immediately: no OMNIX_BIN is
        // set here, so a spawn attempt would fail this test.
        let port = spawn_fake_omnix("{}", "200 OK");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"port": {port}, "token": "abc", "pid": 1}}"#),
        )
        .unwrap();
        let (info, _client, child) = ensure_server(dir.path()).unwrap();
        assert_eq!(info.port, port);
        assert!(
            child.is_none(),
            "reusing an existing server must not report a spawned child"
        );
    }

    #[test]
    fn a_serve_json_that_401s_on_sessions_is_not_reused_even_though_health_passes() {
        // The stale-token bug this guards: a server answering /health but
        // rejecting the recorded token on an authenticated route must not
        // be treated as "connected". `authenticated()` is the direct unit
        // under test; `ensure_server`'s own reuse branch is built from it.
        let port = spawn_fake_omnix("{}", "401 Unauthorized");
        let client = Client::new(&ServeInfo {
            port,
            token: "stale".into(),
            pid: 1,
        })
        .unwrap();
        assert!(client.health());
        assert!(!client.authenticated());
    }

    #[test]
    fn find_omnix_binary_honours_omnix_bin_over_the_sidecar_search() {
        // SAFETY: this test suite does not read OMNIX_BIN concurrently from
        // another thread; the var is restored before the function returns.
        unsafe {
            std::env::set_var("OMNIX_BIN", "/somewhere/omnix");
        }
        let found = find_omnix_binary().unwrap();
        assert_eq!(found, PathBuf::from("/somewhere/omnix"));
        unsafe {
            std::env::remove_var("OMNIX_BIN");
        }
    }

    /// A one-shot fake server: replies with `status_line` and `body` to the
    /// first request on an ephemeral port, then stops (the tests below each
    /// make exactly one call). Mirrors `ensure_server_reuses_a_healthy_server...`
    /// above, which needs a loop since `ensure_server` may probe more than
    /// once; a single `wait_session` or `health_full` call never does.
    fn fake_response_server(status_line: &'static str, body: &'static str) -> Client {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            }
        });
        Client::new(&ServeInfo {
            port,
            token: "abc".into(),
            pid: 1,
        })
        .unwrap()
    }

    /// A `!` line's card reaches the shell route as the body
    /// `tui_routes::shell` takes, and its 204 reads as `Null`.
    #[test]
    fn a_shell_card_posts_to_the_shell_route_and_a_204_is_null() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::{Read, Write};
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.ends_with(b"}") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            String::from_utf8_lossy(&request).into_owned()
        });
        let client = Client::new(&ServeInfo {
            port,
            token: "abc".into(),
            pid: 1,
        })
        .unwrap();
        let card =
            json!({"command": "echo hi", "output": "hi\n", "exit_code": 0, "interrupted": false});
        assert_eq!(client.shell("s1", &card).unwrap(), Value::Null);
        let request = seen.join().unwrap();
        assert!(request.starts_with("POST /sessions/s1/shell "), "{request}");
        let body: Value =
            serde_json::from_str(&request[request.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        assert_eq!(body, card);
    }

    #[test]
    fn wait_session_returns_the_body_on_a_200() {
        let client = fake_response_server("200 OK", r#"{"id":"s1","state":"idle"}"#);
        let value = client.wait_session("s1", "idle", None).unwrap();
        assert_eq!(value["state"], "idle");
    }

    #[test]
    fn wait_session_returns_the_body_on_a_408_timeout_too() {
        let client = fake_response_server("408 Request Timeout", r#"{"state":"parked"}"#);
        let value = client.wait_session("s1", "done", Some(1)).unwrap();
        assert_eq!(value["state"], "parked");
    }

    #[test]
    fn wait_session_treats_a_404_as_an_error() {
        let client = fake_response_server("404 Not Found", "");
        assert!(client.wait_session("gone", "idle", None).is_err());
    }

    /// A one request server that answers `status_line`/`body` and hands
    /// back the request it read, so a test can check the method, path and
    /// body a client call sent.
    fn capturing_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (Client, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let client = Client::new(&ServeInfo {
            port,
            token: "abc".into(),
            pid: 1,
        })
        .unwrap();
        (client, rx)
    }

    /// A reconnect asks for the items above the last `seq`
    /// it drew, as `Last-Event-ID`; a first open after 0 sends none.
    #[test]
    fn open_events_sends_the_last_seq_as_last_event_id() {
        let (client, rx) = capturing_server("200 OK", "");
        client.open_events("s1", 42).unwrap();
        let request = rx.recv().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /sessions/s1/events "), "{request}");
        assert!(request.contains("last-event-id: 42\r\n"), "{request}");

        let (client, rx) = capturing_server("200 OK", "");
        client.open_events("s1", 0).unwrap();
        let request = rx.recv().unwrap().to_ascii_lowercase();
        assert!(!request.contains("last-event-id"), "{request}");

        let (client, _rx) = capturing_server("404 Not Found", "");
        let err = client.open_events("s1", 3).unwrap_err();
        assert!(err.is::<Gone>(), "{err}");
    }

    #[test]
    fn session_log_and_compact_call_their_routes() {
        let (client, rx) = capturing_server("200 OK", r#"{"items":[],"more":false}"#);
        let page = client.session_log("s1", 500, 500).unwrap();
        assert_eq!(page["more"], false);
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("GET /sessions/s1/log?after=500&limit=500 "),
            "{request}"
        );

        let (client, rx) = capturing_server("200 OK", r#"{"compacted":true}"#);
        assert_eq!(client.compact("s1").unwrap()["compacted"], true);
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("POST /sessions/s1/compact "),
            "{request}"
        );
    }

    #[test]
    fn a_settings_request_sends_its_method_path_and_body() {
        let (client, rx) = capturing_server("200 OK", r#"{"provider":"local","reachable":true}"#);
        let body = serde_json::json!({"provider": "local"});
        let answer = client
            .request("post", "/doctor/probe", Some(&body), Duration::from_secs(5))
            .unwrap();
        assert_eq!(answer["reachable"], true);
        let request = rx.recv().unwrap();
        assert!(request.starts_with("POST /doctor/probe "), "{request}");
        assert!(request.ends_with(r#"{"provider":"local"}"#), "{request}");
    }

    #[test]
    fn set_sandbox_posts_the_mode_and_returns_the_rows_sandbox() {
        let (client, rx) = capturing_server(
            "200 OK",
            r#"{"id":"s1","sandbox":{"mode":"read-only","enforcement":"full","reason":null}}"#,
        );
        let value = client.set_sandbox("s1", "read-only").unwrap();
        assert_eq!(value["sandbox"]["mode"], "read-only");
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("POST /sessions/s1/sandbox "),
            "{request}"
        );
        assert!(request.contains(r#"{"mode":"read-only"}"#), "{request}");
    }

    #[test]
    fn rename_session_posts_the_title_and_returns_the_stored_one() {
        let (client, rx) = capturing_server("200 OK", r#"{"id":"s1","title":"Named"}"#);
        let value = client.rename_session("s1", "  Named  ").unwrap();
        assert_eq!(value["title"], "Named");
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("POST /sessions/s1/rename "),
            "{request}"
        );
        assert!(request.contains(r#"{"title":"  Named  "}"#), "{request}");
    }

    #[test]
    fn fork_session_posts_at_item_only_when_given() {
        let (client, rx) = capturing_server("200 OK", r#"{"id":"s2"}"#);
        let value = client.fork_session("s1", Some(4)).unwrap();
        assert_eq!(value["id"], "s2");
        let request = rx.recv().unwrap();
        assert!(request.starts_with("POST /sessions/s1/fork "), "{request}");
        assert!(request.ends_with(r#"{"at_item":4}"#), "{request}");

        let (client, rx) = capturing_server("200 OK", r#"{"id":"s3"}"#);
        client.fork_session("s1", None).unwrap();
        let request = rx.recv().unwrap();
        assert!(request.ends_with("\r\n\r\n{}"), "{request}");
    }

    #[test]
    fn undo_turn_posts_undo_or_redo_for_the_turn() {
        let (client, rx) = capturing_server("200 OK", r#"{"files":["a.txt"]}"#);
        let value = client.undo_turn("s1", "t1", false).unwrap();
        assert_eq!(value["files"][0], "a.txt");
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("POST /sessions/s1/turns/t1/undo "),
            "{request}"
        );

        let (client, rx) = capturing_server("200 OK", r#"{"files":[]}"#);
        client.undo_turn("s1", "t1", true).unwrap();
        let request = rx.recv().unwrap();
        assert!(
            request.starts_with("POST /sessions/s1/turns/t1/redo "),
            "{request}"
        );
    }

    #[test]
    fn delete_session_sends_delete_with_force_only_when_asked() {
        let (client, rx) = capturing_server("200 OK", r#"{"deleted":["s1"]}"#);
        let value = client.delete_session("s1", false).unwrap();
        assert_eq!(value["deleted"][0], "s1");
        assert!(rx.recv().unwrap().starts_with("DELETE /sessions/s1 "));

        let (client, rx) = capturing_server("200 OK", r#"{"deleted":["s1"]}"#);
        client.delete_session("s1", true).unwrap();
        assert!(
            rx.recv()
                .unwrap()
                .starts_with("DELETE /sessions/s1?force=1 ")
        );
    }

    #[test]
    fn delete_session_names_the_409_body_when_a_turn_runs() {
        let (client, _rx) = capturing_server("409 Conflict", r#"{"error":"a turn is running"}"#);
        let err = client.delete_session("s1", false).unwrap_err().to_string();
        assert!(
            err.contains("409") && err.contains("a turn is running"),
            "{err}"
        );
    }

    /// A restarted server has a new port and token;
    /// every clone of the client (the firehose's, each follower's) follows
    /// the repoint without being handed a new one.
    #[test]
    fn a_repoint_moves_every_clone_to_the_new_server() {
        let (old, _rx) = capturing_server("200 OK", "{}");
        let held = old.clone();
        let (new, rx) = capturing_server("200 OK", r#"{"version":"9"}"#);
        old.repoint(&new);
        assert_eq!(held.health_full().unwrap()["version"], "9");
        assert!(rx.recv().unwrap().starts_with("GET /health "));
    }

    #[test]
    fn shutdown_posts_the_route_with_the_token() {
        let (client, rx) = capturing_server("202 Accepted", r#"{"stopping":true}"#);
        client.shutdown().unwrap();
        let request = rx.recv().unwrap();
        assert!(request.starts_with("POST /shutdown "), "{request}");
        assert!(
            request.to_ascii_lowercase().contains("bearer abc"),
            "{request}"
        );
    }

    #[test]
    fn health_full_returns_the_health_body() {
        let client = fake_response_server("200 OK", r#"{"version":"0.2.0"}"#);
        let value = client.health_full().unwrap();
        assert_eq!(value["version"], "0.2.0");
    }

    /// A real, killable child process using nothing this crate does not
    /// already depend on: `ping` on Windows (`pause` reads the end of the
    /// null stdin and exits at once) and `sleep 600` elsewhere, so
    /// `child.id()` names a live pid the shutdown tests below can actually
    /// kill.
    pub(crate) fn spawn_long_lived_child() -> Spawned {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "600", "127.0.0.1"])
        } else {
            ("sleep", &["600"])
        };
        Spawned::spawn(
            omnix::process::command(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
        .expect("a long lived child starts")
    }

    /// A kill ends the server's own children too, not only
    /// the server process (a leaked job would keep them alive).
    #[cfg(windows)]
    #[test]
    fn a_kill_ends_the_servers_children_too() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("ticks.txt");
        let file = std::fs::File::create(&out).unwrap();
        let mut spawned = Spawned::spawn(
            omnix::process::command("cmd")
                .args(["/c", "ping -n 60 127.0.0.1 & echo done"])
                .stdin(std::process::Stdio::null())
                .stdout(file),
        )
        .unwrap();
        let size = || std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let start = Instant::now();
        while size() == 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "no output");
            std::thread::sleep(Duration::from_millis(50));
        }
        spawned.kill();
        std::thread::sleep(Duration::from_millis(300));
        let after = size();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(size(), after, "the server's child still writes");
    }

    #[test]
    fn shutdown_kills_the_spawned_child_and_removes_its_own_serve_json() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn_long_lived_child();
        let pid = child.id();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"port": 1, "token": "abc", "pid": {pid}}}"#),
        )
        .unwrap();
        let mut spawned = Some(child);
        shutdown_spawned_server(dir.path(), &mut spawned);
        assert!(spawned.is_none());
        assert!(!dir.path().join("serve.json").exists());
    }

    #[test]
    fn shutdown_leaves_a_serve_json_written_by_a_different_pid_alone() {
        // A replacement server could in principle race a new serve.json in
        // between the kill and the read; matching by pid means that file
        // survives instead of being deleted out from under the new server.
        let dir = tempfile::tempdir().unwrap();
        let child = spawn_long_lived_child();
        let real_pid = child.id();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"port": 1, "token": "abc", "pid": {}}}"#, real_pid + 1),
        )
        .unwrap();
        let mut spawned = Some(child);
        shutdown_spawned_server(dir.path(), &mut spawned);
        assert!(dir.path().join("serve.json").exists());
    }

    #[test]
    fn shutdown_does_nothing_when_no_server_was_spawned() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("serve.json"),
            r#"{"port": 1, "token": "abc", "pid": 999999}"#,
        )
        .unwrap();
        let mut spawned: Option<Spawned> = None;
        shutdown_spawned_server(dir.path(), &mut spawned);
        assert!(dir.path().join("serve.json").exists());
    }
}

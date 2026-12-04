//! A minimal blocking HTTP/1.1 client over `std::net::TcpStream`, built by
//! hand rather than pulling in `reqwest`: the two dependencies it is
//! allowed are `ratatui` and `crossterm`, and the server this talks to
//! (`docs/omnix.md` 4.10) is loopback only, so the wire is small enough to
//! own outright.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

/// `~/.omnix/serve.json`, written by `omnix serve` on boot and deleted on
/// exit (`docs/omnix.md` 4.10).
#[derive(Debug, Clone, Deserialize)]
pub struct ServeInfo {
    pub port: u16,
    pub token: String,
    #[allow(dead_code)] // read for completeness; the client never signals the pid
    pub pid: u32,
}

/// A connection to `omnix serve`: the base address and the per boot token
/// every route but `/health` needs as `Authorization: Bearer <token>`.
#[derive(Clone)]
pub struct Client {
    addr: String,
    token: String,
}

impl Client {
    pub fn new(info: &ServeInfo) -> Self {
        Client {
            addr: format!("127.0.0.1:{}", info.port),
            token: info.token.clone(),
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<HttpResponse> {
        let mut stream = TcpStream::connect(&self.addr)
            .with_context(|| format!("connect to omnix serve at {}", self.addr))?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        write_request(&mut stream, method, path, &self.token, body, &[])?;
        read_response(stream)
    }

    pub fn health(&self) -> Result<bool> {
        let mut stream = match TcpStream::connect(&self.addr) {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        if write_request(&mut stream, "GET", "/health", "", None, &[]).is_err() {
            return Ok(false);
        }
        match read_response(stream) {
            Ok(resp) => Ok(resp.status == 200),
            Err(_) => Ok(false),
        }
    }

    pub fn create_session(&self, capability: &str, cwd: Option<&str>) -> Result<String> {
        let body = serde_json::json!({ "capability": capability, "cwd": cwd });
        let resp = self.request("POST", "/sessions", Some(&body))?;
        resp.expect_ok()?;
        let value: Value = serde_json::from_str(&resp.body)?;
        value["id"]
            .as_str()
            .map(str::to_string)
            .context("`/sessions` response had no `id`")
    }

    /// `POST /sessions/{id}/turns` with the turn's text, mode, pinned
    /// model and effort and `@` files: `Busy` on a 409 (a turn runs; the
    /// caller queues the message), else the server's own reason as the
    /// error.
    pub fn send_turn(&self, session_id: &str, turn: &Outgoing) -> Result<Sent> {
        let body = outgoing_body(turn);
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/turns"),
            Some(&body),
        )?;
        match resp.status {
            202 | 200 => Ok(Sent::Accepted),
            409 => Ok(Sent::Busy),
            status => {
                let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
                reason_or_status(&value, "send", status)?;
                Ok(Sent::Accepted)
            }
        }
    }

    /// `POST /sessions/{id}/steer`: `Busy` on its 409 (no turn runs any more),
    /// which the caller queues. `effort` raises the rest of the running turn.
    pub fn steer(&self, session_id: &str, text: &str, effort: Option<&str>) -> Result<Sent> {
        let body = steer_body(text, effort);
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/steer"),
            Some(&body),
        )?;
        match resp.status {
            202 | 200 => Ok(Sent::Accepted),
            409 => Ok(Sent::Busy),
            status => {
                let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
                reason_or_status(&value, "steer", status)?;
                Ok(Sent::Accepted)
            }
        }
    }

    /// `POST /sessions/{id}/shell`: logs a `!`
    /// line's command card.
    pub fn post_shell(
        &self,
        session_id: &str,
        command: &str,
        output: &str,
        exit_code: Option<i64>,
        interrupted: bool,
    ) -> Result<()> {
        let body = serde_json::json!({
            "command": command,
            "output": output,
            "exit_code": exit_code,
            "interrupted": interrupted,
        });
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/shell"),
            Some(&body),
        )?;
        if resp.status != 204 {
            let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
            reason_or_status(&value, "shell", resp.status)?;
        }
        Ok(())
    }

    /// `POST /sessions/{id}/terminals`: the new terminal's id and shell.
    pub fn open_terminal(&self, session_id: &str) -> Result<(String, String)> {
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/terminals"),
            Some(&serde_json::json!({})),
        )?;
        resp.expect_ok()?;
        let value: Value = serde_json::from_str(&resp.body)?;
        Ok((
            value["id"].as_str().context("no terminal id")?.to_string(),
            value["shell"].as_str().unwrap_or_default().to_string(),
        ))
    }

    /// `POST /terminals/{id}/input`, the bytes base64 wrapped.
    pub fn terminal_input(&self, terminal: &str, bytes: &[u8]) -> Result<()> {
        let body = serde_json::json!({ "data": crate::browser_sidecar::base64_encode(bytes) });
        self.request("POST", &format!("/terminals/{terminal}/input"), Some(&body))?
            .expect_ok()
    }

    /// `POST /terminals/{id}/resize`.
    pub fn terminal_resize(&self, terminal: &str, cols: u16, rows: u16) -> Result<()> {
        let body = serde_json::json!({ "cols": cols, "rows": rows });
        self.request(
            "POST",
            &format!("/terminals/{terminal}/resize"),
            Some(&body),
        )?
        .expect_ok()
    }

    /// `POST /terminals/{id}/close`, which kills its tree.
    pub fn terminal_close(&self, terminal: &str) -> Result<()> {
        self.request("POST", &format!("/terminals/{terminal}/close"), None)?
            .expect_ok()
    }

    /// `GET /terminals/{id}/events`: `output` frames (base64 bytes) until
    /// `closed`.
    pub fn terminal_events(&self, terminal: &str) -> Result<SseReader<TcpStream>> {
        self.open_stream(&format!("/terminals/{terminal}/events"), &[])
    }

    /// `GET /events`, the whole server's firehose: `session.list`, then
    /// `session.changed` and `session.deleted`.
    pub fn open_firehose(&self) -> Result<SseReader<TcpStream>> {
        // This client is a terminal `columns` wide, so the
        // server draws the mods' sites for it (`mod.*` frames).
        let columns = crossterm::terminal::size().map_or(80, |(c, _)| c);
        self.open_stream(&format!("/events?surface=terminal&columns={columns}"), &[])
    }

    /// `POST /sessions/{id}/command {name, args, surface,
    /// columns?}`, a mod's command from this terminal, its width when it
    /// could be read (the server reads none as 80), which the hooks get as
    /// `presentation`; its `text`, or the server's reason.
    pub fn mod_command(&self, session_id: &str, name: &str, args: &str) -> Result<String> {
        let mut body = serde_json::json!({"name": name, "args": args, "surface": "terminal"});
        if let Ok((columns, _)) = crossterm::terminal::size() {
            body["columns"] = serde_json::json!(columns);
        }
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/command"),
            Some(&body),
        )?;
        let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status != 200 {
            reason_or_status(&value, "command", resp.status)?;
        }
        Ok(value["text"].as_str().unwrap_or_default().to_string())
    }

    /// `POST /mods/{name}/ui/{kind}`, a press, an input or a
    /// select on a mod's drawing.
    pub fn mod_event(&self, name: &str, kind: &str, body: &Value) -> Result<()> {
        let resp = self.request("POST", &format!("/mods/{name}/ui/{kind}"), Some(body))?;
        if resp.status != 200 {
            let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
            reason_or_status(&value, kind, resp.status)?;
        }
        Ok(())
    }

    /// `POST /mods/clients/{id}/columns {columns}`, this
    /// terminal's new width, so the server draws the mods' sites at it.
    pub fn mod_columns(&self, client: u64, columns: u16) -> Result<()> {
        let body = serde_json::json!({"columns": columns});
        let resp = self.request(
            "POST",
            &format!("/mods/clients/{client}/columns"),
            Some(&body),
        )?;
        if resp.status != 200 {
            let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
            reason_or_status(&value, "columns", resp.status)?;
        }
        Ok(())
    }

    fn open_stream(&self, path: &str, headers: &[&str]) -> Result<SseReader<TcpStream>> {
        let mut stream = TcpStream::connect(&self.addr)
            .with_context(|| format!("connect to omnix serve at {}", self.addr))?;
        write_request(&mut stream, "GET", path, &self.token, None, headers)?;
        let mut reader = BufReader::new(stream);
        let status = read_status_and_skip_headers(&mut reader)?;
        if status == 404 {
            return Err(Gone(path.to_string()).into());
        }
        if status != 200 {
            bail!("GET {path}: status {status}");
        }
        Ok(SseReader::from_buffered(reader))
    }

    pub fn decide(
        &self,
        session_id: &str,
        turn: &str,
        tool_call_id: &str,
        allow: bool,
        remember: bool,
    ) -> Result<()> {
        let body = serde_json::json!({
            "turn": turn,
            "tool_call_id": tool_call_id,
            "allow": allow,
            "remember": remember,
        });
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/decisions"),
            Some(&body),
        )?;
        resp.expect_ok()
    }

    pub fn abort(&self, session_id: &str) -> Result<()> {
        let resp = self.request("POST", &format!("/sessions/{session_id}/abort"), None)?;
        resp.expect_ok()
    }

    /// `POST /sessions/{id}/fork`: the whole log, or with
    /// `at_item` the items up to it (`/fork <n>`); the fork's id, or the
    /// server's own reason as the error.
    pub fn fork(&self, session_id: &str, at_item: Option<u64>) -> Result<String> {
        let body = match at_item {
            Some(at) => serde_json::json!({ "at_item": at }),
            None => serde_json::json!({}),
        };
        let resp = self.request("POST", &format!("/sessions/{session_id}/fork"), Some(&body))?;
        let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status != 200 {
            reason_or_status(&value, "fork", resp.status)?;
        }
        value["id"]
            .as_str()
            .map(str::to_string)
            .context("the fork response had no `id`")
    }

    /// `POST /sessions/{id}/sandbox`: the session's new
    /// `sandbox`, `{mode, enforcement, reason}`.
    pub fn set_sandbox(&self, session_id: &str, mode: &str) -> Result<Value> {
        let body = serde_json::json!({"mode": mode});
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/sandbox"),
            Some(&body),
        )?;
        let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status != 200 {
            reason_or_status(&value, "sandbox", resp.status)?;
        }
        Ok(value["sandbox"].clone())
    }

    /// `POST /sessions/{id}/compact`: whether the server
    /// compacted, or its own reason (a 409 while a turn runs) as the error.
    pub fn compact(&self, session_id: &str) -> Result<bool> {
        let body = serde_json::json!({});
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/compact"),
            Some(&body),
        )?;
        let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status != 200 {
            reason_or_status(&value, "compact", resp.status)?;
        }
        Ok(value["compacted"].as_bool().unwrap_or(false))
    }

    /// `POST /sessions/{id}/turns/{turn}/undo` or `/redo`: the
    /// server's reason (a file changed since, a turn running) as the error;
    /// how many files it wrote back otherwise.
    pub fn undo(&self, session_id: &str, turn: &str, redo: bool) -> Result<usize> {
        let verb = if redo { "redo" } else { "undo" };
        let body = serde_json::json!({});
        let resp = self.request(
            "POST",
            &format!("/sessions/{session_id}/turns/{turn}/{verb}"),
            Some(&body),
        )?;
        let value: Value = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status != 200 {
            reason_or_status(&value, verb, resp.status)?;
        }
        Ok(value["files"].as_array().map_or(0, Vec::len))
    }

    /// `GET /sessions` (`docs/omnix.md` 4.10): every session's id,
    /// capability, model, cost and start time, oldest first, the shape
    /// `serve.rs` builds for its own summary route. `/sessions` (4.11) shows
    /// the ten most recent of these, since this is the lookup `/resume <id>`
    /// needs an id from.
    pub fn list_sessions(&self) -> Result<Vec<Value>> {
        let resp = self.request("GET", "/sessions", None)?;
        resp.expect_ok()?;
        serde_json::from_str(&resp.body).context("`/sessions` response was not a JSON array")
    }

    /// `GET /mcp` and `POST /mcp/{name}/reconnect` or `approve`: the status and
    /// the JSON body, which names the error on a refusal.
    pub fn mcp(&self, method: &str, path: &str) -> Result<(u16, Value)> {
        let resp = self.request(method, path, None)?;
        let body = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
        Ok((resp.status, body))
    }

    /// Any route with an optional JSON body (`goals::run`): the status and the
    /// JSON answer, which names the error on a refusal.
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let resp = self.request(method, path, body)?;
        let value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
        Ok((resp.status, value))
    }

    /// `GET /routes` (`docs/omnix.md` 4.10): every route with its
    /// candidates and its providers' `models`.
    pub fn routes(&self) -> Result<Vec<Value>> {
        let resp = self.request("GET", "/routes", None)?;
        resp.expect_ok()?;
        serde_json::from_str(&resp.body).context("`/routes` response was not a JSON array")
    }

    /// One page of `GET /sessions/{id}/log`: the items
    /// above `after`, each `{item, data, seq}`, and whether more remain.
    fn read_log_page(&self, session_id: &str, after: u64) -> Result<(Vec<Value>, bool)> {
        let resp = self.request(
            "GET",
            &format!("/sessions/{session_id}/log?after={after}&limit={LOG_PAGE}"),
            None,
        )?;
        if resp.status == 404 {
            bail!("no session `{session_id}`");
        }
        resp.expect_ok()?;
        let value: Value =
            serde_json::from_str(&resp.body).context("the paged log was not JSON")?;
        let items = value["items"].as_array().cloned().unwrap_or_default();
        Ok((items, value["more"].as_bool().unwrap_or(false)))
    }

    /// The log items above `after` and up to `upto` (all of them for
    /// `None`), read a page of `LOG_PAGE` at a time: a log of that many
    /// items or fewer is one request. `/resume <id>` primes the transcript
    /// from this, then follows the stream from the last `seq` it read, so
    /// a long log is never sent twice; a `stream.lagged` gap is read the
    /// same way.
    pub fn read_log(&self, session_id: &str, after: u64, upto: Option<u64>) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor = after;
        loop {
            let (items, more) = self.read_log_page(session_id, cursor)?;
            let before = cursor;
            for item in items {
                let seq = item["seq"].as_u64().unwrap_or(cursor + 1);
                if upto.is_some_and(|upto| seq > upto) {
                    return Ok(out);
                }
                cursor = seq;
                out.push(item);
            }
            if !more || cursor == before || upto.is_some_and(|upto| cursor >= upto) {
                return Ok(out);
            }
        }
    }

    /// Opens the event stream after `after` (sent as `Last-Event-ID`; none
    /// for 0, the whole log replayed, header first), then live. The
    /// returned reader is a plain `TcpStream` with no read timeout, since a
    /// live session can sit idle between deltas for as long as the user
    /// takes to type. A 404 is the `Gone` error, a deleted session.
    pub fn open_events(&self, session_id: &str, after: u64) -> Result<SseReader<TcpStream>> {
        let mut stream = TcpStream::connect(&self.addr)
            .with_context(|| format!("connect to omnix serve at {}", self.addr))?;
        let last = format!("Last-Event-ID: {after}");
        let headers: &[&str] = if after > 0 { &[&last] } else { &[] };
        write_request(
            &mut stream,
            "GET",
            &format!("/sessions/{session_id}/events"),
            &self.token,
            None,
            headers,
        )?;
        let mut reader = BufReader::new(stream);
        let status = read_status_and_skip_headers(&mut reader)?;
        if status == 404 {
            return Err(Gone(session_id.to_string()).into());
        }
        if status != 200 {
            bail!("GET /sessions/{session_id}/events: status {status}");
        }
        Ok(SseReader::from_buffered(reader))
    }
}

/// How many items one read of the paged log asks for: the route's own
/// default page, and so the length past which a resume takes more than one
/// request.
pub const LOG_PAGE: u64 = 500;

/// A session's stream answered 404: it was deleted, so a reconnect stops.
#[derive(Debug)]
pub struct Gone(pub String);

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no session `{}`", self.0)
    }
}

impl std::error::Error for Gone {}

/// The server's `{error}` sentence for a refused call, else its status.
fn reason_or_status(value: &Value, what: &str, status: u16) -> Result<()> {
    match value["error"].as_str() {
        Some(reason) => bail!("{reason}"),
        None => bail!("{what}: status {status}"),
    }
}

struct HttpResponse {
    status: u16,
    body: String,
}

impl HttpResponse {
    fn expect_ok(&self) -> Result<()> {
        if (200..300).contains(&self.status) {
            Ok(())
        } else {
            bail!("server returned status {}: {}", self.status, self.body)
        }
    }
}

fn write_request(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
    extra_headers: &[&str],
) -> Result<()> {
    let payload = body.map(serde_json::to_vec).transpose()?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if !token.is_empty() {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for header in extra_headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    if let Some(bytes) = &payload {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if let Some(bytes) = &payload {
        stream.write_all(bytes)?;
    }
    Ok(())
}

fn read_status_and_skip_headers<R: BufRead>(reader: &mut R) -> Result<u16> {
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = parse_status(&status_line)?;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    Ok(status)
}

fn parse_status(line: &str) -> Result<u16> {
    line.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .with_context(|| format!("malformed status line: {line:?}"))
}

fn read_response(stream: TcpStream) -> Result<HttpResponse> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = parse_status(&status_line)?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().ok();
        } else if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        }
    }

    let body = if chunked {
        read_chunked(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        let mut buf = String::new();
        reader.read_to_string(&mut buf).ok();
        buf
    };

    Ok(HttpResponse { status, body })
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line)?;
        let size = usize::from_str_radix(size_line.trim(), 16)
            .with_context(|| format!("malformed chunk size: {size_line:?}"))?;
        if size == 0 {
            break;
        }
        let mut buf = vec![0u8; size];
        reader.read_exact(&mut buf)?;
        out.extend_from_slice(&buf);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// One `event: <type>` / `data: <json>` pair off the wire (`docs/omnix.md` 4.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
    /// The frame's `id:` (a log item's `seq`), or a
    /// paged log item's `seq`; `None` for the header and `stream.lagged`.
    pub id: Option<u64>,
}

/// Turns one raw item off `GET /sessions/{id}` into the same `(event,
/// data)` shape `/events` sends over the wire, so `transcript::ServerEvent
/// ::parse` can read either one the same way: `/resume <id>`'s "render the
/// log items through the same event to line model the live stream uses"
/// (`docs/omnix.md` 4.11). Kept here, a small duplicate of `serve.rs`'s
/// private `split_log_item`, rather than shared across the binary boundary.
pub fn log_item_to_event(item: &Value) -> SseEvent {
    match item.get("item").and_then(Value::as_str) {
        Some(kind) => SseEvent {
            event: kind.to_string(),
            data: item.get("data").cloned().unwrap_or(Value::Null).to_string(),
            id: item.get("seq").and_then(Value::as_u64),
        },
        None => SseEvent {
            event: "header".to_string(),
            data: item.to_string(),
            id: None,
        },
    }
}

/// Parses a server sent events stream line by line, blocking for more bytes
/// exactly when the underlying reader would: this is what lets one reader
/// serve both the replayed log and the events that follow it live, with no
/// distinction at the parsing layer between the two.
pub struct SseReader<R> {
    reader: BufReader<R>,
}

impl<R: Read> SseReader<R> {
    #[cfg(test)]
    fn new(inner: R) -> Self {
        SseReader {
            reader: BufReader::new(inner),
        }
    }

    pub fn from_buffered(reader: BufReader<R>) -> Self {
        SseReader { reader }
    }

    /// The next event, or `None` once the stream closes with no event in
    /// progress. A partial event at end of stream (a dropped connection
    /// mid frame) is also `None`, never a half built event.
    pub fn next_event(&mut self) -> Result<Option<SseEvent>> {
        let mut event_name = String::new();
        let mut data_lines: Vec<String> = Vec::new();
        let mut id: Option<u64> = None;
        let mut saw_any_field = false;
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                return Ok(None);
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if saw_any_field {
                    return Ok(Some(SseEvent {
                        event: if event_name.is_empty() {
                            "message".to_string()
                        } else {
                            event_name
                        },
                        data: data_lines.join("\n"),
                        id,
                    }));
                }
                // A blank line before any field is just stream padding.
                continue;
            }
            saw_any_field = true;
            if let Some(v) = line.strip_prefix("event:") {
                event_name = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data_lines.push(v.trim_start().to_string());
            } else if let Some(v) = line.strip_prefix("id:") {
                id = v.trim().parse().ok();
            }
            // Any other field (`retry:`, a comment starting `:`) is read
            // past; this client needs neither.
        }
    }
}

/// Reads `~/.omnix/serve.json`, `None` when the file is absent.
pub fn read_serve_info(home: &Path) -> Result<Option<ServeInfo>> {
    let path = home.join("serve.json");
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(Some(serde_json::from_str(&text)?))
}

/// Reads `serve.json` and checks `/health`; if either fails, spawns
/// `omnix serve` as a child of the current executable and waits up to five
/// seconds for a fresh `serve.json` to appear and answer health (4.11).
pub fn ensure_server(home: &Path) -> Result<(ServeInfo, Client)> {
    if let Some(info) = read_serve_info(home)?
        && Client::new(&info).health().unwrap_or(false)
    {
        let client = Client::new(&info);
        return Ok((info, client));
    }

    let exe = std::env::current_exe().context("resolve the current executable")?;
    omnix::process::command(exe)
        .arg("serve")
        .spawn()
        .context("spawn `omnix serve`")?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(info)) = read_serve_info(home) {
            let client = Client::new(&info);
            if client.health().unwrap_or(false) {
                return Ok((info, client));
            }
        }
        if Instant::now() >= deadline {
            bail!("`omnix serve` did not become healthy within five seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `POST /sessions/{id}/turns`' body: the text, and `mode` only when
/// `/mode` picked one, so the session's own mode
/// holds otherwise.
pub fn turn_body(text: &str, mode: Option<&str>) -> serde_json::Value {
    match mode {
        Some(mode) => serde_json::json!({ "text": text, "mode": mode }),
        None => serde_json::json!({ "text": text }),
    }
}

/// One turn as the client sends it: its text,
/// `/mode`'s pick, `/model` and `/effort`'s pins, and the `@` files.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outgoing {
    pub text: String,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
    /// `/preset`'s pick, which the server resolves.
    pub preset: Option<String>,
    pub attachments: Vec<crate::tui::files::Attachment>,
    /// The `@` files checked and still to be read: the send reads them
    /// into `attachments` off the screen's thread.
    pub files: Vec<crate::tui::files::Pending>,
}

impl Outgoing {
    /// A turn of `text` alone, under `mode`.
    #[cfg(test)]
    pub fn plain(text: &str, mode: Option<&str>) -> Outgoing {
        Outgoing {
            text: text.to_string(),
            mode: mode.map(str::to_string),
            ..Outgoing::default()
        }
    }
}

/// `POST /sessions/{id}/steer`'s body: the text,
/// and `effort` only when a steer raises the running turn.
pub fn steer_body(text: &str, effort: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::json!({ "text": text });
    if let Some(effort) = effort {
        body["effort"] = effort.into();
    }
    body
}

/// `outgoing`'s body: `turn_body`'s, then each pin and the attachments
/// only when set, so the session's own choices hold otherwise.
pub fn outgoing_body(turn: &Outgoing) -> serde_json::Value {
    let mut body = turn_body(&turn.text, turn.mode.as_deref());
    for (key, value) in [
        ("model", &turn.model),
        ("provider", &turn.provider),
        ("effort", &turn.effort),
        ("preset", &turn.preset),
    ] {
        if let Some(value) = value {
            body[key] = serde_json::json!(value);
        }
    }
    if !turn.attachments.is_empty() {
        body["attachments"] = serde_json::json!(
            turn.attachments
                .iter()
                .map(|a| serde_json::json!({"name": a.name, "mime": a.mime, "data": a.data}))
                .collect::<Vec<_>>()
        );
    }
    body
}

/// Whether the server took a turn or a steer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Accepted,
    /// A 409: queued instead.
    Busy,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn a_canned_stream_replays_as_the_same_events_it_was_written_with() {
        let canned = "event: route\ndata: {\"provider\":\"anthropic\"}\n\n\
                       event: text.delta\ndata: {\"text\":\"hi\"}\n\n";
        let mut reader = SseReader::new(Cursor::new(canned.as_bytes()));
        let first = reader.next_event().unwrap().unwrap();
        assert_eq!(first.event, "route");
        assert_eq!(first.data, "{\"provider\":\"anthropic\"}");
        let second = reader.next_event().unwrap().unwrap();
        assert_eq!(second.event, "text.delta");
        assert_eq!(second.data, "{\"text\":\"hi\"}");
        assert!(reader.next_event().unwrap().is_none());
    }

    #[test]
    fn a_multi_line_data_field_joins_with_newlines() {
        let canned = "event: tool.result\ndata: line one\ndata: line two\n\n";
        let mut reader = SseReader::new(Cursor::new(canned.as_bytes()));
        let event = reader.next_event().unwrap().unwrap();
        assert_eq!(event.data, "line one\nline two");
    }

    #[test]
    fn an_event_with_no_type_field_defaults_to_message() {
        let canned = "data: {}\n\n";
        let mut reader = SseReader::new(Cursor::new(canned.as_bytes()));
        let event = reader.next_event().unwrap().unwrap();
        assert_eq!(event.event, "message");
    }

    /// A live connection delivers the replayed log, then blocks, then
    /// delivers more as the session progresses; a channel backed reader
    /// stands in for that without a real socket.
    #[test]
    fn following_a_stream_reads_events_that_arrive_after_the_replay_is_read() {
        use std::sync::mpsc;

        struct ChannelReader {
            rx: mpsc::Receiver<Vec<u8>>,
            buf: Vec<u8>,
        }
        impl Read for ChannelReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if self.buf.is_empty() {
                    match self.rx.recv() {
                        Ok(chunk) => self.buf = chunk,
                        Err(_) => return Ok(0),
                    }
                }
                let n = out.len().min(self.buf.len());
                out[..n].copy_from_slice(&self.buf[..n]);
                self.buf.drain(..n);
                Ok(n)
            }
        }

        let (tx, rx) = mpsc::channel();
        tx.send(b"event: route\ndata: {}\n\n".to_vec()).unwrap();
        let mut reader = SseReader::new(ChannelReader {
            rx,
            buf: Vec::new(),
        });

        let replayed = reader.next_event().unwrap().unwrap();
        assert_eq!(replayed.event, "route");

        tx.send(b"event: turn.done\ndata: {\"stop\":\"end_turn\"}\n\n".to_vec())
            .unwrap();
        let live = reader.next_event().unwrap().unwrap();
        assert_eq!(live.event, "turn.done");
        assert_eq!(live.data, "{\"stop\":\"end_turn\"}");

        drop(tx);
        assert!(reader.next_event().unwrap().is_none());
    }

    #[test]
    fn parsing_a_status_line_reads_the_numeric_code() {
        assert_eq!(parse_status("HTTP/1.1 200 OK\r\n").unwrap(), 200);
        assert_eq!(parse_status("HTTP/1.1 404 Not Found\r\n").unwrap(), 404);
    }

    #[test]
    fn a_log_item_with_no_item_field_becomes_a_header_event() {
        let event = log_item_to_event(&serde_json::json!({"v": 1, "id": "r1"}));
        assert_eq!(event.event, "header");
        assert_eq!(event.data, r#"{"id":"r1","v":1}"#);
    }

    #[test]
    fn a_log_item_with_an_item_field_becomes_that_event_with_its_data() {
        let event = log_item_to_event(&serde_json::json!({
            "item": "route",
            "data": {"provider": "anthropic", "model": "claude-sonnet-5"},
        }));
        assert_eq!(event.event, "route");
        assert_eq!(
            event.data,
            r#"{"model":"claude-sonnet-5","provider":"anthropic"}"#
        );
    }
}

//! A streamable HTTP MCP server (the MCP spec's
//! 2025-06-18 transport): one `POST` per message to the server's url with
//! `Accept: application/json, text/event-stream`, the answer read from a
//! JSON body or from the server sent events of the reply; the
//! `Mcp-Session-Id` the server gave at `initialize` sent back on every later
//! request, the negotiated `MCP-Protocol-Version` too, and a `DELETE` with
//! the session id on close. Blocking, on the library's own `reqwest`
//! client; each request runs on a thread of its own so a Stop or the
//! timeout returns at once, and an event stream the request still reads
//! stops at its next line. Redirects are not followed (one would carry the
//! headers to another host and turn the `POST` into a `GET`), and a JSON
//! body or one event past [`super::LINE_CAP`] ends the request. A 401 or 403
//! is `Error::NeedsAuth` (OAuth is not built); a 404 on a live session ends
//! the connection, as the MCP specification says a server ends one. The server's own
//! `GET` stream for messages outside a request is not opened: a server's
//! notification reaches Omnix only inside a reply.
//!
//! A request carrying the 2026-07-28 `_meta` is sent
//! as that revision's streamable HTTP page says: no session id kept or
//! sent, `MCP-Protocol-Version` equal to the body's version, `Mcp-Method`
//! its method and `Mcp-Name` the `params.name` (or `params.uri`) of
//! `tools/call`, `prompts/get` and `resources/read`, Base64 sentinel
//! encoded when it is not plain ASCII; a 4xx carrying a JSON-RPC error is
//! that error, so the client reads its code. No `subscriptions/listen`
//! stream is opened: a blocking response cannot be aborted, so a stream
//! could not end with its connection.

use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use serde_json::Value;

use super::stdio::{LineError, read_bounded_line};
use super::{Error, OnMessage, Transport, hold, wait_answer};

/// A streamable HTTP server ([`Transport`]).
pub struct Http {
    inner: Arc<Inner>,
}

struct Inner {
    url: String,
    headers: BTreeMap<String, String>,
    client: reqwest::blocking::Client,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    on_message: OnMessage,
    dead: Mutex<Option<String>>,
}

impl Http {
    /// A connection to `url` sending `headers` on every request; nothing is
    /// sent until the first request.
    pub fn new(
        url: &str,
        headers: &BTreeMap<String, String>,
        on_message: OnMessage,
    ) -> Result<Http, Error> {
        let client = reqwest::blocking::Client::builder()
            .timeout(None)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Transport(format!("could not build an http client: {e}")))?;
        Ok(Http {
            inner: Arc::new(Inner {
                url: url.to_string(),
                headers: headers.clone(),
                client,
                session: Mutex::new(None),
                protocol: Mutex::new(None),
                on_message,
                dead: Mutex::new(None),
            }),
        })
    }
}

impl Inner {
    fn post(
        &self,
        msg: &Value,
        timeout: std::time::Duration,
    ) -> reqwest::Result<reqwest::blocking::Response> {
        self.request(msg, timeout).send()
    }

    /// The `POST` of `msg`, built and not yet sent.
    fn request(
        &self,
        msg: &Value,
        timeout: std::time::Duration,
    ) -> reqwest::blocking::RequestBuilder {
        let mut req = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(version) = stateless(msg) {
            let method = msg["method"].as_str().unwrap_or_default();
            req = req
                .header("MCP-Protocol-Version", version)
                .header("Mcp-Method", method);
            let name = match method {
                "tools/call" | "prompts/get" => msg["params"]["name"].as_str(),
                "resources/read" => msg["params"]["uri"].as_str(),
                _ => None,
            };
            if let Some(name) = name {
                req = req.header("Mcp-Name", header_value(name));
            }
            return req.body(msg.to_string());
        }
        if let Some(id) = hold(&self.session).clone() {
            req = req.header("Mcp-Session-Id", id);
        }
        if let Some(version) = hold(&self.protocol).clone() {
            req = req.header("MCP-Protocol-Version", version);
        }
        req.body(msg.to_string())
    }

    /// One request's round trip on a thread of its own: its answer, after
    /// handing every other message of an event stream to `on_message`. It
    /// holds the connection only weakly, and only while its caller still
    /// waits (`stopped` unset): a cancelled or timed out call's reader,
    /// parked in a read a blocking response cannot abort, keeps nothing
    /// alive and hands on nothing, and ends when that read returns, at the
    /// latest at `timeout`.
    fn exchange(
        weak: &Weak<Inner>,
        id: u64,
        msg: &Value,
        timeout: std::time::Duration,
        stopped: &AtomicBool,
    ) -> Result<Value, Error> {
        let live = || weak.upgrade().filter(|_| !stopped.load(Ordering::Relaxed));
        let request = live().ok_or(Error::Cancelled)?.request(msg, timeout);
        let resp = request
            .send()
            .map_err(|e| Error::Unreachable(format!("the request failed: {e}")))?;
        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            let why = resp
                .headers()
                .get("WWW-Authenticate")
                .and_then(|v| v.to_str().ok())
                .map(|v| format!(" ({v})"))
                .unwrap_or_default();
            return Err(Error::NeedsAuth(format!(
                "the server answered {}{why}",
                status.as_u16()
            )));
        }
        if status.as_u16() == 404
            && let Some(inner) = live()
            && hold(&inner.session).is_some()
        {
            let why = "the server ended the session (404)".to_string();
            hold(&inner.dead).get_or_insert(why.clone());
            return Err(Error::Closed(why));
        }
        let stateless = stateless(msg).is_some();
        if !status.is_success() {
            // A 2026-07-28 server says why in a JSON-RPC error; its code
            // tells a modern server from an old one.
            if stateless
                && status.is_client_error()
                && let Ok(body) = read_json(resp)
                && body.get("error").is_some()
            {
                return Ok(body);
            }
            return Err(Error::Transport(format!(
                "the server answered {}",
                status.as_u16()
            )));
        }
        // A stateless server mints no session; one that does is ignored.
        if !stateless
            && let Some(session) = resp
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|v| v.to_str().ok())
            && let Some(inner) = live()
        {
            *hold(&inner.session) = Some(session.to_string());
        }
        let event_stream = resp
            .headers()
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        if !event_stream {
            let body = read_json(resp)?;
            return live()
                .ok_or(Error::Cancelled)?
                .pick(id, body)
                .ok_or_else(|| Error::Transport("the reply did not answer the request".into()));
        }
        let mut answer = None;
        events(resp, &|| live().is_none(), &mut |value| match live() {
            Some(inner) => {
                answer = inner.pick(id, value);
                answer.is_none()
            }
            None => false,
        })?;
        answer.ok_or_else(|| Error::Closed("the event stream ended before the answer".into()))
    }

    /// The answer to `id` in `body` (one message or a batch); every other
    /// message goes to `on_message`, and a request of the server's gets its
    /// answer posted back.
    fn pick(&self, id: u64, body: Value) -> Option<Value> {
        let messages = match body {
            Value::Array(items) => items,
            one => vec![one],
        };
        let mut answer = None;
        for msg in messages {
            if super::answer_id(&msg) == Some(id) {
                answer = Some(msg);
            } else if let Some(reply) = (self.on_message)(&msg) {
                let _ = self.post(&reply, std::time::Duration::from_secs(30));
            }
        }
        answer
    }
}

/// Reads an event stream, handing each event's JSON to `each` until it
/// returns false or the stream ends; `stopped` is read before each line.
fn events(
    resp: reqwest::blocking::Response,
    stopped: &dyn Fn() -> bool,
    each: &mut dyn FnMut(Value) -> bool,
) -> Result<(), Error> {
    let mut data = String::new();
    let mut reader = BufReader::new(resp);
    loop {
        if stopped() {
            return Err(Error::Cancelled);
        }
        let line = match read_bounded_line(&mut reader, super::LINE_CAP) {
            Ok(Some(line)) => String::from_utf8_lossy(&line).into_owned(),
            Ok(None) => break,
            Err(LineError::TooLong) => {
                return Err(Error::Transport("an event passed the 8 MiB cap".into()));
            }
            Err(LineError::Io(e)) => {
                return Err(Error::Transport(format!("the event stream broke: {e}")));
            }
        };
        if let Some(rest) = line.strip_prefix("data:") {
            if data.len() + rest.len() > super::LINE_CAP {
                return Err(Error::Transport("an event passed the 8 MiB cap".into()));
            }
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        } else if line.is_empty() && !data.is_empty() {
            let event = std::mem::take(&mut data);
            if let Ok(value) = serde_json::from_str::<Value>(&event)
                && !each(value)
            {
                return Ok(());
            }
        }
    }
    if let Ok(value) = serde_json::from_str::<Value>(&data) {
        each(value);
    }
    Ok(())
}

/// The version of a request carrying the 2026-07-28 `_meta`.
fn stateless(msg: &Value) -> Option<&str> {
    msg["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str()
}

/// A JSON body, at most [`super::LINE_CAP`] bytes.
fn read_json(resp: reqwest::blocking::Response) -> Result<Value, Error> {
    let mut bytes = Vec::new();
    resp.take(super::LINE_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::Transport(format!("the reply broke: {e}")))?;
    if bytes.len() > super::LINE_CAP {
        return Err(Error::Transport("the reply passed the 8 MiB cap".into()));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Transport(format!("the reply is not JSON: {e}")))
}

/// A header value as the 2026-07-28 streamable HTTP page's Value Encoding
/// says: as is when it is visible ASCII, spaces or tabs, with no space at
/// either end and not itself shaped like the sentinel; else
/// `=?base64?<the UTF-8 bytes in Base64>?=`.
fn header_value(value: &str) -> String {
    let plain = value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        return value.to_string();
    }
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("=?base64?");
    for chunk in value.as_bytes().chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(DIGITS[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out.push_str("?=");
    out
}

impl Transport for Http {
    fn request(
        &self,
        id: u64,
        msg: &Value,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Value, Error> {
        if let Some(why) = hold(&self.inner.dead).clone() {
            return Err(Error::Closed(why));
        }
        let (tx, rx) = channel();
        let weak = Arc::downgrade(&self.inner);
        let msg = msg.clone();
        let timeout = deadline.saturating_duration_since(Instant::now());
        let is_initialize = msg["method"] == "initialize";
        // Set once this request gave up, so an event stream it still reads
        // stops at its next line rather than running to the timeout.
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        std::thread::spawn(move || {
            let answer = Inner::exchange(&weak, id, &msg, timeout, &flag);
            if is_initialize
                && let Ok(a) = &answer
                && let Some(inner) = weak.upgrade()
            {
                *hold(&inner.protocol) =
                    a["result"]["protocolVersion"].as_str().map(str::to_string);
            }
            let _ = tx.send(answer);
        });
        let answer = wait_answer(&rx, deadline, cancel, || "the request thread ended".into())
            .and_then(|a| a);
        if answer.is_err() {
            stopped.store(true, Ordering::Relaxed);
        }
        answer
    }

    fn notify(&self, msg: &Value) -> Result<(), Error> {
        self.inner
            .post(msg, std::time::Duration::from_secs(30))
            .map(|_| ())
            .map_err(|e| Error::Transport(e.to_string()))
    }

    fn http(&self) -> bool {
        true
    }

    fn notify_detached(&self, msg: Value) {
        // A closed connection sends nothing more.
        if hold(&self.inner.dead).is_some() {
            return;
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let _ = inner.post(&msg, std::time::Duration::from_secs(1));
        });
    }

    fn closed(&self) -> Option<String> {
        hold(&self.inner.dead).clone()
    }

    fn close(&self) {
        let mut dead = hold(&self.inner.dead);
        if dead.is_some() {
            return;
        }
        *dead = Some("closed".into());
        drop(dead);
        if let Some(session) = hold(&self.inner.session).take() {
            let mut req = self
                .inner
                .client
                .delete(&self.inner.url)
                .timeout(std::time::Duration::from_secs(1))
                .header("Mcp-Session-Id", session);
            if let Some(version) = hold(&self.inner.protocol).clone() {
                req = req.header("MCP-Protocol-Version", version);
            }
            for (k, v) in &self.inner.headers {
                req = req.header(k.as_str(), v.as_str());
            }
            // Fire and forget, a second at most: a close (a pool's, the
            // server's shutdown) never waits on a remote host.
            std::thread::spawn(move || {
                let _ = req.send();
            });
        }
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Duration;

    /// A server for one request: it answers with an event stream's head at
    /// once (`head`) or not at all, then on `go` writes `rest`, and reports
    /// how long after its accept the client closed the connection.
    fn one_request(head: bool, rest: String) -> (String, Sender<()>, Receiver<Duration>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (go, wait) = channel::<()>();
        let (closed, seen) = channel::<Duration>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let accepted = Instant::now();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            std::io::Read::read_exact(&mut reader, &mut body).unwrap();
            if head {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n"
                );
                let _ = stream.flush();
                let _ = wait.recv();
                let _ = write!(stream, "{rest}");
                let _ = stream.flush();
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut sink = Vec::new();
            let _ = std::io::Read::read_to_end(&mut reader, &mut sink);
            let _ = closed.send(accepted.elapsed());
        });
        (url, go, seen)
    }

    fn call(id: u64) -> Value {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "slow", "arguments": {}, "_meta": super::super::stateless_meta()}})
    }

    /// A stateless call stopped mid read returns at
    /// once; its reader holds no strong reference to the connection, hands
    /// on no late notice or result, and ends at the next thing it reads.
    #[test]
    fn a_cancelled_calls_reader_holds_nothing_and_delivers_nothing() {
        let late = format!(
            "data: {}\n\ndata: {}\n\n",
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"content": []}}),
        );
        let (url, go, closed) = one_request(true, late);
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let on_message: OnMessage = Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            None
        });
        let http = Http::new(&url, &BTreeMap::new(), on_message.clone()).unwrap();
        let stop = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        let answer = http.request(
            1,
            &call(1),
            Instant::now() + Duration::from_secs(30),
            &|| Instant::now() >= stop,
        );
        assert_eq!(answer, Err(Error::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(http);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            Arc::strong_count(&on_message),
            1,
            "the cancelled call's reader still holds the connection"
        );
        go.send(()).unwrap();
        closed.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "a late notice was handed on"
        );
    }

    /// A cancelled call's reader that is never sent
    /// another byte ends at the call's own limit, so parked readers are at
    /// most the cancelled calls still inside their limits.
    #[test]
    fn a_cancelled_calls_reader_ends_at_the_calls_limit() {
        let (url, _go, closed) = one_request(false, String::new());
        let http = Http::new(&url, &BTreeMap::new(), Arc::new(|_| None)).unwrap();
        let stop = Instant::now() + Duration::from_millis(100);
        let answer = http.request(
            1,
            &call(1),
            Instant::now() + Duration::from_millis(1500),
            &|| Instant::now() >= stop,
        );
        assert_eq!(answer, Err(Error::Cancelled));
        let after = closed.recv_timeout(Duration::from_secs(6)).unwrap();
        assert!(after < Duration::from_secs(3), "{after:?}");
    }

    /// The streamable HTTP page's Value Encoding examples.
    #[test]
    fn a_header_value_is_kept_or_base64_sentinel_encoded_as_the_spec_shows() {
        assert_eq!(header_value("us-west1"), "us-west1");
        assert_eq!(
            header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(header_value("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(
            header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }
}

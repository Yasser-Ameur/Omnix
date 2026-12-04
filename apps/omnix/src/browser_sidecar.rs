//! The app's `omnix::tools::browser::BrowserBackend`: the pinned
//! Playwright MCP sidecar (`@playwright/mcp`) spawned under
//! `<home>/browser/sidecar`, one per `omnix serve` process (the module level
//! [`shared`] instance), started on the first browser tool call and left to
//! drop its child after `[browser].idle_minutes` (`config.rs`).
//!
//! A minimal JSON-RPC stdio client, the accessibility snapshot parser
//! (`Page::parse`) and the element lookup by ref (`element_at`) live here; the child is
//! killed on `Drop`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use omnix::tools::browser::{BrowserBackend, MAX_SCREENSHOT_SIDE, Screenshot, downscale_dims};

/// The `@playwright/mcp` version `setup browser` installs.
pub const SIDECAR_VERSION: &str = "0.0.81";
const SIDECAR: &str = "@playwright/mcp";

pub struct Paths {
    pub sidecar: PathBuf,
    pub out: PathBuf,
}

impl Paths {
    pub fn new(home: &Path) -> Paths {
        let root = home.join("browser");
        Paths {
            sidecar: root.join("sidecar"),
            out: root.join("out"),
        }
    }
}

/// `node` as configured, or the default fnm alias.
pub fn find_node(configured: &str) -> Result<String> {
    if configured.contains(['/', '\\']) || node_version(configured).is_ok() {
        return Ok(configured.to_string());
    }
    let mut candidates = Vec::new();
    if let Some(d) = dirs::data_dir() {
        candidates.push(d.join("fnm/aliases/default/node.exe"));
    }
    if let Some(h) = dirs::home_dir() {
        candidates.push(h.join(".local/share/fnm/aliases/default/bin/node"));
        candidates.push(h.join(".fnm/aliases/default/bin/node"));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.display().to_string())
        .context("no `node` on PATH and no fnm default; install Node LTS or pass a node path")
}

fn node_version(node: &str) -> Result<String> {
    let out = omnix::process::command(node).arg("--version").output()?;
    anyhow::ensure!(out.status.success(), "`{node} --version` failed");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Installs the pinned sidecar under `paths.sidecar` with the npm that ships
/// beside `node`, invoked through node itself so no `.cmd` shim is ever
/// spawned.
pub fn install(node: &str, paths: &Paths) -> Result<()> {
    let node_path = Path::new(node);
    let npm_cli = node_path
        .parent()
        .context("node path has no directory")?
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");
    anyhow::ensure!(
        npm_cli.is_file(),
        "npm not found beside node at {}",
        npm_cli.display()
    );
    std::fs::create_dir_all(&paths.sidecar)?;
    let status = omnix::process::command(node)
        .arg(&npm_cli)
        .args(["install", "--prefix"])
        .arg(&paths.sidecar)
        .args(["--no-audit", "--no-fund", "--loglevel", "error"])
        .arg(format!("{SIDECAR}@{SIDECAR_VERSION}"))
        .stdin(Stdio::null())
        .status()
        .context("run npm install")?;
    anyhow::ensure!(status.success(), "npm install exited {status}");
    Ok(())
}

/// The sidecar version actually installed under `paths.sidecar`, read from
/// its own `package.json`, or `None` when `setup browser` has not run yet.
pub fn installed_version(paths: &Paths) -> Option<String> {
    let text = std::fs::read_to_string(
        paths
            .sidecar
            .join("node_modules")
            .join("@playwright")
            .join("mcp")
            .join("package.json"),
    )
    .ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// A minimal Model Context Protocol client over stdio: newline delimited
/// JSON-RPC 2.0, the three requests this backend needs. A direct child kill
/// on `Drop` is enough for one sidecar this app itself spawned.
mod mcp {
    use super::{
        BufRead, BufReader, Child, ChildStdin, Duration, Instant, Mutex, Receiver,
        RecvTimeoutError, Result, Stdio, VecDeque, Write, channel,
    };
    use anyhow::Context;
    use serde_json::{Value, json};
    use std::sync::Arc;

    pub struct Client {
        child: Child,
        stdin: ChildStdin,
        rx: Receiver<Value>,
        stderr: Arc<Mutex<VecDeque<String>>>,
        next_id: u64,
        timeout: Duration,
    }

    impl Client {
        pub fn start(program: &str, args: &[String], timeout: Duration) -> Result<Client> {
            let mut cmd = omnix::process::command(program);
            cmd.args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().with_context(|| format!("spawn {program}"))?;
            let stdin = child.stdin.take().context("no stdin")?;
            let stdout = child.stdout.take().context("no stdout")?;
            let stderr_pipe = child.stderr.take().context("no stderr")?;
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(v) = serde_json::from_str::<Value>(&line)
                        && tx.send(v).is_err()
                    {
                        break;
                    }
                }
            });
            let stderr = Arc::new(Mutex::new(VecDeque::new()));
            let tail = stderr.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr_pipe).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(mut t) = tail.lock() {
                        if t.len() == 20 {
                            t.pop_front();
                        }
                        t.push_back(line);
                    }
                }
            });
            let mut client = Client {
                child,
                stdin,
                rx,
                stderr,
                next_id: 0,
                timeout,
            };
            client.request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "omnix", "version": env!("CARGO_PKG_VERSION")},
                }),
            )?;
            client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
            Ok(client)
        }

        pub fn alive(&mut self) -> bool {
            matches!(self.child.try_wait(), Ok(None))
        }

        /// Calls a tool and returns its whole result envelope (`content`, an
        /// array of `{type: "text"|"image", ...}` parts, and `isError`), so a
        /// caller after an image part (`browser_take_screenshot`) sees it,
        /// not just the joined text.
        pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
            let r = self.request("tools/call", json!({"name": name, "arguments": arguments}))?;
            if r["isError"].as_bool().unwrap_or(false) {
                let text = r["content"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                anyhow::bail!("{name}: {}", text.trim());
            }
            Ok(r)
        }

        fn send(&mut self, msg: &Value) -> Result<()> {
            let mut line = serde_json::to_string(msg)?;
            line.push('\n');
            self.stdin
                .write_all(line.as_bytes())
                .context("write to the sidecar")?;
            self.stdin.flush()?;
            Ok(())
        }

        fn request(&mut self, method: &str, params: Value) -> Result<Value> {
            self.next_id += 1;
            let id = self.next_id;
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
            let deadline = Instant::now() + self.timeout;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(msg) if msg["id"].as_u64() != Some(id) => continue,
                    Ok(msg) => {
                        if let Some(err) = msg.get("error") {
                            anyhow::bail!(
                                "{method}: {}",
                                err["message"].as_str().unwrap_or("error from the sidecar")
                            );
                        }
                        return Ok(msg["result"].clone());
                    }
                    Err(RecvTimeoutError::Timeout) => anyhow::bail!(
                        "{method}: the sidecar did not answer within {}s",
                        self.timeout.as_secs()
                    ),
                    Err(RecvTimeoutError::Disconnected) => {
                        anyhow::bail!("{method}: the sidecar exited: {}", self.stderr_tail())
                    }
                }
            }
        }

        fn stderr_tail(&self) -> String {
            self.stderr
                .lock()
                .map(|t| t.iter().cloned().collect::<Vec<_>>().join(" | "))
                .unwrap_or_default()
        }
    }

    impl Drop for Client {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The page as last read: `url`, `title` and the accessibility snapshot
/// Playwright MCP prints, kept so a
/// `ref` a later click, fill or submit names can be resolved to the role and
/// accessible name Playwright's own tools require alongside it.
#[derive(Debug, Clone, Default)]
struct Page {
    url: String,
    title: String,
    snapshot: String,
}

impl Page {
    fn parse(text: &str) -> Page {
        let mut url = String::new();
        let mut title = String::new();
        for line in text.lines() {
            if let Some(u) = line.trim().strip_prefix("- Page URL:") {
                url = u.trim().to_string();
            } else if let Some(t) = line.trim().strip_prefix("- Page Title:") {
                title = t.trim().to_string();
            }
        }
        let snapshot = text
            .split("```yaml")
            .nth(1)
            .and_then(|rest| rest.split("```").next())
            .map(|s| s.trim_matches(['\r', '\n']).to_string())
            .unwrap_or_default();
        Page {
            url,
            title,
            snapshot,
        }
    }
}

/// The role and accessible name of `[ref=<r>]` on `snapshot`: Playwright's own
/// `browser_click`/`browser_type` need that name alongside the element ref ("an
/// approval names what the human saw"), which our own `BrowserTools` never
/// collects since its own `click`/`fill`/`submit` ops take only a `ref`.
fn element_at(snapshot: &str, r: &str) -> Option<(String, String)> {
    let tag = format!("[ref={r}]");
    snapshot.lines().find_map(|line| {
        let body = line.trim_start().trim_start_matches("- ");
        let at = body.find(&tag)?;
        if head_end(body) < at {
            return None;
        }
        let role = body.split([' ', ':']).next().unwrap_or("").to_string();
        let name = body.split('"').nth(1).unwrap_or("").to_string();
        (role != "text").then_some((role, name))
    })
}

fn head_end(body: &str) -> usize {
    let mut quoted = false;
    for (i, c) in body.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => return i,
            _ => {}
        }
    }
    body.len()
}

/// A PNG's `width`/`height` straight from its `IHDR` chunk (bytes 16..24 of
/// a well formed file), so this app can decide whether a screenshot needs
/// resampling at all without a decode.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

/// Resamples `png` to `(width, height)`, re-encoded as PNG. The one place
/// this app decodes and re-encodes image bytes at all, so `image` is a
/// dependency of this binary only (`apps/omnix/Cargo.toml`), never of the
/// `omnix` library (`docs/omnix.md` 4.1: no workspace dependency there).
fn resample_png(png: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let img = image::load_from_memory(png).context("decode the sidecar's screenshot")?;
    let resized = img.resize(width, height, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    resized
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .context("re-encode the downscaled screenshot")?;
    Ok(out)
}

struct Session {
    client: mcp::Client,
    used: Instant,
    page: Option<Page>,
}

/// `omnix::tools::browser::BrowserBackend` over the sidecar this app spawns
/// itself: one live session reused across calls until it idles out or dies.
pub struct SidecarBackend {
    node: String,
    command: Option<String>,
    paths: Paths,
    headless: bool,
    call_timeout: Duration,
    idle: Duration,
    session: Mutex<Option<Session>>,
}

impl SidecarBackend {
    pub fn new(node: String, home: &Path, headless: bool, idle_minutes: u64) -> SidecarBackend {
        SidecarBackend {
            node,
            command: None,
            paths: Paths::new(home),
            headless,
            call_timeout: Duration::from_secs(60),
            idle: Duration::from_secs(idle_minutes.max(1) * 60),
            session: Mutex::new(None),
        }
    }

    /// A test/`--command` double stands in for the whole sidecar: the exact
    /// program and arguments to run instead of `node cli.js`.
    #[cfg(test)]
    fn with_command(command: &str, home: &Path) -> SidecarBackend {
        SidecarBackend {
            node: String::new(),
            command: Some(command.to_string()),
            paths: Paths::new(home),
            headless: true,
            call_timeout: Duration::from_secs(30),
            idle: Duration::from_secs(600),
            session: Mutex::new(None),
        }
    }

    fn command(&self) -> Result<(String, Vec<String>)> {
        if let Some(command) = &self.command {
            let mut parts = command.split_whitespace().map(str::to_string);
            let program = parts.next().context("empty sidecar command")?;
            return Ok((program, parts.collect()));
        }
        let cli = self
            .paths
            .sidecar
            .join("node_modules")
            .join("@playwright")
            .join("mcp")
            .join("cli.js");
        anyhow::ensure!(
            cli.is_file(),
            "the browser sidecar is not installed; run `omnix setup browser`"
        );
        let mut args = vec![cli.display().to_string(), "--isolated".into()];
        if self.headless {
            args.push("--headless".into());
        }
        args.extend(["--output-dir".into(), self.paths.out.display().to_string()]);
        Ok((self.node.clone(), args))
    }

    fn with_session<T>(&self, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("browser session poisoned"))?;
        if guard
            .as_mut()
            .is_some_and(|s| s.used.elapsed() > self.idle || !s.client.alive())
        {
            *guard = None;
        }
        if guard.is_none() {
            let (program, args) = self.command()?;
            std::fs::create_dir_all(&self.paths.out)?;
            *guard = Some(Session {
                client: mcp::Client::start(&program, &args, self.call_timeout)?,
                used: Instant::now(),
                page: None,
            });
        }
        let session = guard.as_mut().expect("just started or already live");
        session.used = Instant::now();
        let result = f(session);
        if result.is_err() && guard.as_mut().is_some_and(|s| !s.client.alive()) {
            *guard = None;
        }
        result
    }

    fn snapshot(session: &mut Session) -> Result<Page> {
        let r = session.client.call_tool("browser_snapshot", json!({}))?;
        let text = text_of(&r);
        let page = Page::parse(&text);
        session.page = Some(page.clone());
        Ok(page)
    }

    fn resolve(session: &Session, r: &str) -> Result<(String, String)> {
        let page = session
            .page
            .as_ref()
            .context("no page is open; navigate first")?;
        element_at(&page.snapshot, r)
            .with_context(|| format!("{r} is not on the current page; read it again"))
    }
}

fn text_of(result: &Value) -> String {
    result["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn page_json(page: &Page) -> Value {
    json!({"url": page.url, "title": page.title, "snapshot": page.snapshot})
}

impl BrowserBackend for SidecarBackend {
    fn identify(&self) -> Result<Value> {
        self.with_session(|s| {
            let page = SidecarBackend::snapshot(s)?;
            Ok(json!({"tabs": [{"url": page.url, "title": page.title}]}))
        })
    }

    fn navigate(&self, url: &str) -> Result<Value> {
        self.with_session(|s| {
            s.client
                .call_tool("browser_navigate", json!({"url": url}))?;
            let page = SidecarBackend::snapshot(s)?;
            Ok(page_json(&page))
        })
    }

    fn read(&self, mode: &str) -> Result<Value> {
        self.with_session(|s| {
            let page = SidecarBackend::snapshot(s)?;
            if mode == "tree" {
                Ok(page_json(&page))
            } else {
                // A rough plain text rendering: the accessible name of every
                // line, `[ref=..]` handles and role markers dropped, since
                // Playwright's own sidecar has no separate "text" mode.
                let text = page
                    .snapshot
                    .lines()
                    .filter_map(|l| l.split('"').nth(1))
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(json!({"url": page.url, "title": page.title, "text": text}))
            }
        })
    }

    fn find(&self, query: &str) -> Result<Value> {
        self.with_session(|s| {
            let page = SidecarBackend::snapshot(s)?;
            let needle = query.to_lowercase();
            let matches: Vec<&str> = page
                .snapshot
                .lines()
                .filter(|l| l.to_lowercase().contains(&needle))
                .collect();
            Ok(json!({"matches": matches}))
        })
    }

    fn click(&self, r: &str) -> Result<Value> {
        self.with_session(|s| {
            let (role, name) = SidecarBackend::resolve(s, r)?;
            s.client
                .call_tool("browser_click", json!({"element": name, "ref": r}))?;
            let _ = role;
            let page = SidecarBackend::snapshot(s)?;
            Ok(page_json(&page))
        })
    }

    fn fill(&self, fields: &Value) -> Result<Value> {
        let fields = fields
            .as_array()
            .context("`fields` must be an array of {ref, value}")?
            .clone();
        self.with_session(|s| {
            for field in &fields {
                let r = field["ref"].as_str().context("field has no `ref`")?;
                let (_role, name) = SidecarBackend::resolve(s, r)?;
                let value = match &field["value"] {
                    Value::String(v) => v.clone(),
                    v => v.to_string(),
                };
                s.client.call_tool(
                    "browser_type",
                    json!({"element": name, "ref": r, "text": value}),
                )?;
            }
            let page = SidecarBackend::snapshot(s)?;
            Ok(page_json(&page))
        })
    }

    fn submit(&self, r: &str) -> Result<Value> {
        self.click(r)
    }

    fn screenshot(&self, scale: Option<f64>) -> Result<Screenshot> {
        self.with_session(|s| {
            let r = s
                .client
                .call_tool("browser_take_screenshot", json!({"type": "png"}))?;
            let part = r["content"]
                .as_array()
                .and_then(|parts| parts.iter().find(|p| p["type"] == "image"))
                .context("the sidecar returned no image")?;
            let data = part["data"].as_str().context("no image data")?;
            let media_type = part["mimeType"].as_str().unwrap_or("image/png").to_string();
            let raw = base64_decode(data)?;
            let (w, h) = png_dimensions(&raw).unwrap_or((MAX_SCREENSHOT_SIDE, MAX_SCREENSHOT_SIDE));
            let (mut target_w, mut target_h) = downscale_dims(w, h, MAX_SCREENSHOT_SIDE);
            if let Some(scale) = scale {
                target_w = ((target_w as f64) * scale).round().max(1.0) as u32;
                target_h = ((target_h as f64) * scale).round().max(1.0) as u32;
            }
            let (bytes, out_w, out_h) = if (target_w, target_h) == (w, h) {
                (raw, w, h)
            } else {
                (resample_png(&raw, target_w, target_h)?, target_w, target_h)
            };
            Ok(Screenshot {
                media_type,
                data_base64: base64_encode(&bytes),
                width: out_w,
                height: out_h,
            })
        })
    }
}

/// Minimal base64 codec (standard alphabet, padded): the sidecar's own
/// screenshot data comes and goes as base64 and this app otherwise has no
/// dependency that already carries one exposed publicly for this shape.
pub(crate) fn base64_decode(s: &str) -> Result<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rev = [255u8; 256];
    for (i, c) in TABLE.iter().enumerate() {
        rev[*c as usize] = i as u8;
    }
    let clean: Vec<u8> = s.bytes().filter(|b| *b != b'\n' && *b != b'\r').collect();
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks(4) {
        let mut buf = [0u8; 4];
        let mut pad = 0;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                pad += 1;
                buf[i] = 0;
            } else {
                let v = rev[b as usize];
                anyhow::ensure!(v != 255, "invalid base64 byte {b}");
                buf[i] = v;
            }
        }
        let n = (buf[0] << 2) | (buf[1] >> 4);
        let m = (buf[1] << 4) | (buf[2] >> 2);
        let l = (buf[2] << 6) | buf[3];
        out.push(n);
        if pad < 2 {
            out.push(m);
        }
        if pad < 1 {
            out.push(l);
        }
    }
    Ok(out)
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// One `SidecarBackend` per `omnix serve` process (ADR-47's "one instance per
/// omnix serve"): a module level singleton rather than a field threaded through
/// `TurnContext`/`serve.rs`, so neither has to change. The sidecar it spawns is
/// dropped for real, on its own idle timeout, inside `with_session`; what stays
/// alive here is just the cheap Rust handle.
static SHARED: OnceLock<Arc<SidecarBackend>> = OnceLock::new();

/// The shared backend for this process, built once from `cfg` the first time
/// any session calls a browser tool.
pub fn shared(home: &Path, node: &str, headless: bool, idle_minutes: u64) -> Arc<SidecarBackend> {
    SHARED
        .get_or_init(|| {
            Arc::new(SidecarBackend::new(
                node.to_string(),
                home,
                headless,
                idle_minutes,
            ))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_dimensions_reads_the_ihdr_chunk() {
        // A minimal 2x1 PNG (signature + IHDR only, no data needed for this read).
        let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        bytes.extend([0, 0, 0, 13]); // IHDR length
        bytes.extend(b"IHDR");
        bytes.extend(2u32.to_be_bytes()); // width
        bytes.extend(1u32.to_be_bytes()); // height
        assert_eq!(png_dimensions(&bytes), Some((2, 1)));
    }

    #[test]
    fn png_dimensions_refuses_a_non_png() {
        assert_eq!(png_dimensions(b"not a png"), None);
    }

    #[test]
    fn base64_round_trips() {
        let data = b"the quick brown fox jumps over 13 lazy dogs!!";
        let encoded = base64_encode(data);
        assert_eq!(base64_decode(&encoded).unwrap(), data);
    }

    #[test]
    fn element_at_finds_the_role_and_name_for_a_ref() {
        let snapshot = "- button \"Submit order\" [ref=e44]";
        assert_eq!(
            element_at(snapshot, "e44"),
            Some(("button".to_string(), "Submit order".to_string()))
        );
        assert_eq!(element_at(snapshot, "e99"), None);
    }

    #[test]
    fn page_parse_reads_url_title_and_the_yaml_snapshot() {
        let text =
            "### Page\n- Page URL: https://ok.test\n- Page Title: Ok\n```yaml\n- text: hi\n```\n";
        let page = Page::parse(text);
        assert_eq!(page.url, "https://ok.test");
        assert_eq!(page.title, "Ok");
        assert_eq!(page.snapshot, "- text: hi");
    }

    /// A Playwright MCP double speaking its wire protocol: a fixed page
    /// with one button, and a fixed one pixel PNG for
    /// `browser_take_screenshot`.
    const FAKE: &str = r####"import sys, json

def reply(id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": id, "result": result}) + "\n")
    sys.stdout.flush()

def text(s):
    return {"content": [{"type": "text", "text": s}], "isError": False}

PAGE = "### Page\n- Page URL: https://ok.test/form\n- Page Title: Ok\n```yaml\n- button \"Submit order\" [ref=e44]\n```\n"
PNG_1X1 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    m = json.loads(line)
    method = m.get("method")
    id = m.get("id")
    if method == "initialize":
        reply(id, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/call":
        name = m["params"]["name"]
        if name == "browser_navigate":
            reply(id, text("navigated"))
        elif name == "browser_snapshot":
            reply(id, text(PAGE))
        elif name == "browser_click":
            reply(id, text("clicked"))
        elif name == "browser_type":
            reply(id, text("typed"))
        elif name == "browser_take_screenshot":
            reply(id, {"content": [{"type": "image", "data": PNG_1X1, "mimeType": "image/png"}], "isError": False})
        else:
            reply(id, {"content": [{"type": "text", "text": "unknown tool " + name}], "isError": True})
    else:
        reply(id, {})
"####;

    fn fake(dir: &Path) -> SidecarBackend {
        let script = dir.join("fake_mcp.py");
        std::fs::write(&script, FAKE).unwrap();
        SidecarBackend::with_command(&format!("python {}", script.display()), dir)
    }

    #[test]
    fn identify_navigate_click_fill_and_screenshot_through_the_fake_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let backend = fake(dir.path());

        let identified = backend.identify().unwrap();
        assert_eq!(identified["tabs"][0]["url"], "https://ok.test/form");

        let page = backend.navigate("https://ok.test/form").unwrap();
        assert_eq!(page["url"], "https://ok.test/form");
        assert_eq!(page["title"], "Ok");

        let clicked = backend.click("e44").unwrap();
        assert_eq!(clicked["url"], "https://ok.test/form");

        let err = backend.click("e99").unwrap_err();
        assert!(err.to_string().contains("not on the current page"), "{err}");

        let shot = backend.screenshot(None).unwrap();
        assert_eq!(shot.media_type, "image/png");
        assert_eq!(shot.width, 1);
        assert_eq!(shot.height, 1);
    }

    #[test]
    fn fill_resolves_each_ref_to_its_element_name_before_typing() {
        let dir = tempfile::tempdir().unwrap();
        let backend = fake(dir.path());
        backend.navigate("https://ok.test/form").unwrap();
        let err = backend
            .fill(&json!([{"ref": "e99", "value": "x"}]))
            .unwrap_err();
        assert!(err.to_string().contains("not on the current page"), "{err}");
    }
}

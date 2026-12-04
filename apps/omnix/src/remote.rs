//! Remote control (`docs/omnix.md` 4.10 "Remote" and
//! the threat model in 4.8): a phone drives the sessions of a running
//! `omnix serve` with no cloud in between.
//!
//! The listener is opt in and off by default: `omnix serve --remote [--bind
//! IP] [--remote-plain]`, `[server.remote]` in `config.toml`, or the
//! desktop's Settings > Remote switch (`POST /remote`, kept in
//! `<home>/remote/state.json`). It is a TLS terminating front in this same
//! process: `serve.rs`'s handlers are written against a `TcpStream`, so
//! the front reads each phone request itself, answers the public pairing
//! routes and the page, checks the phone token and its scope, and forwards
//! everything else to the loopback listener with the loopback token and
//! the phone's id in [`PHONE_HEADER`], where `serve.rs` checks the scope
//! again ([`Remote::principal`], [`refuse`]).
//!
//! - TLS from a self signed certificate made once with `rcgen` under
//!   `<home>/remote/` (`cert.pem`, `key.pem`); the QR carries its sha256.
//!   Plain HTTP is refused unless the bind address is a tunnel's
//!   ([`plain_allowed`]).
//! - Pairing: a 128 bit single use code that lives 2 minutes in memory
//!   (`POST /remote/pair/start`), posted by the phone with its name (`POST
//!   /pair`), confirmed on the desktop (`POST /remote/pair/{id}/confirm`),
//!   and the token handed once to the phone's waiting `GET /pair/{id}`.
//! - Phone tokens: 256 bits, only their sha256 stored, in
//!   `<home>/remote/devices.json` (`{devices: [{id, name, scope, sha256,
//!   created, last_seen}]}`); unused for 30 days, a token is refused and
//!   its phone dropped.
//! - Scopes `read`, `steer`, `approve` ([`need`] is the one table); routes
//!   that widen the sandbox, sign in or out, set up a provider, open a
//!   terminal, stop the server, change a plugin or pair a phone are the
//!   desktop's alone ([`Need::Loopback`]).
//! - Per address, 10 failures (a wrong code, an unknown pairing, a 401) in
//!   10 minutes lock it out for 10 minutes.
//! - Revoking a phone closes its open streams at once.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};

use crate::config::RemoteConfig;
use crate::serve::{ParsedRequest, SimpleResponse};

/// The header the front adds to a forwarded request, naming the phone.
/// Only a holder of the loopback token reaches the loopback listener, and
/// the header can only narrow what that token may do.
pub const PHONE_HEADER: &str = "x-omnix-phone";
/// How long a pairing code stays good once shown.
pub const CODE_LIFE: Duration = Duration::from_secs(120);
/// How long a posted code waits for the desktop's answer.
pub const PENDING_LIFE: Duration = Duration::from_secs(120);
/// How long one `GET /pair/{id}` waits before answering 408.
const POLL_WAIT: Duration = Duration::from_secs(25);
/// A phone token unused this long is refused and its phone dropped.
pub const IDLE_LIMIT_SECS: u64 = 30 * 24 * 3600;
/// Failures from one address that lock it out.
pub const FAILURE_LIMIT: usize = 10;
const FAILURE_WINDOW: Duration = Duration::from_secs(600);
const LOCKOUT: Duration = Duration::from_secs(600);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Long lived requests (a stream, a wait) all phones hold open at once, out
/// of the loopback listener's 256, so phones never take the desktop's; one
/// past it is a 503.
const PHONE_STREAMS: usize = 32;
/// Connections the front holds at once; one past it is dropped.
const MAX_OPEN: usize = 128;
/// `last_seen` is written back at most this often per phone.
const SEEN_GRAIN_SECS: u64 = 60;
const DIR: &str = "remote";
const DEVICES_FILE: &str = "devices.json";
const STATE_FILE: &str = "state.json";
const CERT_FILE: &str = "cert.pem";
const KEY_FILE: &str = "key.pem";

/// What a route asks of the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Read,
    Steer,
    Approve,
    /// The desktop on this machine only, whatever a phone's scope.
    Loopback,
}

/// The one scope table (`docs/omnix.md` 4.10 "Remote"): `read` every other
/// GET and the event streams; `steer` starting, steering, stopping,
/// renaming, forking, compacting, undoing and deleting sessions; `approve`
/// decisions and the trust store. A plugin's own POST routes are the
/// desktop's, since one can start a turn in any mode. What a body may ask
/// for is bounded too: [`refuse_mode`], [`refuse_new_session`].
/// Anything not named here is the desktop's, so a route added later is
/// closed to a phone until it is named.
pub fn need(method: &str, segments: &[&str]) -> Need {
    match (method, segments) {
        (
            _,
            ["remote", ..]
            | ["terminals", ..]
            | ["login", ..]
            | ["logout", ..]
            | ["setup", ..]
            | ["dictation", ..]
            // A mod's routes run its code or name its files.
            | ["mods", ..],
        ) => Need::Loopback,
        ("POST", ["shutdown"] | ["doctor", "probe"]) => Need::Loopback,
        (
            "POST",
            [
                "sessions",
                _,
                "sandbox" | "tool" | "permission" | "terminals" | "command",
            ],
        ) => Need::Loopback,
        (
            _,
            ["plugins", _, "enable" | "disable" | "settings" | "decide"]
            | ["plugins", _, "owns", ..],
        ) if method != "GET" => Need::Loopback,
        ("GET", _) => Need::Read,
        // A phone that may read a session may say how far
        // it read.
        ("POST", ["sessions", _, "read"]) => Need::Read,
        ("POST", ["sessions", _, "decisions"] | ["trust"]) => Need::Approve,
        // An apply writes the base branch with
        // no approval card, so it is an approval of its own.
        ("POST", ["sessions", _, "worktree", "apply"]) => Need::Approve,
        // Writing a slot is the desktop's or an approve
        // phone's, since a slot's text can be a slash command another
        // client then runs; reading one is any phone's.
        ("PUT" | "DELETE", ["slots", _]) => Need::Approve,
        ("POST", ["sessions"])
        | (
            "POST",
            [
                "sessions",
                _,
                "turns" | "steer" | "abort" | "rename" | "fork" | "compact" | "archive"
                | "unarchive" | "pin" | "unpin" | "continue",
            ],
        )
        | ("POST", ["sessions", _, "turns", _, "undo" | "redo"])
        | ("DELETE", ["sessions", _]) => Need::Steer,
        // A best of N, a goal and a loop start
        // or stop turns as a turn route does.
        ("POST", ["sessions", _, "best-of" | "goal" | "loops"])
        | ("DELETE", ["sessions", _, "goal"])
        | ("DELETE", ["sessions", _, "loops", _]) => Need::Steer,
        _ => Need::Loopback,
    }
}

/// A phone's scope; `read` is always held by a paired phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Scope {
    pub read: bool,
    pub steer: bool,
    pub approve: bool,
}

impl Scope {
    /// A new phone's default: read and steer, never approve unasked.
    pub const DEFAULT: Scope = Scope {
        read: true,
        steer: true,
        approve: false,
    };

    /// `["read", "steer", "approve"]` or any part of it; `read` is added
    /// when missing, an unknown name is an error.
    pub fn parse(names: &[String]) -> Result<Scope, String> {
        let mut scope = Scope {
            read: true,
            ..Scope::default()
        };
        for name in names {
            match name.as_str() {
                "read" => {}
                "steer" => scope.steer = true,
                "approve" => scope.approve = true,
                other => return Err(format!("unknown scope {other:?}: read, steer or approve")),
            }
        }
        Ok(scope)
    }

    pub fn names(&self) -> Vec<String> {
        [
            (self.read, "read"),
            (self.steer, "steer"),
            (self.approve, "approve"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| n.to_string())
        .collect()
    }
}

/// Who a request comes from: the loopback token's holder, or a phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Loopback,
    Phone { id: String, scope: Scope },
}

/// The 403 a phone gets for a route its scope does not cover; `None` lets
/// the request through. The front and `serve.rs` both ask it.
pub(crate) fn refuse(
    principal: &Principal,
    method: &str,
    segments: &[&str],
) -> Option<SimpleResponse> {
    let Principal::Phone { scope, .. } = principal else {
        return None;
    };
    let error = match need(method, segments) {
        Need::Loopback => {
            "this route is for the desktop on the server's own machine, never a phone"
        }
        Need::Read if !scope.read => "this phone is not paired, or its pairing was revoked",
        Need::Steer if !scope.steer => {
            "this phone may only read: its scope has no steer, which the desktop's Settings > Remote can add"
        }
        Need::Approve if !scope.approve => {
            "this phone may not answer approvals: its scope has no approve, which the desktop's Settings > Remote can add"
        }
        _ => return None,
    };
    Some(SimpleResponse::json(403, json!({"error": error})))
}

/// The modes a phone without `approve` may run a turn in, Ask (`default`,
/// or `ask`) or Plan, each of which parks every writer that no allow rule,
/// hook or earlier allow for the session covers on a card only an `approve`
/// phone or the desktop answers; a turn naming no mode runs as `default`
/// ([`phone_mode`]).
const STEER_MODES: [&str; 3] = ["default", "ask", "plan"];

/// The 403 sentence for a turn's `mode` a principal may not ask for, `None`
/// to let it through. A phone without `approve` may ask only for
/// [`STEER_MODES`]; any other mode (Accept edits, Don't ask, Auto, Bypass
/// permissions) would run writers no one approved. A phone with `approve`
/// may ask for any mode but Bypass permissions, which skips the always ask
/// list itself. The desktop asks for anything.
pub fn refuse_mode(principal: &Principal, mode: Option<&str>) -> Option<String> {
    let (Principal::Phone { scope, .. }, Some(mode)) = (principal, mode) else {
        return None;
    };
    if mode == "bypassPermissions" {
        return Some(
            "a phone may not run a turn under Bypass permissions; only the desktop may".into(),
        );
    }
    if !scope.approve && !STEER_MODES.contains(&mode) {
        return Some(format!(
            "this phone may run turns only in Ask or Plan mode: `{mode}` would run tools without an approval, and its scope has no approve"
        ));
    }
    None
}

/// The mode a turn runs under once a phone's missing `mode` is resolved
/// (`start_turn`, after [`refuse_mode`] let the request through). A phone
/// without `approve` that names none runs under `default`, never under the
/// settings' `defaultMode` (`acceptEdits`, `dontAsk` or
/// `bypassPermissions` there would run writers no one approved); a phone
/// with `approve` runs under the settings' default (`settings_default`,
/// read only when asked), except that `bypassPermissions` there resolves
/// to `default`. The desktop's request is kept as it came.
pub fn phone_mode(
    principal: &Principal,
    requested: Option<String>,
    settings_default: impl FnOnce() -> String,
) -> Option<String> {
    let Principal::Phone { scope, .. } = principal else {
        return requested;
    };
    if requested.is_some() {
        return requested;
    }
    if !scope.approve || settings_default() == "bypassPermissions" {
        return Some("default".into());
    }
    None
}

/// The 403 sentence for a phone's steer (`POST /sessions/{id}/steer`) into
/// a turn running in `mode` (its pinned mode, else the session's resolved
/// one): a phone without `approve` steers only a turn in Ask or Plan, since
/// its text would run under the turn's mode.
pub fn refuse_steer(principal: &Principal, mode: &str) -> Option<String> {
    let Principal::Phone { scope, .. } = principal else {
        return None;
    };
    (!scope.approve && !STEER_MODES.contains(&mode)).then(|| {
        format!(
            "this phone may steer only a turn running in Ask or Plan mode: this one runs in `{mode}`, and its scope has no approve"
        )
    })
}

/// The 403 sentence for `POST /sessions` from a phone: it may name no
/// `tools`, and its `cwd` is the server's own folder (none given) or the
/// folder of a session that already exists, so a phone never opens a
/// session somewhere new.
pub fn refuse_new_session(
    principal: &Principal,
    cwd: Option<&str>,
    names_tools: bool,
    server_cwd: &Path,
    rows: &[Value],
) -> Option<String> {
    if !matches!(principal, Principal::Phone { .. }) {
        return None;
    }
    if names_tools {
        return Some("a phone may not choose a session's tools".into());
    }
    let cwd = cwd?;
    let known = Path::new(cwd) == server_cwd || rows.iter().any(|r| r["cwd"].as_str() == Some(cwd));
    (!known).then(|| {
        "a phone may open a session only in a folder a session already uses, or the server's own".into()
    })
}

/// Whether plain HTTP may be served on `ip`: loopback (an `ssh -L`
/// tunnel's end), a Tailscale address (`100.64.0.0/10`,
/// `fd7a:115c:a1e0::/48`), or one of `tunnels`, the WireGuard addresses
/// the user named. Anything else would carry the phone token in clear.
pub fn plain_allowed(ip: IpAddr, tunnels: &[String]) -> bool {
    let tailscale = match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xC0) == 64
        }
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    };
    ip.is_loopback()
        || tailscale
        || tunnels
            .iter()
            .any(|t| t.trim().parse::<IpAddr>().ok() == Some(ip))
}

/// The refusal for plain HTTP on `ip`, the sentence `omnix serve` exits
/// with and `GET /remote` reports.
fn plain_refusal(ip: IpAddr) -> String {
    format!(
        "plain HTTP on {ip} is refused: it would carry the phone's token in clear. Use TLS (drop --remote-plain), \
         or bind a tunnel's address: 127.0.0.1 behind ssh -L, a Tailscale address, or a WireGuard address listed in \
         [server.remote] tunnels"
    )
}

/// This machine's LAN address, the one its default route leaves from (a
/// UDP socket "connected" to a documentation address sends nothing), or
/// loopback when there is none.
fn lan_address() -> IpAddr {
    std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| {
            s.connect(("192.0.2.1", 9))?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the OS random source is available");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The code's life: [`CODE_LIFE`], or shorter when the environment variable
/// `OMNIX_REMOTE_CODE_SECS` asks for less. It is the expired code test's
/// seam (`tests/remote.rs`) and can only shorten the life, never lengthen
/// it, so setting it never weakens a server.
fn code_life() -> Duration {
    std::env::var("OMNIX_REMOTE_CODE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(CODE_LIFE, |s| Duration::from_secs(s).min(CODE_LIFE))
}

/// A paired phone as `devices.json` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub scope: Vec<String>,
    pub sha256: String,
    pub created: u64,
    pub last_seen: u64,
}

impl Device {
    fn scope(&self) -> Scope {
        Scope::parse(&self.scope).unwrap_or_default()
    }

    /// What a client sees: never the hash.
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "scope": self.scope().names(),
            "created": self.created,
            "last_seen": self.last_seen,
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DevicesFile {
    devices: Vec<Device>,
}

#[derive(Debug, Clone)]
enum PairAnswer {
    Token(Value),
    Refused,
}

struct Pending {
    name: String,
    ip: IpAddr,
    at: Instant,
    posted: u64,
    answered: bool,
    answer: watch::Sender<Option<PairAnswer>>,
}

#[derive(Default)]
struct Failures {
    times: Vec<Instant>,
    locked_until: Option<Instant>,
}

struct Listening {
    bind: IpAddr,
    port: u16,
    plain: bool,
    fingerprint: Option<String>,
    stop: watch::Sender<bool>,
}

impl Listening {
    /// The address a phone types: the LAN address for an unspecified bind,
    /// an IPv6 one in brackets.
    fn base_url(&self) -> String {
        let host = if self.bind.is_unspecified() {
            lan_address()
        } else {
            self.bind
        };
        let host = match host {
            IpAddr::V6(v6) => format!("[{v6}]"),
            v4 => v4.to_string(),
        };
        let scheme = if self.plain { "http" } else { "https" };
        format!("{scheme}://{host}:{}/", self.port)
    }
}

#[derive(Default)]
struct Inner {
    devices: Vec<Device>,
    /// Why `devices.json` could not be read: no phone is let in and no
    /// listener starts until it is fixed, so a file never reads as empty
    /// and is then overwritten.
    load_error: Option<String>,
    /// One sender per paired phone; revoking sends `true`, closing every
    /// stream that phone holds open.
    gone: HashMap<String, watch::Sender<bool>>,
    code: Option<(String, Instant)>,
    pending: HashMap<String, Pending>,
    failures: HashMap<IpAddr, Failures>,
    listening: Option<Listening>,
    error: Option<String>,
    loopback: Option<(u16, Arc<String>)>,
    server_stop: Option<watch::Receiver<bool>>,
}

/// The remote listener's state, one per server (`ServeState::remote`).
pub struct Remote {
    home: PathBuf,
    cfg: RemoteConfig,
    inner: Mutex<Inner>,
    /// Whether a failed `devices.json` write was already said.
    warned: std::sync::atomic::AtomicBool,
    /// Long lived phone requests open at once ([`PHONE_STREAMS`]).
    streams: Arc<Semaphore>,
}

impl Remote {
    /// Reads `<home>/remote/devices.json` (missing reads as no phone).
    pub fn new(home: &Path, cfg: RemoteConfig) -> Remote {
        let mut inner = Inner::default();
        match load_devices(home) {
            Ok(devices) => {
                for d in &devices {
                    inner.gone.insert(d.id.clone(), watch::Sender::new(false));
                }
                inner.devices = devices;
            }
            Err(e) => inner.load_error = Some(e),
        }
        Remote {
            home: home.to_path_buf(),
            cfg,
            inner: Mutex::new(inner),
            warned: std::sync::atomic::AtomicBool::new(false),
            streams: Arc::new(Semaphore::new(PHONE_STREAMS)),
        }
    }

    fn dir(&self) -> PathBuf {
        self.home.join(DIR)
    }

    /// Wires the loopback listener the front forwards to, then starts the
    /// remote one when `[server.remote] enabled` (or `--remote`) asks,
    /// failing the server's start if it cannot, or when the desktop's switch
    /// left it on, saying why it could not on stderr and in `GET /remote`.
    pub async fn boot(
        self: &Arc<Self>,
        loopback_port: u16,
        token: Arc<String>,
        server_stop: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.loopback = Some((loopback_port, token));
            inner.server_stop = Some(server_stop);
        }
        if self.cfg.enabled {
            let url = self.start().await.map_err(anyhow::Error::msg)?;
            println!(
                "omnix serve: remote control on {url} (pair a phone in the desktop's Settings > Remote)"
            );
        } else if read_state(&self.home) {
            match self.start().await {
                Ok(url) => println!("omnix serve: remote control on {url}"),
                Err(e) => eprintln!("omnix serve: remote control did not start: {e}"),
            }
        }
        Ok(())
    }

    /// Starts the listener; its base URL. A refusal names why.
    pub async fn start(self: &Arc<Self>) -> Result<String, String> {
        if let Some(l) = self.inner.lock().unwrap().listening.as_ref() {
            return Ok(l.base_url());
        }
        let result = self.bind().await;
        let mut inner = self.inner.lock().unwrap();
        match result {
            Ok((listening, listener, tls)) => {
                if let Some(l) = inner.listening.as_ref() {
                    // Another start won meanwhile.
                    return Ok(l.base_url());
                }
                // `boot` wires it before any start; a route cannot run first.
                let Some(server_stop) = inner.server_stop.clone() else {
                    return Err("the server has not finished starting".into());
                };
                let url = listening.base_url();
                let stop = listening.stop.subscribe();
                inner.listening = Some(listening);
                inner.error = None;
                tokio::spawn(accept_loop(self.clone(), listener, tls, stop, server_stop));
                Ok(url)
            }
            Err(e) => {
                inner.error = Some(e.clone());
                Err(e)
            }
        }
    }

    async fn bind(
        &self,
    ) -> Result<(Listening, TcpListener, Option<tokio_rustls::TlsAcceptor>), String> {
        if let Some(e) = self.inner.lock().unwrap().load_error.clone() {
            return Err(e);
        }
        let bind = if self.cfg.bind.trim().is_empty() {
            lan_address()
        } else {
            self.cfg.bind.trim().parse::<IpAddr>().map_err(|_| {
                format!(
                    "the remote bind address {:?} is not an IP address",
                    self.cfg.bind
                )
            })?
        };
        if self.cfg.plain && !plain_allowed(bind, &self.cfg.tunnels) {
            return Err(plain_refusal(bind));
        }
        let (tls, fingerprint) = if self.cfg.plain {
            (None, None)
        } else {
            let (acceptor, fp) = tls_acceptor(&self.dir(), bind)?;
            (Some(acceptor), Some(fp))
        };
        let listener = TcpListener::bind((bind, self.cfg.port))
            .await
            .map_err(|e| format!("could not listen on {bind}:{}: {e}", self.cfg.port))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let listening = Listening {
            bind,
            port,
            plain: self.cfg.plain,
            fingerprint,
            stop: watch::Sender::new(false),
        };
        Ok((listening, listener, tls))
    }

    /// Stops the listener and closes every connection it holds.
    pub fn stop(&self) {
        if let Some(l) = self.inner.lock().unwrap().listening.take() {
            l.stop.send_replace(true);
        }
    }

    /// `GET /remote`.
    pub fn view(&self) -> Value {
        let mut inner = self.inner.lock().unwrap();
        purge(&mut inner);
        let listening = inner.listening.as_ref();
        let pending: Vec<Value> = inner
            .pending
            .iter()
            .filter(|(_, p)| !p.answered)
            .map(
                |(id, p)| json!({"id": id, "name": p.name, "ip": p.ip.to_string(), "at": p.posted}),
            )
            .collect();
        json!({
            "enabled": listening.is_some(),
            "bind": listening.map(|l| l.bind.to_string()),
            "port": listening.map(|l| l.port),
            "plain": listening.map(|l| l.plain),
            "url": listening.map(Listening::base_url),
            "fingerprint": listening.and_then(|l| l.fingerprint.clone()),
            "devices": inner.devices.iter().map(Device::view).collect::<Vec<_>>(),
            "pending": pending,
            "error": inner.error.clone().or_else(|| inner.load_error.clone()),
        })
    }

    /// The principal `serve.rs` reads from a forwarded request's
    /// [`PHONE_HEADER`]; a phone no longer paired gets no scope at all.
    pub fn principal(&self, phone: Option<&str>) -> Principal {
        let Some(id) = phone else {
            return Principal::Loopback;
        };
        let inner = self.inner.lock().unwrap();
        let scope = inner
            .devices
            .iter()
            .find(|d| d.id == id)
            .map(Device::scope)
            .unwrap_or_default();
        Principal::Phone {
            id: id.to_string(),
            scope,
        }
    }

    /// Phone `id`'s scope now (a goal round or
    /// a loop run a phone set runs as it, read at each start): `None` once
    /// it is no longer paired, revoked or unused past the 30 day limit
    /// (`IDLE_LIMIT_SECS`), which a phone that never connects again would
    /// otherwise never meet.
    pub fn live_scope(&self, id: &str) -> Option<Scope> {
        let inner = self.inner.lock().unwrap();
        let device = inner.devices.iter().find(|d| d.id == id)?;
        (unix_now().saturating_sub(device.last_seen) <= IDLE_LIMIT_SECS).then(|| device.scope())
    }

    /// Pairs phone `id` with `scope`, last seen at `last_seen`, replacing
    /// one of the same id, with no token: for tests of what a phone set.
    #[cfg(test)]
    pub(crate) fn pair_for_test(&self, id: &str, scope: Scope, last_seen: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.devices.retain(|d| d.id != id);
        inner.devices.push(Device {
            id: id.into(),
            name: id.into(),
            scope: scope.names(),
            sha256: String::new(),
            created: last_seen,
            last_seen,
        });
        inner
            .gone
            .entry(id.into())
            .or_insert_with(|| watch::Sender::new(false));
    }

    /// `revoke` for a test.
    #[cfg(test)]
    pub(crate) fn revoke_for_test(&self, id: &str) {
        let _ = self.revoke(Some(id));
    }

    /// A fresh pairing code, replacing any shown before: `{code, url,
    /// fingerprint, expires_in}`.
    fn pair_start(&self) -> Result<Value, String> {
        let mut inner = self.inner.lock().unwrap();
        let Some(listening) = inner.listening.as_ref() else {
            return Err("remote control is off: turn it on before pairing a phone".into());
        };
        let code = random_hex(16);
        let mut url = format!("{}pair#", listening.base_url());
        if let Some(fp) = &listening.fingerprint {
            url.push_str(&format!("fp={fp}&"));
        }
        url.push_str(&format!("code={code}"));
        let fingerprint = listening.fingerprint.clone();
        let life = code_life();
        inner.code = Some((code.clone(), Instant::now()));
        Ok(json!({
            "code": code,
            "url": url,
            "fingerprint": fingerprint,
            "expires_in": life.as_secs(),
        }))
    }

    /// `POST /pair`: the shown code, once, for a pending pairing id.
    fn redeem(&self, code: &str, name: String, ip: IpAddr) -> Result<String, SimpleResponse> {
        let mut inner = self.inner.lock().unwrap();
        let matches = inner
            .code
            .as_ref()
            .is_some_and(|(c, _)| constant_time_eq(c.as_bytes(), code.as_bytes()));
        if !matches {
            drop(inner);
            self.fail(ip);
            return Err(SimpleResponse::json(
                401,
                json!({"error": "this pairing code is wrong or was already used: show a new QR code on the desktop"}),
            ));
        }
        let (_, at) = inner.code.take().unwrap();
        if at.elapsed() > code_life() {
            drop(inner);
            self.fail(ip);
            return Err(SimpleResponse::json(
                401,
                json!({"error": "this pairing code expired: show a new QR code on the desktop"}),
            ));
        }
        let id = random_hex(16);
        inner.pending.insert(
            id.clone(),
            Pending {
                name,
                ip,
                at: Instant::now(),
                posted: unix_now(),
                answered: false,
                answer: watch::Sender::new(None),
            },
        );
        Ok(id)
    }

    /// `POST /remote/pair/{id}/confirm`: mints the phone's token on allow.
    fn confirm(&self, id: &str, allow: bool, approve: bool) -> Result<Value, SimpleResponse> {
        let mut inner = self.inner.lock().unwrap();
        purge(&mut inner);
        let Some(pending) = inner.pending.get(id).filter(|p| !p.answered) else {
            return Err(SimpleResponse::json(
                404,
                json!({"error": "no phone is waiting under this pairing id; it may have expired"}),
            ));
        };
        if !allow {
            pending.answer.send_replace(Some(PairAnswer::Refused));
            inner.pending.get_mut(id).unwrap().answered = true;
            return Ok(json!({"refused": true}));
        }
        let token = random_hex(32);
        let now = unix_now();
        let scope = Scope {
            approve,
            ..Scope::DEFAULT
        };
        let device = Device {
            id: random_hex(8),
            name: pending.name.clone(),
            scope: scope.names(),
            sha256: sha256_hex(token.as_bytes()),
            created: now,
            last_seen: now,
        };
        let mut devices = inner.devices.clone();
        devices.push(device.clone());
        if let Err(e) = save_devices(&self.home, &devices) {
            return Err(SimpleResponse::json(500, json!({"error": e})));
        }
        inner.devices = devices;
        inner
            .gone
            .insert(device.id.clone(), watch::Sender::new(false));
        let answer = json!({
            "token": token,
            "device": device.id,
            "name": device.name,
            "scope": scope.names(),
        });
        let pending = inner.pending.get_mut(id).unwrap();
        pending.answered = true;
        pending.answer.send_replace(Some(PairAnswer::Token(answer)));
        Ok(json!({"device": device.view()}))
    }

    /// Phones by id, removed and their streams closed. A file that cannot
    /// be written still revokes them until the server stops, and says so.
    fn revoke(&self, ids: Option<&str>) -> SimpleResponse {
        let mut inner = self.inner.lock().unwrap();
        let doomed: Vec<String> = inner
            .devices
            .iter()
            .filter(|d| ids.is_none_or(|id| d.id == id))
            .map(|d| d.id.clone())
            .collect();
        if ids.is_some() && doomed.is_empty() {
            return SimpleResponse::json(404, json!({"error": "no phone is paired under this id"}));
        }
        inner.devices.retain(|d| !doomed.contains(&d.id));
        for id in &doomed {
            if let Some(gone) = inner.gone.remove(id) {
                gone.send_replace(true);
            }
        }
        match save_devices(&self.home, &inner.devices) {
            Ok(()) => SimpleResponse::json(200, json!({"revoked": doomed})),
            Err(e) => SimpleResponse::json(
                500,
                json!({"revoked": doomed, "error": format!("revoked until the server stops, but {e}")}),
            ),
        }
    }

    fn set_scope(&self, id: &str, body: &[u8]) -> SimpleResponse {
        let names: Vec<String> = match serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| serde_json::from_value(v["scope"].clone()).ok())
        {
            Some(names) => names,
            None => {
                return SimpleResponse::json(
                    400,
                    json!({"error": "the body is {scope: [names]}, each read, steer or approve"}),
                );
            }
        };
        let scope = match Scope::parse(&names) {
            Ok(s) => s,
            Err(e) => return SimpleResponse::json(400, json!({"error": e})),
        };
        let mut inner = self.inner.lock().unwrap();
        let mut devices = inner.devices.clone();
        let Some(device) = devices.iter_mut().find(|d| d.id == id) else {
            return SimpleResponse::json(404, json!({"error": "no phone is paired under this id"}));
        };
        device.scope = scope.names();
        let view = device.view();
        if let Err(e) = save_devices(&self.home, &devices) {
            return SimpleResponse::json(500, json!({"error": e}));
        }
        inner.devices = devices;
        SimpleResponse::json(200, json!({"device": view}))
    }

    /// The phone a bearer token belongs to, its scope and the signal that
    /// it was revoked; a 401 otherwise, counted as a failure when a token
    /// was given (a browser's own `GET /favicon.ico` carries none). A token
    /// unused for 30 days drops its phone.
    fn authenticate(
        &self,
        header: Option<&str>,
        ip: IpAddr,
    ) -> Result<(Principal, watch::Receiver<bool>), SimpleResponse> {
        let refused = |error: &str| SimpleResponse::json(401, json!({"error": error}));
        let given = header.and_then(|h| h.strip_prefix("Bearer ")).unwrap_or("");
        let hash = sha256_hex(given.as_bytes());
        let mut inner = self.inner.lock().unwrap();
        let found = inner.devices.iter().position(|d| {
            !given.is_empty() && constant_time_eq(d.sha256.as_bytes(), hash.as_bytes())
        });
        let Some(at) = found else {
            drop(inner);
            if !given.is_empty() {
                self.fail(ip);
            }
            return Err(refused(
                "this phone is not paired, or its pairing was revoked",
            ));
        };
        let now = unix_now();
        if now.saturating_sub(inner.devices[at].last_seen) > IDLE_LIMIT_SECS {
            let id = inner.devices.remove(at).id;
            if let Some(gone) = inner.gone.remove(&id) {
                gone.send_replace(true);
            }
            let saved = save_devices(&self.home, &inner.devices);
            drop(inner);
            self.warn_once(saved);
            self.fail(ip);
            return Err(refused(
                "this phone's pairing expired after 30 days unused: pair it again from the desktop",
            ));
        }
        let mut saved = Ok(());
        if now.saturating_sub(inner.devices[at].last_seen) >= SEEN_GRAIN_SECS {
            inner.devices[at].last_seen = now;
            saved = save_devices(&self.home, &inner.devices);
        }
        let (id, scope) = (inner.devices[at].id.clone(), inner.devices[at].scope());
        let gone = inner
            .gone
            .entry(id.clone())
            .or_insert_with(|| watch::Sender::new(false))
            .subscribe();
        drop(inner);
        self.warn_once(saved);
        Ok((Principal::Phone { id, scope }, gone))
    }

    /// Counts a failure from `ip`; the tenth inside the window locks it out.
    fn fail(&self, ip: IpAddr) {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        // Entries with nothing left in the window and no lock go, so the
        // map holds only addresses that failed lately.
        inner.failures.retain(|_, f| {
            f.times.retain(|t| now.duration_since(*t) < FAILURE_WINDOW);
            !f.times.is_empty() || f.locked_until.is_some_and(|u| u > now)
        });
        let entry = inner.failures.entry(failure_key(ip)).or_default();
        entry
            .times
            .retain(|t| now.duration_since(*t) < FAILURE_WINDOW);
        entry.times.push(now);
        if entry.times.len() >= FAILURE_LIMIT {
            entry.locked_until = Some(now + LOCKOUT);
            entry.times.clear();
        }
    }

    /// How long `ip` stays locked out, if it is.
    fn locked(&self, ip: IpAddr) -> Option<Duration> {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.failures.get_mut(&failure_key(ip))?;
        let until = entry.locked_until?;
        let left = until.checked_duration_since(Instant::now());
        if left.is_none() {
            entry.locked_until = None;
        }
        left
    }

    /// The first failed write of `devices.json` behind a request, on the
    /// server's stderr (`serve.log` under the desktop); later ones are not
    /// repeated.
    fn warn_once(&self, saved: Result<(), String>) {
        if let Err(e) = saved
            && !self.warned.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            eprintln!("omnix serve: remote control: {e}");
        }
    }

    fn loopback(&self) -> Option<(u16, Arc<String>)> {
        self.inner.lock().unwrap().loopback.clone()
    }
}

/// The address a failure counts against: an IPv4 address whole (an IPv4
/// mapped IPv6 one included), an IPv6 one by its /64, since one host holds
/// a whole /64 and could walk it.
fn failure_key(ip: IpAddr) -> IpAddr {
    // An IPv4 client of a dual stack bind arrives as `::ffff:a.b.c.d`; it
    // is that IPv4 address, never the /64 every such client shares.
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            let mut seg = v6.segments();
            seg[4..].fill(0);
            IpAddr::V6(seg.into())
        }
    }
}

/// Drops pairings nobody answered, or nobody collected, in time.
fn purge(inner: &mut Inner) {
    inner.pending.retain(|_, p| p.at.elapsed() < PENDING_LIFE);
    if inner
        .code
        .as_ref()
        .is_some_and(|(_, at)| at.elapsed() > code_life())
    {
        inner.code = None;
    }
}

fn load_devices(home: &Path) -> Result<Vec<Device>, String> {
    let path = home.join(DIR).join(DEVICES_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<DevicesFile>(&bytes)
            .map(|f| f.devices)
            .map_err(|e| {
                format!(
                    "{} does not parse ({e}); no phone is let in until it does",
                    path.display()
                )
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!(
            "could not read {} ({e}); no phone is let in until it can be",
            path.display()
        )),
    }
}

/// Written through a temporary file renamed over it, owner only on Unix.
fn save_devices(home: &Path, devices: &[Device]) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(&DevicesFile {
        devices: devices.to_vec(),
    })
    .map_err(|e| e.to_string())?;
    write_private(&home.join(DIR), DEVICES_FILE, &body)
        .map_err(|e| format!("could not write {DEVICES_FILE}: {e:#}"))
}

/// Written owner only from its first byte on Unix (the folder 0700, the
/// file created 0600), through a temporary file renamed over the name.
fn write_private(dir: &Path, name: &str, body: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        folder.mode(0o700);
    }
    folder
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join(format!("{name}.tmp"));
    // A leftover keeps its old mode under `truncate`, so it goes first.
    let _ = std::fs::remove_file(&tmp);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    open.open(&tmp)
        .and_then(|mut f| f.write_all(body))
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, dir.join(name)).with_context(|| format!("rename {}", tmp.display()))?;
    Ok(())
}

/// Whether the desktop's switch left remote control on.
fn read_state(home: &Path) -> bool {
    std::fs::read(home.join(DIR).join(STATE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["enabled"].as_bool())
        .unwrap_or(false)
}

/// The listener's TLS from `<dir>/cert.pem` and `key.pem`, made once with
/// `rcgen` (names `localhost`, `127.0.0.1` and the bind address) and kept,
/// so a paired phone's pin holds across restarts; its sha256 fingerprint.
fn tls_acceptor(dir: &Path, bind: IpAddr) -> Result<(tokio_rustls::TlsAcceptor, String), String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
    if !cert_path.is_file() || !key_path.is_file() {
        let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        if !bind.is_unspecified() && !bind.is_loopback() {
            names.push(bind.to_string());
        }
        let made = rcgen::generate_simple_self_signed(names)
            .map_err(|e| format!("could not make the remote certificate: {e}"))?;
        write_private(dir, KEY_FILE, made.signing_key.serialize_pem().as_bytes())
            .map_err(|e| format!("{e:#}"))?;
        write_private(dir, CERT_FILE, made.cert.pem().as_bytes()).map_err(|e| format!("{e:#}"))?;
    }
    let cert = CertificateDer::from_pem_file(&cert_path)
        .map_err(|e| format!("could not read {}: {e}", cert_path.display()))?;
    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| format!("could not read {}: {e}", key_path.display()))?;
    let fingerprint = sha256_hex(cert.as_ref());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| format!("the remote certificate is unusable: {e}"))?;
    Ok((
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        fingerprint,
    ))
}

async fn accept_loop(
    remote: Arc<Remote>,
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    mut stop: watch::Receiver<bool>,
    mut server_stop: watch::Receiver<bool>,
) {
    let open = Arc::new(Semaphore::new(MAX_OPEN));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, peer)) = accepted else { continue };
                let Ok(permit) = open.clone().try_acquire_owned() else { continue };
                let (remote, tls, stop) = (remote.clone(), tls.clone(), stop.clone());
                tokio::spawn(async move {
                    let _permit = permit;
                    connection(remote, tcp, peer, tls, stop).await;
                });
            }
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            changed = server_stop.changed() => {
                if changed.is_err() || *server_stop.borrow() {
                    break;
                }
            }
        }
    }
}

async fn connection(
    remote: Arc<Remote>,
    tcp: TcpStream,
    peer: SocketAddr,
    tls: Option<tokio_rustls::TlsAcceptor>,
    stop: watch::Receiver<bool>,
) {
    // A dual stack bind's IPv4 client arrives as `::ffff:a.b.c.d`: read once
    // as its IPv4 address, for the lockout and the pairing card alike.
    let ip = peer.ip().to_canonical();
    match tls {
        Some(acceptor) => {
            if let Ok(Ok(stream)) =
                tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await
            {
                phone(remote, stream, ip, "https", stop).await;
            }
        }
        None => phone(remote, tcp, ip, "http", stop).await,
    }
}

async fn reply<S: AsyncWrite + Unpin>(stream: &mut S, resp: SimpleResponse) {
    let mut out = Vec::new();
    resp.write_to(&mut out);
    let _ = stream.write_all(&out).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// One phone request on the front.
async fn phone<S: AsyncRead + AsyncWrite + Unpin>(
    remote: Arc<Remote>,
    mut stream: S,
    ip: IpAddr,
    scheme: &str,
    stop: watch::Receiver<bool>,
) {
    if let Some(left) = remote.locked(ip) {
        let minutes = left.as_secs().div_ceil(60).max(1);
        let error = format!(
            "too many failed attempts from this address: try again in {minutes} minute{}",
            if minutes == 1 { "" } else { "s" }
        );
        reply(
            &mut stream,
            SimpleResponse::json(429, json!({"error": error})),
        )
        .await;
        return;
    }
    let req =
        match tokio::time::timeout(READ_TIMEOUT, crate::serve::read_request(&mut stream)).await {
            Ok(Ok(req)) => req,
            Ok(Err(crate::serve::ParseError::TooLarge)) => {
                reply(
                    &mut stream,
                    SimpleResponse::json(413, json!({"error": "body too large"})),
                )
                .await;
                return;
            }
            _ => return,
        };
    // Only the page this listener served may call it from a browser.
    if let Some(origin) = req.header("origin") {
        let own = req.header("host").map(|h| format!("{scheme}://{h}"));
        if own.as_deref() != Some(origin) {
            let error = json!({"error": "origin not allowed"});
            reply(&mut stream, SimpleResponse::json(403, error)).await;
            return;
        }
    }
    let method = req.method.to_ascii_uppercase();
    let (path_only, _) = req.path.split_once('?').unwrap_or((&req.path, ""));
    let segments: Vec<&str> = path_only
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let gzip = accepts_gzip(req.header("accept-encoding"));
    match (method.as_str(), segments.as_slice()) {
        ("GET", [] | ["pair"] | ["index.html"]) => {
            reply(&mut stream, page_file("index.html", gzip)).await;
            return;
        }
        ("GET", [top @ ("style.css" | "fonts.css")]) => {
            reply(&mut stream, page_file(top, gzip)).await;
            return;
        }
        ("GET", [dir @ ("css" | "js" | "fonts"), file]) => {
            reply(&mut stream, page_file(&format!("{dir}/{file}"), gzip)).await;
            return;
        }
        ("POST", ["pair"]) => {
            let resp = pair_post(&remote, &req.body, ip);
            reply(&mut stream, resp).await;
            return;
        }
        ("GET", ["pair", id]) => {
            let resp = pair_wait(&remote, id, ip).await;
            reply(&mut stream, resp).await;
            return;
        }
        _ => {}
    }
    let (principal, gone) = match remote.authenticate(req.header("authorization"), ip) {
        Ok(found) => found,
        Err(resp) => {
            reply(&mut stream, resp).await;
            return;
        }
    };
    if let Some(resp) = refuse(&principal, &method, &segments) {
        reply(&mut stream, resp).await;
        return;
    }
    let Principal::Phone { id, .. } = principal else {
        return;
    };
    let _permit = if crate::serve::is_long(&method, &segments) {
        match remote.streams.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                let error = json!({"error": "too many open streams from phones"});
                reply(&mut stream, SimpleResponse::json(503, error)).await;
                return;
            }
        }
    } else {
        None
    };
    let streaming = crate::serve::is_long(&method, &segments);
    forward(&remote, &mut stream, &req, &id, streaming, gone, stop).await;
}

/// The desktop's page, embedded by `build.rs`.
mod page {
    include!(concat!(env!("OUT_DIR"), "/ui_files.rs"));
}

/// Whether an `Accept-Encoding` header takes gzip: a `gzip` entry whose
/// `q` is not zero.
fn accepts_gzip(header: Option<&str>) -> bool {
    header.unwrap_or_default().split(',').any(|entry| {
        let mut parts = entry.split(';').map(str::trim);
        let named = parts.next().is_some_and(|c| c.eq_ignore_ascii_case("gzip"));
        let refused = parts.any(|p| {
            p.strip_prefix("q=")
                .and_then(|q| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q == 0.0)
        });
        named && !refused
    })
}

/// One file of the desktop's page, as this binary was built with it: kept
/// gzipped (`build.rs`), sent so to a browser that takes gzip (every phone
/// browser does) and inflated for any other client.
fn page_file(name: &str, gzip: bool) -> SimpleResponse {
    let Some(&(_, gzipped, bytes)) = page::UI_FILES.iter().find(|(n, _, _)| *n == name) else {
        return SimpleResponse::status_only(404);
    };
    let kind = match name.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("woff2") => "font/woff2",
        _ => "text/plain; charset=utf-8",
    };
    let mut resp = SimpleResponse {
        status: 200,
        headers: vec![
            ("Content-Type".into(), kind.into()),
            ("Cache-Control".into(), "no-cache".into()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
            ("Referrer-Policy".into(), "no-referrer".into()),
        ],
        body: bytes.to_vec(),
    };
    if gzipped && gzip {
        resp.headers
            .push(("Content-Encoding".into(), "gzip".into()));
        resp.headers.push(("Vary".into(), "Accept-Encoding".into()));
    } else if gzipped {
        resp.body = crate::desk::gunzip(bytes);
    }
    resp
}

/// `POST /pair` `{code, name}`.
fn pair_post(remote: &Remote, body: &[u8], ip: IpAddr) -> SimpleResponse {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let (Some(code), Some(name)) = (parsed["code"].as_str(), parsed["name"].as_str()) else {
        return SimpleResponse::json(400, json!({"error": "the body is {code, name}"}));
    };
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return SimpleResponse::json(
            400,
            json!({"error": "a phone's name is 1 to 64 characters on one line"}),
        );
    }
    match remote.redeem(code, name.to_string(), ip) {
        Ok(id) => SimpleResponse::json(200, json!({"pending": id})),
        Err(resp) => resp,
    }
}

/// `GET /pair/{id}`: waits for the desktop's answer, then hands the token
/// over once.
async fn pair_wait(remote: &Remote, id: &str, ip: IpAddr) -> SimpleResponse {
    let rx = {
        let mut inner = remote.inner.lock().unwrap();
        purge(&mut inner);
        inner.pending.get(id).map(|p| p.answer.subscribe())
    };
    let unknown = || {
        SimpleResponse::json(
            404,
            json!({"error": "no pairing is waiting under this id: it expired or was already collected"}),
        )
    };
    let Some(mut rx) = rx else {
        remote.fail(ip);
        return unknown();
    };
    let answer = match tokio::time::timeout(POLL_WAIT, rx.wait_for(Option::is_some)).await {
        Ok(Ok(answer)) => answer.clone(),
        Ok(Err(_)) => return unknown(),
        Err(_) => return SimpleResponse::json(408, json!({"pending": true})),
    };
    // Handed over once: whoever removes it first answers.
    if remote.inner.lock().unwrap().pending.remove(id).is_none() {
        return unknown();
    }
    match answer {
        Some(PairAnswer::Token(token)) => SimpleResponse::json(200, token),
        _ => SimpleResponse::json(
            403,
            json!({"error": "the desktop refused to pair this phone"}),
        ),
    }
}

/// Sends `req` on to the loopback listener as the phone `id` and copies
/// the answer back until it ends, the phone is revoked or the listener
/// stops.
async fn forward<S: AsyncRead + AsyncWrite + Unpin>(
    remote: &Remote,
    client: &mut S,
    req: &ParsedRequest,
    id: &str,
    streaming: bool,
    mut gone: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
) {
    let Some((port, token)) = remote.loopback() else {
        reply(client, SimpleResponse::status_only(503)).await;
        return;
    };
    let Ok(mut upstream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else {
        reply(client, SimpleResponse::status_only(503)).await;
        return;
    };
    const DROPPED: [&str; 7] = [
        "host",
        "authorization",
        "origin",
        "connection",
        "content-length",
        "transfer-encoding",
        PHONE_HEADER,
    ];
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n",
        req.method, req.path
    );
    for (k, v) in &req.headers {
        if !DROPPED.iter().any(|d| k.eq_ignore_ascii_case(d)) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str(&format!(
        "Authorization: Bearer {token}\r\n{PHONE_HEADER}: {id}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        req.body.len()
    ));
    if upstream.write_all(head.as_bytes()).await.is_err()
        || upstream.write_all(&req.body).await.is_err()
    {
        reply(client, SimpleResponse::status_only(503)).await;
        return;
    }
    // The phone's side is read too. A read error ends the copy at once; an
    // end of stream ends a streaming route's (a dropped stream frees its
    // slot of `PHONE_STREAMS` then, not at the next keepalive write), while
    // a short request's answer is still copied to a client that only half
    // closed after sending it.
    let mut phone_open = true;
    let (mut from_phone, mut to_phone) = tokio::io::split(client);
    let mut buf = vec![0u8; 16 * 1024];
    let mut ignored = [0u8; 1024];
    loop {
        tokio::select! {
            read = upstream.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_phone.write_all(&buf[..n]).await.is_err() || to_phone.flush().await.is_err() {
                        break;
                    }
                }
            },
            read = from_phone.read(&mut ignored), if phone_open => match read {
                Ok(0) if !streaming => phone_open = false,
                Ok(0) | Err(_) => break,
                // One request per connection: anything more is ignored.
                Ok(_) => {}
            },
            () = async { let _ = gone.wait_for(|g| *g).await; } => break,
            () = async { let _ = stop.wait_for(|s| *s).await; } => break,
        }
    }
    let _ = to_phone.shutdown().await;
}

/// The loopback routes under `/remote` (the desktop's Settings > Remote).
pub(crate) async fn route(
    remote: &Arc<Remote>,
    req: &ParsedRequest,
    method: &str,
    segments: &[&str],
) -> SimpleResponse {
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    match (method, segments) {
        ("GET", ["remote"]) => SimpleResponse::json(200, remote.view()),
        ("POST", ["remote"]) => {
            let Some(on) = body["enabled"].as_bool() else {
                return SimpleResponse::json(400, json!({"error": "the body is {enabled: bool}"}));
            };
            if on {
                if let Err(e) = remote.start().await {
                    return SimpleResponse::json(409, json!({"error": e}));
                }
            } else {
                remote.stop();
            }
            let state = serde_json::to_vec(&json!({"enabled": on})).unwrap_or_default();
            if let Err(e) = write_private(&remote.dir(), STATE_FILE, &state) {
                return SimpleResponse::json(
                    500,
                    json!({"error": format!("the switch applies until the server stops, but {e:#}")}),
                );
            }
            SimpleResponse::json(200, remote.view())
        }
        ("POST", ["remote", "pair", "start"]) => match remote.pair_start() {
            Ok(v) => SimpleResponse::json(200, v),
            Err(e) => SimpleResponse::json(409, json!({"error": e})),
        },
        ("POST", ["remote", "pair", id, "confirm"]) => {
            let Some(allow) = body["allow"].as_bool() else {
                return SimpleResponse::json(
                    400,
                    json!({"error": "the body is {allow: bool, approve: bool}"}),
                );
            };
            let approve = body["approve"].as_bool().unwrap_or(false);
            match remote.confirm(id, allow, approve) {
                Ok(v) => SimpleResponse::json(200, v),
                Err(resp) => resp,
            }
        }
        ("DELETE", ["remote", "devices"]) => remote.revoke(None),
        ("DELETE", ["remote", "devices", id]) => remote.revoke(Some(id)),
        ("POST", ["remote", "devices", id, "scope"]) => remote.set_scope(id, &req.body),
        _ => SimpleResponse::status_only(404),
    }
}

/// `omnix remote status|revoke <id>|revoke-all`: through the running
/// server when one answers, so a revoke closes the phone's streams at once,
/// else on the files directly.
pub fn cli(home: &Path, verb: &str, id: Option<&str>) -> anyhow::Result<i32> {
    let server = running_server(home);
    let view = match (verb, server.as_ref()) {
        ("status", Some((base, token))) => http(base, token, "GET", "/remote")?,
        ("status", None) => offline_view(home)?,
        ("revoke" | "revoke-all", Some((base, token))) => {
            let path = id.map_or("/remote/devices".to_string(), |id| {
                format!("/remote/devices/{id}")
            });
            http(base, token, "DELETE", &path)?
        }
        ("revoke" | "revoke-all", None) => offline_revoke(home, id)?,
        _ => anyhow::bail!("omnix remote takes status, revoke <id> or revoke-all"),
    };
    if let Some(error) = view["error"].as_str()
        && verb != "status"
    {
        anyhow::bail!("{error}");
    }
    if verb == "status" {
        print!("{}", status_text(&view, server.is_some()));
    } else {
        let revoked: Vec<&str> = view["revoked"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if revoked.is_empty() {
            println!("no phone was paired");
        } else {
            println!("revoked {}", revoked.join(", "));
        }
    }
    Ok(0)
}

fn running_server(home: &Path) -> Option<(String, String)> {
    let boot: Value =
        serde_json::from_slice(&std::fs::read(crate::serve::boot_path(home)).ok()?).ok()?;
    let (port, token) = (boot["port"].as_u64()?, boot["token"].as_str()?.to_string());
    let base = format!("http://127.0.0.1:{port}");
    reqwest::blocking::Client::new()
        .get(format!("{base}/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .ok()?;
    Some((base, token))
}

fn http(base: &str, token: &str, method: &str, path: &str) -> anyhow::Result<Value> {
    let method = reqwest::Method::from_bytes(method.as_bytes())?;
    let resp = reqwest::blocking::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(10))
        .send()
        .with_context(|| format!("ask the running server for {path}"))?;
    let status = resp.status();
    let body: Value = resp.json().unwrap_or(Value::Null);
    if status.as_u16() == 404 && path.starts_with("/remote/devices/") {
        anyhow::bail!("no phone is paired under this id");
    }
    Ok(body)
}

fn offline_view(home: &Path) -> anyhow::Result<Value> {
    let devices = load_devices(home).map_err(anyhow::Error::msg)?;
    let fingerprint = std::fs::read(home.join(DIR).join(CERT_FILE))
        .ok()
        .and_then(|pem| {
            use rustls::pki_types::CertificateDer;
            use rustls::pki_types::pem::PemObject;
            CertificateDer::from_pem_slice(&pem)
                .ok()
                .map(|c| sha256_hex(c.as_ref()))
        });
    Ok(json!({
        "enabled": false,
        "fingerprint": fingerprint,
        "devices": devices.iter().map(Device::view).collect::<Vec<_>>(),
    }))
}

fn offline_revoke(home: &Path, id: Option<&str>) -> anyhow::Result<Value> {
    let mut devices = load_devices(home).map_err(anyhow::Error::msg)?;
    let doomed: Vec<String> = devices
        .iter()
        .filter(|d| id.is_none_or(|id| d.id == id))
        .map(|d| d.id.clone())
        .collect();
    if id.is_some() && doomed.is_empty() {
        anyhow::bail!("no phone is paired under this id");
    }
    devices.retain(|d| !doomed.contains(&d.id));
    save_devices(home, &devices).map_err(anyhow::Error::msg)?;
    Ok(json!({"revoked": doomed}))
}

fn status_text(view: &Value, running: bool) -> String {
    let mut out = String::new();
    if view["enabled"].as_bool() == Some(true) {
        out.push_str(&format!(
            "remote control: on, {}\n",
            view["url"].as_str().unwrap_or("")
        ));
    } else if running {
        out.push_str("remote control: off\n");
    } else {
        out.push_str("remote control: off (omnix serve is not running)\n");
    }
    if let Some(error) = view["error"].as_str() {
        out.push_str(&format!("error: {error}\n"));
    }
    if let Some(fp) = view["fingerprint"].as_str() {
        out.push_str(&format!("certificate sha256: {}\n", grouped(fp)));
    }
    let devices = view["devices"].as_array().cloned().unwrap_or_default();
    if devices.is_empty() {
        out.push_str("no phone is paired\n");
    }
    for d in devices {
        let seen = d["last_seen"]
            .as_i64()
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .map_or("never".to_string(), |t| {
                t.format("%Y-%m-%d %H:%M UTC").to_string()
            });
        let scope: Vec<&str> = d["scope"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push_str(&format!(
            "{}  {}  {}  last seen {seen}\n",
            d["id"].as_str().unwrap_or(""),
            d["name"].as_str().unwrap_or(""),
            scope.join(", "),
        ));
    }
    out
}

/// A fingerprint in colon separated byte pairs, as a browser's certificate
/// viewer shows it.
pub fn grouped(hex: &str) -> String {
    hex.as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).to_uppercase())
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_table_names_each_route_family() {
        assert_eq!(need("GET", &["sessions"]), Need::Read);
        assert_eq!(need("GET", &["sessions", "a", "events"]), Need::Read);
        assert_eq!(need("GET", &["events"]), Need::Read);
        assert_eq!(need("POST", &["sessions"]), Need::Steer);
        for verb in [
            "turns",
            "steer",
            "abort",
            "rename",
            "fork",
            "compact",
            "archive",
            "unarchive",
            "pin",
            "unpin",
            "continue",
        ] {
            assert_eq!(
                need("POST", &["sessions", "a", verb]),
                Need::Steer,
                "{verb}"
            );
        }
        // Saying how far it read is a reader's, and the
        // search and usage routes are GETs.
        assert_eq!(need("POST", &["sessions", "a", "read"]), Need::Read);
        assert_eq!(need("GET", &["search"]), Need::Read);
        assert_eq!(need("GET", &["sessions", "a", "usage"]), Need::Read);
        assert_eq!(
            need("POST", &["sessions", "a", "turns", "t", "undo"]),
            Need::Steer
        );
        assert_eq!(need("DELETE", &["sessions", "a"]), Need::Steer);
        assert_eq!(need("POST", &["sessions", "a", "decisions"]), Need::Approve);
        assert_eq!(need("POST", &["trust"]), Need::Approve);
        assert_eq!(need("GET", &["slots"]), Need::Read);
        assert_eq!(need("PUT", &["slots", "3"]), Need::Approve);
        assert_eq!(need("DELETE", &["slots", "3"]), Need::Approve);
        // The mods routes and a mod's command are the desktop's.
        assert_eq!(need("GET", &["mods"]), Need::Loopback);
        assert_eq!(need("POST", &["mods", "band", "disable"]), Need::Loopback);
        assert_eq!(
            need("POST", &["mods", "band", "ui", "press"]),
            Need::Loopback
        );
        assert_eq!(need("POST", &["sessions", "a", "command"]), Need::Loopback);
        for (m, s) in [
            ("POST", &["shutdown"][..]),
            ("POST", &["sessions", "a", "sandbox"]),
            ("POST", &["sessions", "a", "tool"]),
            ("POST", &["sessions", "a", "permission"]),
            ("POST", &["sessions", "a", "terminals"]),
            ("GET", &["terminals", "t", "events"]),
            ("POST", &["login", "claude_code"]),
            ("GET", &["login", "x"]),
            ("POST", &["logout", "codex"]),
            ("POST", &["setup", "key"]),
            ("POST", &["doctor", "probe"]),
            ("POST", &["dictation", "test"]),
            ("GET", &["remote"]),
            ("POST", &["remote", "pair", "start"]),
            ("DELETE", &["remote", "devices", "d"]),
            ("POST", &["plugins", "hello", "enable"]),
            ("POST", &["plugins", "hello", "disable"]),
            ("POST", &["plugins", "hello", "settings"]),
            ("PUT", &["sessions", "a"]),
            ("POST", &["something", "new"]),
        ] {
            assert_eq!(need(m, s), Need::Loopback, "{m} {s:?}");
        }
        assert_eq!(need("GET", &["plugins", "hello", "settings"]), Need::Read);
        assert_eq!(need("POST", &["plugins", "hello", "echo"]), Need::Loopback);
    }

    #[test]
    fn a_phone_is_refused_what_its_scope_lacks_and_loopback_never() {
        let phone = |steer, approve| Principal::Phone {
            id: "d".into(),
            scope: Scope {
                read: true,
                steer,
                approve,
            },
        };
        assert!(refuse(&phone(false, false), "GET", &["sessions"]).is_none());
        assert_eq!(
            refuse(&phone(false, false), "POST", &["sessions", "a", "turns"]).map(|r| r.status),
            Some(403)
        );
        assert!(refuse(&phone(true, false), "POST", &["sessions", "a", "turns"]).is_none());
        assert_eq!(
            refuse(&phone(true, false), "POST", &["sessions", "a", "decisions"]).map(|r| r.status),
            Some(403)
        );
        assert!(refuse(&phone(true, true), "POST", &["sessions", "a", "decisions"]).is_none());
        assert_eq!(
            refuse(&phone(true, true), "POST", &["shutdown"]).map(|r| r.status),
            Some(403)
        );
        let gone = Principal::Phone {
            id: "d".into(),
            scope: Scope::default(),
        };
        assert_eq!(
            refuse(&gone, "GET", &["sessions"]).map(|r| r.status),
            Some(403)
        );
        assert!(refuse(&Principal::Loopback, "POST", &["shutdown"]).is_none());
    }

    #[test]
    fn a_scope_always_holds_read_and_refuses_unknown_names() {
        let s = Scope::parse(&["approve".into()]).unwrap();
        assert_eq!(s.names(), vec!["read", "approve"]);
        assert!(Scope::parse(&["admin".into()]).is_err());
        assert_eq!(Scope::DEFAULT.names(), vec!["read", "steer"]);
    }

    #[test]
    fn plain_http_is_allowed_only_on_a_tunnels_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(plain_allowed(ip("127.0.0.1"), &[]));
        assert!(plain_allowed(ip("::1"), &[]));
        assert!(plain_allowed(ip("100.64.0.1"), &[]));
        assert!(plain_allowed(ip("100.127.255.254"), &[]));
        assert!(plain_allowed(ip("fd7a:115c:a1e0::1"), &[]));
        assert!(!plain_allowed(ip("100.128.0.1"), &[]));
        assert!(!plain_allowed(ip("100.63.255.255"), &[]));
        assert!(!plain_allowed(ip("192.168.1.5"), &[]));
        assert!(!plain_allowed(ip("0.0.0.0"), &[]));
        assert!(plain_allowed(ip("10.8.0.2"), &["10.8.0.2".into()]));
        assert!(!plain_allowed(ip("10.8.0.3"), &["10.8.0.2".into()]));
    }

    #[test]
    fn ten_failures_lock_an_address_out_and_another_address_stays_open() {
        let home = tempfile::tempdir().unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        let (a, b) = (IpAddr::from([10, 0, 0, 1]), IpAddr::from([10, 0, 0, 2]));
        for _ in 0..FAILURE_LIMIT - 1 {
            remote.fail(a);
        }
        assert!(remote.locked(a).is_none());
        remote.fail(a);
        let left = remote.locked(a).unwrap();
        assert!(left > Duration::from_secs(590) && left <= LOCKOUT);
        assert!(remote.locked(b).is_none());
    }

    #[test]
    fn a_code_is_good_once_and_a_wrong_one_does_not_spend_it() {
        let home = tempfile::tempdir().unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        let ip = IpAddr::from([10, 0, 0, 1]);
        remote.inner.lock().unwrap().code = Some(("c0de".into(), Instant::now()));
        assert_eq!(
            remote.redeem("bad", "P".into(), ip).unwrap_err().status,
            401
        );
        assert!(remote.redeem("c0de", "P".into(), ip).is_ok());
        assert_eq!(
            remote.redeem("c0de", "P".into(), ip).unwrap_err().status,
            401
        );
    }

    #[test]
    fn an_old_code_is_expired() {
        let home = tempfile::tempdir().unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        let shown = Instant::now()
            .checked_sub(CODE_LIFE + Duration::from_secs(1))
            .unwrap();
        remote.inner.lock().unwrap().code = Some(("c0de".into(), shown));
        let err = remote
            .redeem("c0de", "P".into(), IpAddr::from([10, 0, 0, 1]))
            .unwrap_err();
        assert_eq!(err.status, 401);
        assert!(String::from_utf8_lossy(&err.body).contains("expired"));
    }

    #[test]
    fn a_garbled_devices_file_lets_no_phone_in_and_is_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(DEVICES_FILE), b"{not json").unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        assert!(
            remote.view()["error"]
                .as_str()
                .unwrap()
                .contains("does not parse")
        );
        assert_eq!(
            remote
                .authenticate(Some("Bearer x"), IpAddr::from([10, 0, 0, 1]))
                .unwrap_err()
                .status,
            401
        );
        assert_eq!(std::fs::read(dir.join(DEVICES_FILE)).unwrap(), b"{not json");
    }

    #[test]
    fn a_phone_asks_only_for_the_modes_its_scope_covers() {
        let phone = |approve| Principal::Phone {
            id: "d".into(),
            scope: Scope {
                approve,
                ..Scope::DEFAULT
            },
        };
        for mode in [None, Some("default"), Some("ask"), Some("plan")] {
            assert_eq!(refuse_mode(&phone(false), mode), None, "{mode:?}");
        }
        for mode in ["acceptEdits", "dontAsk", "auto", "bypassPermissions"] {
            assert!(refuse_mode(&phone(false), Some(mode)).is_some(), "{mode}");
        }
        for mode in ["acceptEdits", "dontAsk", "auto"] {
            assert_eq!(refuse_mode(&phone(true), Some(mode)), None, "{mode}");
        }
        assert!(refuse_mode(&phone(true), Some("bypassPermissions")).is_some());
        assert_eq!(
            refuse_mode(&Principal::Loopback, Some("bypassPermissions")),
            None
        );
    }

    #[test]
    fn a_phone_opens_sessions_only_where_one_is_and_names_no_tools() {
        let phone = Principal::Phone {
            id: "d".into(),
            scope: Scope::DEFAULT,
        };
        let server = Path::new("/srv");
        let rows = vec![json!({"cwd": "/work/a"})];
        assert_eq!(refuse_new_session(&phone, None, false, server, &rows), None);
        assert_eq!(
            refuse_new_session(&phone, Some("/work/a"), false, server, &rows),
            None
        );
        assert_eq!(
            refuse_new_session(&phone, Some("/srv"), false, server, &rows),
            None
        );
        assert!(refuse_new_session(&phone, Some("/etc"), false, server, &rows).is_some());
        assert!(refuse_new_session(&phone, None, true, server, &rows).is_some());
        assert_eq!(
            refuse_new_session(&Principal::Loopback, Some("/etc"), true, server, &rows),
            None
        );
    }

    #[test]
    fn failures_count_an_ipv6_host_by_its_64_and_old_ones_are_pruned() {
        let home = tempfile::tempdir().unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        for _ in 0..FAILURE_LIMIT {
            remote.fail(a);
        }
        assert!(remote.locked(b).is_some(), "the same /64 is the same host");
        let old = Instant::now().checked_sub(FAILURE_WINDOW * 2).unwrap();
        remote.inner.lock().unwrap().failures.insert(
            IpAddr::from([10, 0, 0, 9]),
            Failures {
                times: vec![old],
                locked_until: None,
            },
        );
        remote.fail(IpAddr::from([10, 0, 0, 8]));
        let inner = remote.inner.lock().unwrap();
        assert!(!inner.failures.contains_key(&IpAddr::from([10, 0, 0, 9])));
        assert!(inner.failures.contains_key(&failure_key(a)));
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_owner_only_and_its_folder_too() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(DIR);
        write_private(&dir, KEY_FILE, b"secret").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_phones_missing_mode_never_rises_above_default_without_approve() {
        let phone = |approve| Principal::Phone {
            id: "d".into(),
            scope: Scope {
                approve,
                ..Scope::DEFAULT
            },
        };
        let settings = |m: &'static str| move || m.to_string();
        for d in ["acceptEdits", "dontAsk", "bypassPermissions", "default"] {
            assert_eq!(
                phone_mode(&phone(false), None, settings(d)).as_deref(),
                Some("default"),
                "{d}"
            );
        }
        assert_eq!(
            phone_mode(&phone(true), None, settings("acceptEdits")),
            None
        );
        assert_eq!(
            phone_mode(&phone(true), None, settings("bypassPermissions")).as_deref(),
            Some("default")
        );
        assert_eq!(
            phone_mode(&phone(false), Some("plan".into()), settings("acceptEdits")).as_deref(),
            Some("plan")
        );
        assert_eq!(
            phone_mode(&Principal::Loopback, None, settings("dontAsk")),
            None
        );
        assert!(refuse_steer(&phone(false), "acceptEdits").is_some());
        assert!(refuse_steer(&phone(false), "plan").is_none());
        assert!(refuse_steer(&phone(true), "bypassPermissions").is_none());
        assert!(refuse_steer(&Principal::Loopback, "bypassPermissions").is_none());
    }

    #[test]
    fn an_ipv4_mapped_peer_is_its_ipv4_address() {
        let home = tempfile::tempdir().unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        let a: IpAddr = "::ffff:192.168.1.5".parse().unwrap();
        let b: IpAddr = "::ffff:192.168.1.6".parse().unwrap();
        assert_eq!(failure_key(a), IpAddr::from([192, 168, 1, 5]));
        for _ in 0..FAILURE_LIMIT {
            remote.fail(a);
        }
        assert!(remote.locked(a).is_some());
        assert!(remote.locked(IpAddr::from([192, 168, 1, 5])).is_some());
        assert!(remote.locked(b).is_none(), "another IPv4 client stays open");
    }

    #[test]
    fn a_failed_last_seen_write_is_said_once() {
        let home = tempfile::tempdir().unwrap();
        let token = "t0ken";
        let old = unix_now() - 3600;
        let device = Device {
            id: "d1".into(),
            name: "P".into(),
            scope: Scope::DEFAULT.names(),
            sha256: sha256_hex(token.as_bytes()),
            created: old,
            last_seen: old,
        };
        save_devices(home.path(), &[device]).unwrap();
        let remote = Remote::new(home.path(), RemoteConfig::default());
        // The folder becomes a file, so the next write of devices.json fails.
        let dir = home.path().join(DIR);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a folder").unwrap();
        let ip = IpAddr::from([10, 0, 0, 1]);
        assert!(!remote.warned.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            remote
                .authenticate(Some(&format!("Bearer {token}")), ip)
                .is_ok()
        );
        assert!(remote.warned.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_fingerprint_reads_in_byte_pairs() {
        assert_eq!(grouped("ab01ff"), "AB:01:FF");
    }

    /// The page file as it sits in the desktop's tree.
    fn source(name: &str) -> Vec<u8> {
        let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("../omnix-desktop/ui");
        std::fs::read(ui.join(name)).unwrap()
    }

    fn header<'a>(resp: &'a SimpleResponse, name: &str) -> Option<&'a str> {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn a_browser_that_takes_gzip_gets_the_page_gzipped() {
        for name in ["index.html", "style.css", "js/app.js"] {
            let resp = page_file(name, true);
            assert_eq!(resp.status, 200, "{name}");
            assert_eq!(header(&resp, "content-encoding"), Some("gzip"), "{name}");
            assert_eq!(header(&resp, "vary"), Some("Accept-Encoding"), "{name}");
            assert_eq!(gunzip(&resp.body), source(name), "{name}");
        }
    }

    #[test]
    fn a_client_without_gzip_gets_the_page_byte_for_byte() {
        for name in ["index.html", "js/app.js"] {
            let resp = page_file(name, false);
            assert_eq!(resp.status, 200, "{name}");
            assert_eq!(header(&resp, "content-encoding"), None, "{name}");
            assert_eq!(resp.body, source(name), "{name}");
        }
    }

    #[test]
    fn a_font_goes_out_as_it_is() {
        let name = "fonts/IBMPlexSans-Regular.woff2";
        let resp = page_file(name, true);
        assert_eq!(header(&resp, "content-encoding"), None);
        assert_eq!(resp.body, source(name));
    }

    #[test]
    fn the_embedded_page_is_kept_compressed() {
        let (mut kept, mut text) = (0, 0);
        for (name, _, bytes) in page::UI_FILES {
            if !name.ends_with(".woff2") {
                kept += bytes.len();
                text += source(name).len();
            }
        }
        assert!(
            kept * 2 < text,
            "the page's text files take {kept} bytes in the binary for {text} on disk"
        );
    }

    #[test]
    fn gzip_is_taken_only_when_the_header_offers_it() {
        assert!(accepts_gzip(Some("gzip, deflate, br")));
        assert!(accepts_gzip(Some("br;q=1.0, GZIP;q=0.5")));
        assert!(!accepts_gzip(Some("br, deflate")));
        assert!(!accepts_gzip(Some("gzip;q=0")));
        assert!(!accepts_gzip(Some("gzip; q=0.000")));
        assert!(!accepts_gzip(None));
    }
}

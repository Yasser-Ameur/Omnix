//! `omnix serve`: a loopback HTTP and SSE server over the same router and
//! providers `omnix run` uses (`docs/omnix.md` 4.10). Hand written, with no web framework:
//! `tokio::net::TcpListener`, a body cap, a read timeout, a connection cap,
//! a per-boot bearer token compared in constant time, and the same explicit
//! origin rule (no `Origin` header allowed, a listed origin allowed,
//! anything else 403). Sessions live under
//! `<home>/runs/<id>/log.jsonl`; the server keeps only the running flag and
//! the broadcast channel that fans a turn's events out to `/events`
//! subscribers (`session.rs`): the log is the store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use omnix::log;
use omnix::plugin::TurnOptions;
use omnix::prices::Price;
use omnix::providers::Provider;
use omnix::router::Router;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::session::{Force, ForkError, Refusal, Sessions, TITLE_MAX};
use crate::{browser_sidecar, ids, registry, turn};

pub const MAX_BODY: usize = 64 * 1024;
/// `POST /sessions/{id}/turns` alone: five attachments of 10 MiB each,
/// base64 encoded, plus the JSON around them.
pub const MAX_TURN_BODY: usize = 72 * 1024 * 1024;
pub const MAX_ATTACHMENTS: usize = 5;
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// A refused peer's request head is read for at most this long and this
/// many bytes, never its body (`refuse_unread`).
const REFUSAL_HEAD_WAIT: Duration = Duration::from_secs(1);
const REFUSAL_HEAD_BYTES: usize = 16 * 1024;
/// After a refusal is sent, what arrives for this long is read and dropped
/// before the close, so the close is not a reset racing the answer.
const REFUSAL_LINGER: Duration = Duration::from_millis(500);
/// The longest a refusal holds its connection, with room for scheduling.
#[cfg(test)]
const REFUSAL_BOUND: Duration = Duration::from_millis(2500);
/// Short requests answered at once; more wait for a permit.
const MAX_CONNECTIONS: usize = 16;
/// Long-lived requests open at once (`is_long`), beside the short ones, so
/// open streams never starve a request; one past it is a 503.
const MAX_STREAMS: usize = 256;
/// Connections held at once in all, a request still being read included;
/// past it the accept loop drops a new connection rather than wait.
const MAX_OPEN: usize = 512;
const HEARTBEAT: Duration = Duration::from_secs(15);
pub const BOOT_FILE: &str = "serve.json";

pub fn boot_path(home: &Path) -> PathBuf {
    home.join(BOOT_FILE)
}

/// One server per home: `<home>/serve.lock`.
pub const LOCK_FILE: &str = "serve.lock";

/// `<home>/serve.lock` held under an exclusive OS file lock (`File::try_lock`:
/// `LockFileEx` on Windows, `flock` elsewhere) from before the bind for the
/// server's life, so a second `omnix serve` on the same home is refused
/// whatever port it asks for; port 0 binds anywhere, so the bind alone never
/// refused it. The OS lets the lock go when the process dies, however it
/// dies, so nothing is stale and of two servers starting at once exactly one
/// gets it. The file's bytes mean nothing and it stays in place: deleting it
/// would let a third server lock a new file beside one still held.
struct ServeLock {
    _file: std::fs::File,
}

impl ServeLock {
    fn acquire(home: &Path) -> Result<ServeLock> {
        std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
        let path = home.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(ServeLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                // The running server's own boot file names it; it may not be
                // written yet when both start at once.
                let boot: Value = std::fs::read(boot_path(home))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default();
                let who = match (boot["pid"].as_u64(), boot["port"].as_u64()) {
                    (Some(pid), Some(port)) => format!("pid {pid}, port {port}"),
                    _ => "starting".to_string(),
                };
                anyhow::bail!(
                    "omnix serve is already running for {} ({who})",
                    home.display()
                )
            }
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("lock {}", path.display()))
            }
        }
    }
}

/// 32 bytes from the OS random source, hex encoded. A
/// loopback token still guards every session on this machine, so it is
/// never derived from the clock or the pid.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Written fresh at every start, deleted at a clean stop, owner-only
/// permissions where the OS has them.
pub fn write_boot(home: &Path, port: u16, token: &str) -> Result<()> {
    std::fs::create_dir_all(home)?;
    let path = boot_path(home);
    let body = json!({"port": port, "token": token, "pid": std::process::id()});
    std::fs::write(&path, serde_json::to_vec_pretty(&body)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn delete_boot(home: &Path) -> Result<()> {
    match std::fs::remove_file(boot_path(home)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub struct ServeState {
    pub cfg: Config,
    /// `Arc`, not a bare field: a turn runs on its own `'static` thread (the
    /// router is blocking), and that thread needs to hold the same router
    /// and provider map every other session shares, not a private copy.
    pub providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    pub router: Arc<Mutex<Router>>,
    pub prices: Arc<BTreeMap<String, Price>>,
    pub home: PathBuf,
    pub sessions: Sessions,
    /// The default `LocalTools` root for a session created with no `cwd`
    /// (`docs/omnix.md` 4.10): the directory `omnix serve` was started in.
    pub server_cwd: PathBuf,
    /// A bridge-raised approval waiting for `POST .../decisions`
    /// (`docs/omnix.md` 4.16): `turn::resume_bridge_decision`
    /// answers through the same map, keyed by `tool_call_id`. See
    /// `turn::BridgeWaiters`'s own doc for the registration order that keeps
    /// this race free.
    pub bridge_waiters: turn::BridgeWaiters,
    /// The terminal pane (`docs/omnix.md` 4.10's
    /// terminal section): one real pty per open terminal tab, closed when
    /// its own `close` route fires or this server exits (`run`'s shutdown
    /// path), never left orphaned.
    pub terminals: crate::terminal::Terminals,
    /// The `mod.*` frames the mods engine sends, which every
    /// `GET /events` subscriber of the frame's surface writes; never logged,
    /// never numbered.
    pub mod_frames: tokio::sync::broadcast::Sender<Arc<Value>>,
    /// Turned true to leave the accept loop and run the clean exit path:
    /// by Ctrl+C or a signal (`commands::exit_signal`), or by `POST
    /// /shutdown`, the desktop's graceful quit.
    pub stop: tokio::sync::watch::Sender<bool>,
    /// The phone listener, its pairings and phones.
    pub remote: Arc<crate::remote::Remote>,
    /// Which goals, loops and best of N groups
    /// this server drives now (`goals::Drivers`).
    pub drivers: Arc<crate::goals::Drivers>,
}

/// Builds the shared state, binds the port, writes `serve.json`, and runs
/// until Ctrl+C, deleting `serve.json` on the way out. Blocking: this
/// function owns its own Tokio runtime, since every other `omnix` command is
/// synchronous and only `serve` needs one.
pub fn run(
    home: &Path,
    cfg: Config,
    port_override: Option<u16>,
    mod_dirs: Vec<PathBuf>,
) -> Result<i32> {
    let port = port_override.unwrap_or(cfg.server.port);
    crate::retention::mark_start();
    omnix::run::set_max_parallel_tools(cfg.server.max_parallel_tools);
    omnix::providers::anthropic::set_server_fallbacks(cfg.providers.anthropic.server_fallbacks);
    crate::session::set_resume_warn(cfg.server.resume_warn_mins, cfg.server.resume_warn_tokens);
    cfg.compact.install()?;
    let lock = ServeLock::acquire(home)?;
    let sessions = Sessions::new(home.to_path_buf());
    omnix::process::set_env_allow(cfg.tools.env_allow.clone());
    omnix::conventions::mcp::set_remote_env_allow(cfg.tools.mcp_env_allow.clone());
    omnix::process::set_job_timeout(cfg.tools.job_timeout_secs);
    // A hook child's env scrub notice has no sink of its own.
    {
        let (runs, sessions) = (home.join("runs"), sessions.clone());
        omnix::process::set_notice_sink(Arc::new(move |id, data| {
            turn::record(&runs.join(id), &sessions, id, "error", data)
        }));
    }
    let mod_frames = tokio::sync::broadcast::Sender::new(1024);
    #[cfg(feature = "mods")]
    let mod_ops = start_mods(home, &sessions, mod_dirs, mod_frames.clone());
    #[cfg(not(feature = "mods"))]
    let _ = mod_dirs;
    let providers = registry::build_with(&cfg, stall(&cfg, home, &sessions))?;
    let mut prices = omnix::prices::default_table();
    prices.extend(cfg.prices.clone());
    let router = Router::new(cfg.routes.clone(), cfg.cooldown_secs);
    let origins = cfg.server.origins.clone();
    let remote = Arc::new(crate::remote::Remote::new(home, cfg.server.remote.clone()));
    // A server holds project hooks back until their owner
    // trusts them (`docs/omnix.md` 4.8).
    omnix::conventions::hooks::require_trust();
    let state = Arc::new(ServeState {
        cfg,
        providers: Arc::new(providers),
        router: Arc::new(Mutex::new(router)),
        prices: Arc::new(prices),
        home: home.to_path_buf(),
        // One map with the sessions', so a turn's end answers its waiter.
        bridge_waiters: sessions.bridge_waiters(),
        sessions,
        server_cwd: std::env::current_dir().unwrap_or_else(|_| home.to_path_buf()),
        terminals: crate::terminal::Terminals::new(),
        mod_frames,
        stop: tokio::sync::watch::Sender::new(false),
        remote,
        drivers: Arc::default(),
    });
    #[cfg(feature = "mods")]
    mod_ops.bind(&state);
    let token = Arc::new(generate_token());
    omnix::conventions::hooks::set_prompt_model(prompt_model(
        state.router.clone(),
        state.providers.clone(),
        state.prices.clone(),
    ));
    // Async hooks' ends, rewakes, `agent` and
    // `mcp_tool` hooks run on this server's sessions.
    turn::register_hook_host(Arc::new(turn::ServeHookHost {
        pending: Arc::default(),
        home: state.home.clone(),
        router: state.router.clone(),
        providers: state.providers.clone(),
        prices: state.prices.clone(),
        sessions: state.sessions.clone(),
        server_cwd: state.server_cwd.clone(),
        brain_workspace: state.cfg.brain.workspace.clone(),
    }));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime for omnix serve")?;
    let result = rt.block_on(serve_until_stopped(
        state,
        port,
        token,
        origins,
        home.to_path_buf(),
    ));
    let _ = delete_boot(home);
    turn::unregister_hook_host(home);
    drop(lock);
    result
}

/// Loads the server's mods (`docs/omnix.md` 4.18): `--mod-dir` and
/// `OMNIX_MOD_DIRS` first, hot reloaded, then the user's under
/// `<home>/mods`. Every line the engine reports goes to `serve.log`
/// (stderr) and, while a dev folder is loaded, to the session's transcript
/// as a dim notice line.
/// The calls on `$` only the server answers (`mods_routes::ServeOps`) are
/// bound to its state once it exists.
#[cfg(feature = "mods")]
fn start_mods(
    home: &Path,
    sessions: &Sessions,
    mut dirs: Vec<PathBuf>,
    frames: tokio::sync::broadcast::Sender<Arc<Value>>,
) -> Arc<crate::mods_routes::ServeOps> {
    dirs.extend(omnix::mods::env_mod_dirs());
    let mut config = omnix::mods::Config::new(dirs, Some(home.to_path_buf()));
    let ops = Arc::new(crate::mods_routes::ServeOps::default());
    config.ops = Some(ops.clone());
    config.frames = Some(Arc::new(move |frame: Value| {
        let _ = frames.send(Arc::new(frame));
    }));
    let (runs, sessions) = (home.join("runs"), sessions.clone());
    config.notices = Arc::new(move |n: &omnix::mods::Notice| {
        eprintln!("{}", n.line);
        if n.transcript
            && let Some(id) = &n.session
        {
            turn::record(
                &runs.join(id),
                &sessions,
                id,
                "error",
                json!({"message": n.line, "notice": true, "hook": true, "mod": n.r#mod}),
            );
        }
    });
    omnix::mods::install(home, omnix::mods::Host::start(config));
    ops
}

async fn serve_until_stopped(
    state: Arc<ServeState>,
    port: u16,
    token: Arc<String>,
    origins: Vec<String>,
    home: PathBuf,
) -> Result<i32> {
    // The stop handlers go in before anything that can take time: a signal
    // that lands during the boot below is kept until the accept loop reads
    // it, instead of killing the process before the plugin tasks and the
    // terminals are stopped. The receiver is made first: one subscribed
    // after the stop would never see it, and that holds for the remote
    // listener's receiver too: made here, before the bind, or a signal
    // during the bind is a value it has already seen.
    let stop_rx = state.stop.subscribe();
    let remote_stop = state.stop.subscribe();
    let signalled = crate::commands::exit_signal();
    let stop_tx = state.stop.clone();
    tokio::spawn(async move {
        let _ = signalled.await;
        stop_tx.send_replace(true);
    });
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("bind 127.0.0.1:{port}"))?;
    let addr = listener.local_addr()?;
    // Before `serve.json`, so a listener that cannot
    // start (plain HTTP off a tunnel, a port taken) fails the start.
    state
        .remote
        .boot(addr.port(), token.clone(), remote_stop)
        .await?;
    write_boot(&home, addr.port(), &token)?;
    configure_claude_code_bridge(&state, addr.port(), &token);
    crate::plugins::boot(&state);
    crate::mcp_routes::boot(&state);
    println!("omnix serve listening on {addr}");
    let (swept, left) = state.sessions.sweep_pending();
    if swept + left > 0 {
        println!(
            "omnix serve: removed {swept} leftover folder(s) of deleted sessions, {left} still locked"
        );
    }
    // A hand back that waited on a parked parent when the
    // last server stopped waits again, read back from the logs.
    turn::requeue_handbacks(&state.sessions, &state.home);
    // The goals, loops and best of N groups a
    // previous server left running, read back from each `flags.json`.
    crate::goals::boot(&state);
    // `[server] keep_days` and `keep_bytes` bound `<home>/runs`;
    // after the goals, best of N groups and loops above have registered.
    crate::retention::boot(&state);

    serve_on(listener, state.clone(), token, Arc::new(origins), stop_rx).await;
    // No orphaned shells (`docs/omnix.md` 4.10): a `Ctrl+C` (or, on Unix,
    // the SIGHUP of a closed terminal window or a SIGTERM) kills every
    // still-open terminal's whole process tree before this process exits,
    // and every subscription CLI still running a turn, which sits in its
    // own process group and never saw the terminal's signal. Plugin tasks
    // stop first, so none starts a turn on the way out. SessionEnd fires
    // first of all, while every session's folder and cwd are still there,
    // except the row save, which goes before it: a
    // hook that runs long must never cost the rows when a client's stop
    // budget runs out and it kills the server. A second save after the
    // hooks keeps anything they changed.
    state.sessions.save_rows(Duration::ZERO);
    let ending = state.clone();
    let _ = tokio::task::spawn_blocking(move || end_sessions(&ending)).await;
    state.sessions.save_rows(Duration::ZERO);
    crate::plugins::shutdown();
    state.terminals.close_all();
    omnix::process::stop_all_jobs();
    // No CLI sign in outlives the server.
    crate::account::login::end_all();
    crate::mcp_routes::shutdown(&state);
    for provider in state.providers.values() {
        provider.shutdown();
    }
    Ok(0)
}

/// The permits a connection takes: one of `open` from
/// its accept, then one of `requests` or `streams` once its route is known.
struct Limits {
    open: Arc<Semaphore>,
    requests: Semaphore,
    streams: Semaphore,
}

/// Accepts connections until `stop` turns true, each handled on its own
/// task. The accept never waits on a permit: past `MAX_OPEN` a connection
/// is dropped at once.
async fn serve_on(
    listener: TcpListener,
    state: Arc<ServeState>,
    token: Arc<String>,
    origins: Arc<Vec<String>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let limits = Arc::new(Limits {
        open: Arc::new(Semaphore::new(MAX_OPEN)),
        requests: Semaphore::new(MAX_CONNECTIONS),
        streams: Semaphore::new(MAX_STREAMS),
    });
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let Ok(permit) = limits.open.clone().try_acquire_owned() else { continue };
                let state = state.clone();
                let token = token.clone();
                let origins = origins.clone();
                let limits = limits.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle(stream, state, token, origins, limits).await;
                });
            }
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
            }
        }
    }
}

/// Whether a route holds its connection for long: an event stream, a
/// wait, or a bridge call that waits on a decision.
pub(crate) fn is_long(method: &str, segments: &[&str]) -> bool {
    match method {
        "GET" => matches!(
            segments,
            ["events"] | ["sessions", _, "events" | "wait"] | ["terminals", _, "events"]
        ),
        "POST" => matches!(segments, ["sessions", _, "tool" | "permission"]),
        _ => false,
    }
}

/// Claude Code's SessionEnd, reason `other`, for every session this server
/// ran SessionStart for (`Sessions::prompted_here`) as it shuts down
/// cleanly, all at once, so each hook's own budget is the whole wait.
fn end_sessions(state: &ServeState) {
    let ids: Vec<String> = state
        .sessions
        .list_ids()
        .into_iter()
        .filter(|id| state.sessions.prompted_here(id) && !state.sessions.is_deleted(id))
        .collect();
    std::thread::scope(|scope| {
        for id in &ids {
            scope.spawn(|| turn::session_end(&state.home, &state.server_cwd, id, "other"));
        }
    });
}

/// What answers a `type: prompt` hook on this server: the hook's model
/// when a candidate of the `hooks` route (the `default` one without it)
/// carries it, else that route's cheapest candidate by input plus output
/// price, asked once with no tools and no history.
fn prompt_model(
    router: Arc<Mutex<Router>>,
    providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    prices: Arc<BTreeMap<String, Price>>,
) -> omnix::conventions::hooks::PromptModel {
    use omnix::model::{Block, Message, Request, Role};
    Arc::new(move |call: &omnix::conventions::hooks::PromptCall| {
        let mut candidates = router.lock().unwrap().pick("hooks");
        candidates.retain(|c| providers.contains_key(&c.provider));
        let cost = |model: &str| prices.get(model).map_or(f64::MAX, |p| p.input + p.output);
        candidates.sort_by(|a, b| {
            cost(&a.model)
                .partial_cmp(&cost(&b.model))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let hinted = call.model.as_deref().and_then(|hint| {
            candidates
                .iter()
                .find(|c| c.model == hint || c.model.contains(hint))
        });
        let Some(candidate) = hinted.or(candidates.first()).cloned() else {
            anyhow::bail!("no candidate of the hooks or default route answers a prompt hook");
        };
        let request = Request {
            model: candidate.model.clone(),
            system: call.system.clone(),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text {
                    text: call.prompt.clone(),
                }],
            }],
            effort: candidate.effort.clone(),
            ..Default::default()
        };
        let response = providers[&candidate.provider].complete(&request)?;
        Ok(response
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""))
    })
}

/// The silence watchdog `[server] stall_warn_secs` and `stall_kill_secs`
/// ask for, `None` when both are 0: a CLI turn
/// silent for the first logs `turn.stalled {silent_secs}` to its session
/// (the run's key is the session id) while the turn still runs, and one
/// silent for the second is killed and fails its turn. A session parked on
/// a bridge decision pauses the clock: its CLI waits on the user.
fn stall(cfg: &Config, home: &Path, sessions: &Sessions) -> Option<omnix::process::Stall> {
    let (warn, kill) = (cfg.server.stall_warn_secs, cfg.server.stall_kill_secs);
    if warn == 0 && kill == 0 {
        return None;
    }
    let (runs, parks, sessions) = (home.join("runs"), sessions.clone(), sessions.clone());
    Some(omnix::process::Stall {
        warn: if warn == 0 {
            Duration::MAX
        } else {
            Duration::from_secs(warn)
        },
        kill: (kill > 0).then(|| Duration::from_secs(kill)),
        on_stall: Arc::new(move |key, silent_secs| {
            if let Some(id) = key {
                turn::record(
                    &runs.join(id),
                    &sessions,
                    id,
                    "turn.stalled",
                    serde_json::json!({"silent_secs": silent_secs}),
                );
            }
        }),
        paused: Some(Arc::new(move |id| {
            parks.parked(id).is_some_and(|park| park.bridge)
        })),
    })
}

/// Wires the shared `claude_code` provider to this boot's own port and token
/// (`docs/omnix.md` 4.16), so every session it drives from
/// now on gets `--mcp-config`/`--permission-prompt-tool` pointed at this same
/// server. A no-op when no `claude_code` provider is configured (`omnix
/// setup claude_code` never run) or `current_exe` fails to resolve.
fn configure_claude_code_bridge(state: &Arc<ServeState>, port: u16, token: &str) {
    use omnix::providers::claude_code::ClaudeCodeProvider;
    let Some(provider) = state.providers.get("claude_code") else {
        return;
    };
    let Some(cc) = provider.as_any().downcast_ref::<ClaudeCodeProvider>() else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    cc.configure_bridge(exe, port, token.to_string());
}

pub(crate) struct ParsedRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

pub(crate) enum ParseError {
    TooLarge,
    Malformed,
}

impl ParsedRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The request line, headers up to a blank line, then exactly
/// `Content-Length` body bytes, capped at `MAX_BODY`. One request per
/// connection: no chunked encoding, no keep-alive. Any byte stream, so
/// the remote listener's TLS front (`remote.rs`) reads with it too.
pub(crate) async fn read_request<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<ParsedRequest, ParseError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let header_end = loop {
        if buf.len() > MAX_BODY {
            return Err(ParseError::TooLarge);
        }
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| ParseError::Malformed)?;
        if n == 0 {
            return Err(ParseError::Malformed);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| ParseError::Malformed)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(ParseError::Malformed)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(ParseError::Malformed)?.to_string();
    let path = parts.next().ok_or(ParseError::Malformed)?.to_string();
    let cap = if method.eq_ignore_ascii_case("POST") && path.ends_with("/turns") {
        MAX_TURN_BODY
    } else {
        MAX_BODY
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let content_length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    if content_length > cap {
        return Err(ParseError::TooLarge);
    }
    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        if body.len() > cap {
            return Err(ParseError::TooLarge);
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| ParseError::Malformed)?;
        if n == 0 {
            return Err(ParseError::Malformed);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok(ParsedRequest {
        method,
        path,
        headers,
        body,
    })
}

pub(crate) struct SimpleResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl SimpleResponse {
    pub(crate) fn json(status: u16, value: Value) -> SimpleResponse {
        SimpleResponse {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&value).unwrap_or_default(),
        }
    }

    pub(crate) fn status_only(status: u16) -> SimpleResponse {
        SimpleResponse {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub(crate) fn write_to(&self, out: &mut Vec<u8>) {
        let reason = reason_phrase(self.status);
        out.extend_from_slice(format!("HTTP/1.1 {} {reason}\r\n", self.status).as_bytes());
        for (k, v) in &self.headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        out.extend_from_slice(b"Connection: close\r\n\r\n");
        out.extend_from_slice(&self.body);
    }
}

/// Why a connection is refused before its request is read (Windows: its
/// client end is a confined command, in a confined Job Object or under the
/// restricted token, or the server could not tell which process it is);
/// `None` lets it through. On Linux and macOS nothing is refused here: a
/// confined command keeps the network in workspace-write mode, and the
/// fence is that the sandbox hides `serve.json` from it (`Policy::hidden`,
/// `session.rs`'s `sandbox_policy_in`), so it never holds the token. On
/// Windows the restricted token confines writes only, so a confined command
/// can read `serve.json`, and this check is the only fence.
async fn confined_peer(stream: &TcpStream) -> Option<String> {
    #[cfg(windows)]
    {
        let (Ok(server), Ok(client)) = (stream.local_addr(), stream.peer_addr()) else {
            return Some(UNIDENTIFIED.to_string());
        };
        let found = tokio::task::spawn_blocking(move || {
            omnix::tools::sandbox::windows::confined_peer(server, client)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        refusal(found)
    }
    #[cfg(not(windows))]
    {
        let _ = stream;
        None
    }
}

/// The refusal for a peer lookup's answer: a confined command, or a caller
/// the server could not identify (it fails closed).
#[cfg_attr(not(windows), allow(dead_code))]
fn refusal(found: Result<bool, String>) -> Option<String> {
    match found {
        Ok(false) => None,
        Ok(true) => Some("a sandboxed command may not call the Omnix server".to_string()),
        Err(e) => Some(format!("{UNIDENTIFIED} ({e})")),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
const UNIDENTIFIED: &str = "the server could not tell which process is calling, so it refused";

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn add_cors(resp: &mut SimpleResponse, origin: &str) {
    resp.headers
        .push(("Access-Control-Allow-Origin".into(), origin.to_string()));
}

/// `respond` for a refusal decided before the request was read. Closing
/// before a slow client's request arrives makes that request meet a closed
/// socket, and the reset it draws can discard the answer unread (curl's
/// exit 56 on Windows). So the request head alone is read and dropped
/// (`REFUSAL_HEAD_BYTES`, `REFUSAL_HEAD_WAIT`), never its body; the answer
/// is written (`Connection: close`) and the write side shut; then whatever
/// arrives within `REFUSAL_LINGER` is read through one 4 KiB buffer and
/// dropped, never kept, before the close. A refused peer holds its
/// connection for under two seconds whatever it sends or declares. A peer
/// still sending when the linger ends (a body larger than it can send in
/// half a second) may still see a reset in place of the answer.
async fn refuse_unread(stream: &mut TcpStream, resp: SimpleResponse) {
    let mut chunk = [0u8; 4096];
    let mut head = Vec::new();
    let _ = tokio::time::timeout(REFUSAL_HEAD_WAIT, async {
        while head.len() < REFUSAL_HEAD_BYTES && find(&head, b"\r\n\r\n").is_none() {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    let mut out = Vec::new();
    resp.write_to(&mut out);
    let _ = stream.write_all(&out).await;
    let _ = stream.shutdown().await;
    let _ = tokio::time::timeout(REFUSAL_LINGER, async {
        while let Ok(1..) = stream.read(&mut chunk).await {}
    })
    .await;
}

async fn respond(stream: &mut TcpStream, resp: SimpleResponse) {
    let mut out = Vec::new();
    resp.write_to(&mut out);
    let _ = stream.write_all(&out).await;
    let _ = stream.shutdown().await;
}

async fn handle(
    mut stream: TcpStream,
    state: Arc<ServeState>,
    token: Arc<String>,
    origins: Arc<Vec<String>>,
    limits: Arc<Limits>,
) {
    // A command under the restricted token never drives
    // this server, whatever token it read; a caller the server cannot
    // identify is refused too, never let through.
    if let Some(refusal) = confined_peer(&stream).await {
        refuse_unread(
            &mut stream,
            SimpleResponse::json(403, json!({"error": refusal})),
        )
        .await;
        return;
    }

    let req = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Err(_) => return,
        Ok(Ok(r)) => r,
        Ok(Err(ParseError::TooLarge)) => {
            respond(
                &mut stream,
                SimpleResponse::json(413, json!({"error": "body too large"})),
            )
            .await;
            return;
        }
        Ok(Err(ParseError::Malformed)) => return,
    };

    let origin = req.header("origin").map(str::to_string);
    let cors_ok = origin
        .as_deref()
        .is_some_and(|o| o != "null" && origins.iter().any(|a| a == o));
    if origin.is_some() && !cors_ok {
        respond(
            &mut stream,
            SimpleResponse::json(403, json!({"error": "origin not allowed"})),
        )
        .await;
        return;
    }

    // A CORS preflight, answered on every route the same way (the browser
    // pane's own origin cannot fetch live data from a page origin without
    // one): 204 with the allow
    // headers when the origin already cleared the check above, no body, and
    // no bearer token required, since a preflight carries none.
    if req.method.eq_ignore_ascii_case("OPTIONS") {
        let mut resp = SimpleResponse::status_only(204);
        if cors_ok {
            add_cors(&mut resp, origin.as_deref().unwrap());
            resp.headers.push((
                "Access-Control-Allow-Methods".into(),
                "GET, POST, DELETE, OPTIONS".into(),
            ));
            resp.headers.push((
                "Access-Control-Allow-Headers".into(),
                "Content-Type, Authorization".into(),
            ));
        }
        respond(&mut stream, resp).await;
        return;
    }

    if req.method.eq_ignore_ascii_case("GET") && req.path == "/health" {
        let mut resp = SimpleResponse::json(
            200,
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "commit": env!("OMNIX_GIT_SHA"),
                "providers": state.providers.keys().collect::<Vec<_>>(),
                "sessions": state.sessions_open(),
            }),
        );
        if cors_ok {
            add_cors(&mut resp, origin.as_deref().unwrap());
        }
        respond(&mut stream, resp).await;
        return;
    }

    let given = req
        .header("authorization")
        .and_then(|h| h.strip_prefix("Bearer "));
    let authorized = given.is_some_and(|g| constant_time_eq(g.as_bytes(), token.as_bytes()));
    if !authorized {
        respond(&mut stream, SimpleResponse::status_only(401)).await;
        return;
    }

    let method = req.method.to_ascii_uppercase();
    let (path_only, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
    let segments: Vec<&str> = path_only
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    // A request the phone listener forwarded names
    // its phone, whose scope decides here as it did at the front; the
    // loopback token alone is the desktop's.
    let principal = state
        .remote
        .principal(req.header(crate::remote::PHONE_HEADER));
    if let Some(refusal) = crate::remote::refuse(&principal, &method, &segments) {
        respond(&mut stream, refusal).await;
        return;
    }

    // The desktop's graceful quit. Only a local
    // process holding the token, never a page, whatever its origin; the
    // reply goes out before the accept loop stops and the exit path runs.
    if method == "POST" && segments.as_slice() == ["shutdown"] {
        let resp = if origin.is_some() {
            SimpleResponse::json(403, json!({"error": "shutdown takes no origin"}))
        } else {
            state.stop.send_replace(true);
            SimpleResponse::json(202, json!({"stopping": true}))
        };
        respond(&mut stream, resp).await;
        return;
    }

    // A stream takes one of its own permits, never one a request needs.
    let _permit = if is_long(&method, &segments) {
        match limits.streams.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                let error = json!({"error": "too many open streams"});
                respond(&mut stream, SimpleResponse::json(503, error)).await;
                return;
            }
        }
    } else {
        match limits.requests.acquire().await {
            Ok(permit) => permit,
            Err(_) => return,
        }
    };

    if method == "GET" && segments.as_slice() == ["events"] {
        serve_firehose(stream, state, query, &principal).await;
        return;
    }

    if method == "GET" && matches!(segments.as_slice(), ["sessions", _, "events"]) {
        let resume = resume_point(req.header("last-event-id"), query);
        serve_events(stream, state, segments[1].to_string(), resume).await;
        return;
    }

    if method == "GET" && matches!(segments.as_slice(), ["sessions", _, "wait"]) {
        serve_wait(stream, state, segments[1].to_string(), query).await;
        return;
    }

    // The terminal pane's own output stream, one per
    // open pty, same SSE transport as every other stream this server
    // writes (`docs/omnix.md` 4.10's terminal section).
    if method == "GET" && matches!(segments.as_slice(), ["terminals", _, "events"]) {
        serve_terminal_events(stream, state, segments[1].to_string()).await;
        return;
    }

    if method == "GET" && segments.as_slice() == ["launch-config"] {
        let mut resp = serve_launch_config(query);
        if cors_ok {
            add_cors(&mut resp, origin.as_deref().unwrap());
        }
        respond(&mut stream, resp).await;
        return;
    }

    let mut resp = if segments.first() == Some(&"plugins") {
        plugin_route(&req, &method, &segments, query).await
    } else if segments.first() == Some(&"remote") {
        crate::remote::route(&state.remote, &req, &method, &segments).await
    } else if let Some((status, body)) =
        crate::mods_routes::route(&state, &method, &segments, &req.body).await
    {
        SimpleResponse::json(status, body)
    } else {
        route(&req, &method, &segments, &state, &principal).await
    };
    if cors_ok {
        add_cors(&mut resp, origin.as_deref().unwrap());
    }
    respond(&mut stream, resp).await;
}

impl ServeState {
    fn sessions_open(&self) -> usize {
        let dir = self.home.join("runs");
        std::fs::read_dir(&dir)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .filter(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        !name.starts_with(crate::rowcache::INDEX_FILE)
                            && name != crate::search::INDEX_DIR
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}

/// The effort values a candidate's provider accepts, for `GET /routes`'
/// picker (`docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row).
/// `anthropic` and `openai` are the values each provider's own wire code
/// (`crates/omnix/src/providers/{anthropic,openai}.rs`) forwards into the
/// request unvalidated, so the list here is Claude's and OpenAI's own
/// documented `effort`/`reasoning.effort` levels, not a client-side guess.
/// `claude_code`'s list is `claude --help`'s `--effort` line, Claude Code
/// CLI 2.1.274. `local` and any other provider id take none.
/// The mode strings `POST /sessions/{id}/turns`' `mode` field accepts,
/// besides the desktop's own `ask` alias for `default`
/// (`crates/omnix/src/conventions/permissions.rs`'s `Rules::default_decision`
/// doc table, `docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row). Matches the
/// internal mode strings `parse_omnix_mode` in
/// `crates/omnix/src/providers/claude_code.rs` already knows, so a mode this
/// server accepts is never one that provider silently falls back from.
const KNOWN_MODES: &[&str] = &[
    "default",
    "plan",
    "acceptEdits",
    "dontAsk",
    "bypassPermissions",
    "auto",
];

pub(crate) fn efforts_for(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &["low", "medium", "high"],
        "openai" => &["low", "medium", "high"],
        "claude_code" => &["low", "medium", "high", "xhigh", "max"],
        "deepseek" => omnix::providers::deepseek::EFFORTS,
        _ => &[],
    }
}

/// The catalog of every provider `route`'s candidates use, providers in
/// candidate order: `GET /routes`' `models`, and the models
/// a turn's `model` may name besides the candidates.
pub(crate) fn route_models(
    route: &omnix::router::Route,
    prices: &BTreeMap<String, Price>,
    local: &[String],
) -> Vec<omnix::providers::catalog::Entry> {
    let mut providers: Vec<&str> = Vec::new();
    for c in &route.candidates {
        if !providers.contains(&c.provider.as_str()) {
            providers.push(&c.provider);
        }
    }
    providers
        .into_iter()
        .flat_map(|p| omnix::providers::catalog::models(p, prices, local))
        .collect()
}

/// A candidate's `efforts`: its model's own catalog list, else its
/// provider's (`efforts_for`).
pub(crate) fn candidate_efforts(provider: &str, model: &str, local: &[String]) -> Vec<String> {
    // A Claude alias (`haiku`) takes its id's levels.
    let model = match provider {
        "claude_code" | "anthropic" => {
            omnix::providers::catalog::id_for_alias(model).unwrap_or(model)
        }
        _ => model,
    };
    omnix::providers::catalog::efforts(provider, model, local).unwrap_or_else(|| {
        efforts_for(provider)
            .iter()
            .map(|e| e.to_string())
            .collect()
    })
}

pub(crate) async fn route(
    req: &ParsedRequest,
    method: &str,
    segments: &[&str],
    state: &Arc<ServeState>,
    principal: &crate::remote::Principal,
) -> SimpleResponse {
    // A deleted session is absent on every route, even while a forced
    // delete's turn is still unwinding and may briefly write its folder,
    // and so is any id that is not a run folder's exact name.
    if let ["sessions", id, ..] = segments
        && (state.sessions.is_deleted(id) || !is_run_folder(&state.home, id))
    {
        return SimpleResponse::status_only(404);
    }
    match (method, segments) {
        // How each provider is signed in, asked of its own CLI
        // off the async runtime, since a CLI can take seconds to answer.
        ("GET", ["account"]) => {
            let state = state.clone();
            let registered: Vec<String> = state.providers.keys().cloned().collect();
            // The config on disk, as `GET /doctor` reads it.
            match tokio::task::spawn_blocking(move || {
                crate::account::providers(&live_config(&state), &registered)
            })
            .await
            {
                Ok(providers) => SimpleResponse::json(200, json!({"providers": providers})),
                Err(_) => SimpleResponse::json(500, json!({"error": "account lookup failed"})),
            }
        }
        // A sign in to a subscription CLI, run on its own
        // thread (`account::login`), read back by polling.
        ("POST", ["login", "claude_code", "token"]) => {
            let (state, body) = (state.clone(), req.body.clone());
            blocking(move || {
                crate::account::login::store_token(&state.home, &live_config(&state), &body)
            })
            .await
        }
        ("POST", ["login", id, "cancel"]) => answer(crate::account::login::cancel(id)),
        ("POST", ["login", id, "code"]) => answer(crate::account::login::code(id, &req.body)),
        ("POST", ["login", id, "terminal"]) => answer(crate::account::login::terminal(id)),
        ("POST", ["login", provider]) => answer(crate::account::login::start(
            provider,
            crate::account::login::cli_for(&live_config(state), provider),
            crate::account::login::Timing::REAL,
        )),
        ("GET", ["login", id]) => answer(crate::account::login::view(id)),
        ("POST", ["logout", provider]) => {
            let (state, provider) = (state.clone(), provider.to_string());
            blocking(move || {
                crate::account::login::logout(&state.home, &live_config(&state), &provider)
            })
            .await
        }
        // The candidates of every route, flattened; config only.
        ("GET", ["models"]) => {
            let local = crate::probe::cached_local_models(&state.home);
            let rows = crate::models::rows(&state.cfg, &state.prices, &local, None);
            SimpleResponse::json(
                200,
                json!(
                    rows.iter()
                        .map(crate::models::Row::to_json)
                        .collect::<Vec<_>>()
                ),
            )
        }
        ("GET", ["routes"]) => {
            let local = crate::probe::cached_local_models(&state.home);
            let router = state.router.lock().unwrap();
            let table: Vec<Value> = state
                .cfg
                .routes
                .iter()
                .map(|(capability, route)| {
                    json!({
                        "capability": capability,
                        "candidates": route.candidates.iter().map(|c| json!({
                            "provider": c.provider,
                            "model": c.model,
                            "effort": c.effort,
                            "efforts": candidate_efforts(&c.provider, &c.model, &local),
                            "cooldown": if router.cooldown.is_parked(c) { "parked" } else { "ok" },
                            "price": state.prices.get(&c.model),
                        })).collect::<Vec<_>>(),
                        "models": route_models(route, &state.prices, &local),
                        "floor": route.floor,
                    })
                })
                .collect();
            SimpleResponse::json(200, json!(table))
        }
        ("GET", ["presets"]) => {
            let presets: Vec<Value> = sorted_presets(&state.cfg.presets)
                .into_iter()
                .map(|(name, p)| {
                    json!({"name": name, "model": p.model, "effort": p.effort, "capability": p.capability})
                })
                .collect();
            SimpleResponse::json(200, json!({"presets": presets}))
        }
        ("POST", ["sessions"]) => {
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(capability) = body.get("capability").and_then(Value::as_str) else {
                return SimpleResponse::json(400, json!({"error": "capability is required"}));
            };
            // `cwd` (the `LocalTools` root) and `tools` (only `run_command`
            // matters) are recorded as a log item rather than added to
            // `log::write_header`'s fixed fields, since that function is
            // also called by `apps/omnix/src/commands.rs` with no such
            // fields to give it.
            let cwd = body.get("cwd").and_then(Value::as_str);
            let tools: Vec<&str> = body
                .get("tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            // A phone opens a session only where one
            // already is (or the server's own folder), and never names tools.
            if let Some(error) = crate::remote::refuse_new_session(
                principal,
                cwd,
                body.get("tools").is_some(),
                &state.server_cwd,
                &state.sessions.list_rows(),
            ) {
                return SimpleResponse::json(403, json!({"error": error}));
            }
            // A session in a git worktree of its
            // own (`worktrees::create`).
            let worktree = match body.get("worktree") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return SimpleResponse::json(
                        400,
                        json!({"error": "worktree must be a boolean"}),
                    );
                }
            };
            if worktree {
                return crate::worktrees::create_session(state, capability, cwd, &tools);
            }
            // A client creates only a top level session; a spawned child
            // (`kind: "agent"`, `parent` set) only ever comes from
            // `turn.rs`'s `AppSpawner`, through `Sessions::create_session`
            // directly (`docs/omnix.md` 4.16).
            match state
                .sessions
                .create_session(capability, cwd, &tools, None, "session", None, None)
            {
                Ok(id) => SimpleResponse::json(200, json!({"id": id})),
                Err(_) => SimpleResponse::json(500, json!({"error": "could not create session"})),
            }
        }
        ("GET", ["trust"]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            match parse_query(query).get("cwd") {
                None => {
                    SimpleResponse::json(200, omnix::conventions::hooks::trust_store(&state.home))
                }
                Some(cwd) => SimpleResponse::json(200, trust_of(&state.home, Path::new(cwd))),
            }
        }
        ("POST", ["trust"]) => post_trust(&state.home, &req.body),
        (_, ["mcp", ..]) => {
            blocking(crate::mcp_routes::route(state, method, segments, &req.path)).await
        }
        // The routes the desktop's Settings page
        // reads (`desk.rs`), the slow ones off the async runtime.
        ("GET", ["docs"]) => answer(crate::desk::docs()),
        ("GET", ["settings"]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            match parse_query(query).get("cwd") {
                None => SimpleResponse::json(400, json!({"error": "cwd is required"})),
                Some(cwd) => answer(crate::desk::settings_levels(
                    Path::new(cwd),
                    &turn::user_home(),
                    &state.home,
                    &omnix::conventions::settings::managed_path(),
                )),
            }
        }
        ("GET", ["doctor"]) => {
            let state = state.clone();
            let registered: Vec<String> = state.providers.keys().cloned().collect();
            // Seeds the live claude environment, as
            // `GET /account` does, so the Providers pane is never behind.
            blocking(move || {
                live_config(&state);
                let (status, mut body) = crate::desk::doctor(&state.home, &registered);
                // The last run folder sweep, the
                // record the terminal row prints; null until one ran.
                if status == 200 {
                    body["retention"] = crate::retention::last(&state.home).unwrap_or(Value::Null);
                }
                (status, body)
            })
            .await
        }
        ("POST", ["doctor", "probe"]) => {
            let (home, body) = (state.home.clone(), req.body.clone());
            blocking(move || crate::desk::probe(&home, &body)).await
        }
        // The idle compaction switch.
        ("POST", ["settings", "compact"]) => {
            let (home, body) = (state.home.clone(), req.body.clone());
            blocking(move || crate::desk::set_compact(&home, &body)).await
        }
        // The ten reusable prompt slots.
        ("GET", ["slots"]) => {
            let home = state.home.clone();
            blocking(move || get_slots(&home)).await
        }
        ("PUT", ["slots", n]) => {
            let (home, n, body) = (state.home.clone(), n.to_string(), req.body.clone());
            blocking(move || put_slot(&home, &n, &body)).await
        }
        ("DELETE", ["slots", n]) => {
            let (home, n) = (state.home.clone(), n.to_string());
            blocking(move || delete_slot(&home, &n)).await
        }
        ("POST", ["setup", "key"]) => {
            crate::account::invalidate();
            let registered: Vec<String> = state.providers.keys().cloned().collect();
            let body = req.body.clone();
            blocking(move || crate::desk::setup_key(&body, &registered, &crate::keys::store)).await
        }
        ("POST", ["setup", "dictation"]) => {
            let (home, body) = (state.home.clone(), req.body.clone());
            blocking(move || crate::desk::setup_dictation(&home, &body)).await
        }
        ("POST", ["dictation", "test"]) => {
            let (home, body) = (state.home.clone(), req.body.clone());
            blocking(move || crate::desk::dictation_test(&home, &body)).await
        }
        // The archived rows apart, search, flags, read
        // state, the usage limit wait and usage attribution.
        ("GET", ["sessions"]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            sessions_answer(crate::session::list_route(
                &state.sessions,
                &parse_query(query),
            ))
        }
        ("GET", ["search"]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            let (sessions, runs, params) = (
                state.sessions.clone(),
                state.home.join("runs"),
                parse_query(query),
            );
            blocking(move || crate::search::route(&sessions, &runs, &params)).await
        }
        (
            "POST",
            [
                "sessions",
                id,
                verb @ ("archive" | "unarchive" | "pin" | "unpin"),
            ],
        ) => sessions_answer(crate::session::flag_route(&state.sessions, id, verb)),
        ("POST", ["sessions", id, "read"]) => {
            sessions_answer(crate::session::read_route(&state.sessions, id, &req.body))
        }
        ("POST", ["sessions", id, "continue"]) => {
            sessions_answer(crate::session::continue_route(&state.sessions, id))
        }
        ("GET", ["sessions", id, "usage"]) => {
            let (sessions, runs, id) = (
                state.sessions.clone(),
                state.home.join("runs"),
                id.to_string(),
            );
            blocking(move || crate::usage::route(&sessions, &runs, &id)).await
        }
        ("GET", ["sessions", id]) => {
            state.sessions.reopen(id);
            let dir = state.home.join("runs").join(id);
            match log::read_coalesced(&dir) {
                Ok(items) => SimpleResponse::json(200, json!(items)),
                Err(_) => SimpleResponse::status_only(404),
            }
        }
        ("GET", ["sessions", id, "log"]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            serve_log_page(state, id, query)
        }
        ("GET", ["sessions", id, "attachments", file]) => serve_attachment(state, id, file),
        ("POST", ["sessions", id, "rename"]) => {
            if !session_exists(state, id) {
                return SimpleResponse::status_only(404);
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(title) = body.get("title").and_then(Value::as_str).map(str::trim) else {
                return SimpleResponse::json(400, json!({"error": "title is required"}));
            };
            if let Err(e) = check_title(title) {
                return SimpleResponse::json(400, json!({"error": e}));
            }
            match state.sessions.rename(id, title) {
                Ok(()) => SimpleResponse::json(200, json!({"id": id, "title": title})),
                // A delete that landed since the existence check above.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        || state.sessions.is_deleted(id) =>
                {
                    SimpleResponse::status_only(404)
                }
                Err(e) => SimpleResponse::json(500, json!({"error": format!("rename: {e}")})),
            }
        }
        // The session's own mode, held by the server and
        // kept beside its log (`Sessions::set_sandbox`).
        ("POST", ["sessions", id, "sandbox"]) => {
            if !session_exists(state, id) {
                return SimpleResponse::status_only(404);
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(mode) = body
                .get("mode")
                .and_then(Value::as_str)
                .and_then(omnix::tools::sandbox::Mode::parse)
            else {
                return SimpleResponse::json(
                    400,
                    json!({"error": "mode must be read-only, workspace-write or unconfined"}),
                );
            };
            match state.sessions.set_sandbox(id, mode) {
                Ok(()) => {
                    state.sessions.notify(id);
                    let row = state.sessions.row(id).unwrap_or_default();
                    SimpleResponse::json(200, json!({"id": id, "sandbox": row["sandbox"]}))
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        || state.sessions.is_deleted(id) =>
                {
                    SimpleResponse::status_only(404)
                }
                Err(e) => SimpleResponse::json(500, json!({"error": format!("sandbox: {e}")})),
            }
        }
        ("POST", ["sessions", id, "fork"]) => {
            // An empty body forks the whole log, the same as `{}`.
            let body: Value = if req.body.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(body @ Value::Object(_)) => body,
                    Ok(_) => {
                        return SimpleResponse::json(
                            400,
                            json!({"error": "the body must be a JSON object"}),
                        );
                    }
                    Err(_) => return SimpleResponse::json(400, json!({"error": "bad json"})),
                }
            };
            let at_item = match body.get("at_item") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_u64() {
                    Some(n) => Some(n),
                    None => {
                        return SimpleResponse::json(
                            400,
                            json!({"error": "at_item must be a log index"}),
                        );
                    }
                },
            };
            // Copying a long log and its attachments is blocking work, kept
            // off the async workers as a delete's folder removal is.
            let (sessions, source) = (state.sessions.clone(), id.to_string());
            let forked = tokio::task::spawn_blocking(move || sessions.fork(&source, at_item)).await;
            match forked.unwrap_or_else(|e| Err(ForkError::Io(e.to_string()))) {
                Ok(fork) => SimpleResponse::json(200, json!({"id": fork})),
                Err(ForkError::NotFound) => SimpleResponse::status_only(404),
                Err(ForkError::BadIndex(e)) => SimpleResponse::json(400, json!({"error": e})),
                Err(ForkError::Running) => SimpleResponse::json(
                    409,
                    json!({"error": "a turn is running; wait for it to end, or fork from an earlier message"}),
                ),
                Err(ForkError::Io(e)) => {
                    SimpleResponse::json(500, json!({"error": format!("fork: {e}")}))
                }
            }
        }
        ("DELETE", ["sessions", id]) => {
            let (_, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            let force = parse_query(query).get("force").is_some_and(|v| v == "1");
            let discard = parse_query(query).get("discard").is_some_and(|v| v == "1");
            delete_session_with(state.clone(), id.to_string(), force, discard).await
        }
        // An unknown session is a 404 on every
        // route here.
        (
            "POST",
            [
                "sessions",
                id,
                "worktree" | "best-of" | "goal" | "loops",
                ..,
            ],
        )
        | ("DELETE", ["sessions", id, "goal" | "loops", ..])
        | ("GET", ["sessions", id, "loops"])
            if !session_exists(state, id) =>
        {
            SimpleResponse::status_only(404)
        }
        ("POST", ["sessions", id, "worktree", "apply"]) => {
            crate::worktrees::apply_route(state, id, &req.body).await
        }
        ("POST", ["sessions", id, "best-of"]) => {
            crate::worktrees::best_of_route(state, id, &req.body, principal).await
        }
        // A goal's first round starts through `start_turn_marked`, whose own
        // cancel gives an idle pass's hold away.
        ("POST", ["sessions", id, "goal"]) => {
            crate::goals::post_route(state, id, &req.body, principal)
        }
        ("DELETE", ["sessions", id, "goal"]) => crate::goals::delete_route(state, id),
        ("POST", ["sessions", id, "loops"]) => {
            crate::loops::post_route(state, id, &req.body, principal)
        }
        ("GET", ["sessions", id, "loops"]) => crate::loops::list_route(state, id),
        ("DELETE", ["sessions", id, "loops", loop_id]) => {
            crate::loops::delete_route(state, id, loop_id)
        }
        ("POST", ["sessions", id, "turns"]) => {
            // Checked again in `start_turn`, which the plugin host also
            // calls; here it answers an absent session 404 before its body
            // is parsed, so bad JSON sent to one is a 404, never a 400.
            let dir = state.home.join("runs").join(id);
            if !dir.join(log::FILE_NAME).is_file() {
                return SimpleResponse::status_only(404);
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(text) = body.get("text").and_then(Value::as_str).map(str::to_string) else {
                return SimpleResponse::json(400, json!({"error": "text is required"}));
            };
            // A candidate's own model id, pinning this turn to it
            // (`docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row);
            // validated below, once this session's capability is known, so
            // a foreign model never reaches a provider.
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let provider = body
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string);
            let effort = body
                .get("effort")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mode = body.get("mode").and_then(Value::as_str).map(str::to_string);
            let (model, effort) = match resolve_preset(state, &dir, &body, model, effort) {
                Ok(pair) => pair,
                Err(e) => return SimpleResponse::json(400, json!({"error": e})),
            };
            let uploads = match parse_attachments(&body) {
                Ok(u) => u,
                Err(e) => return SimpleResponse::json(400, json!({"error": e})),
            };
            let opts = TurnOptions {
                model,
                provider,
                effort,
                mode,
            };
            // A client posting the moment it sees the last `turn.done`
            // lands before that turn's thread ended it: wait for the end.
            await_turn_end(state, id).await;
            match start_turn(state, id, text, opts, uploads, None, principal) {
                Ok(turn_id) => SimpleResponse::json(202, json!({"turn": turn_id})),
                Err((status, None)) => SimpleResponse::status_only(status),
                Err((status, Some(e))) => SimpleResponse::json(status, json!({"error": e})),
            }
        }
        ("POST", ["sessions", id, "decisions"]) => {
            let dir = state.home.join("runs").join(id);
            if log::read(&dir).is_err() {
                return SimpleResponse::status_only(404);
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(tool_call_id) = body.get("tool_call_id").and_then(Value::as_str) else {
                return SimpleResponse::json(400, json!({"error": "tool_call_id is required"}));
            };
            // `turn` is accepted and ignored: the terminal client sends it
            // empty (`docs/omnix.md` 4.10), and a session
            // only ever has one parked call at a time, so `tool_call_id`
            // alone already identifies which one this decision answers.
            decide(
                state,
                id,
                Decide {
                    tool_call_id: tool_call_id.to_string(),
                    allow: body.get("allow").and_then(Value::as_bool).unwrap_or(false),
                    remember: body
                        .get("remember")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    note: body.get("note").and_then(Value::as_str).map(str::to_string),
                    decided_by: None,
                    open: None,
                },
            )
            .await
        }
        ("POST", ["sessions", id, "tool"]) => {
            if !state.sessions.is_running(id) {
                return SimpleResponse::json(
                    409,
                    json!({"error": "this session's turn is not running"}),
                );
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(name) = body.get("name").and_then(Value::as_str) else {
                return SimpleResponse::json(400, json!({"error": "name is required"}));
            };
            let input = body.get("input").cloned().unwrap_or(json!({}));
            let tool_call_id = ids::new_run_id();
            let rx = register_bridge_waiter(state, &tool_call_id);
            let ctx = bridge_ctx(state, id);
            // The tool (a command, a plugin's call_tool) may block, so it runs
            // off the async workers, as plugin_route does.
            let (call_id, name) = (tool_call_id.clone(), name.to_string());
            let ran = tokio::task::spawn_blocking(move || {
                turn::bridge_tool_call(&ctx, &call_id, &name, &input)
            })
            .await;
            let Ok(outcome) = ran else {
                state.bridge_waiters.lock().unwrap().remove(&tool_call_id);
                return SimpleResponse::json(500, json!({"error": "the tool call panicked"}));
            };
            match outcome {
                turn::BridgeCallOutcome::Done { content, is_error } => {
                    state.bridge_waiters.lock().unwrap().remove(&tool_call_id);
                    SimpleResponse::json(200, json!({"content": content, "is_error": is_error}))
                }
                turn::BridgeCallOutcome::Parked => {
                    SimpleResponse::json(200, wait_bridge(state, id, &tool_call_id, rx).await)
                }
            }
        }
        ("POST", ["sessions", id, "permission"]) => {
            if !state.sessions.is_running(id) {
                return SimpleResponse::json(
                    409,
                    json!({"error": "this session's turn is not running"}),
                );
            }
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(tool) = body.get("tool").and_then(Value::as_str) else {
                return SimpleResponse::json(400, json!({"error": "tool is required"}));
            };
            let input = body.get("input").cloned().unwrap_or(json!({}));
            // The CLI's own tool use id when the bridge forwarded it, so the
            // approval card and the delegated row share one id; a fresh id
            // only for a caller that sent none.
            let tool_call_id = body
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(ids::new_run_id);
            let rx = register_bridge_waiter(state, &tool_call_id);
            let ctx = bridge_ctx(state, id);
            match turn::bridge_permission_decide(&ctx, &tool_call_id, tool, &input) {
                turn::BridgePermissionOutcome::Allow => {
                    state.bridge_waiters.lock().unwrap().remove(&tool_call_id);
                    SimpleResponse::json(200, json!({"allow": true}))
                }
                turn::BridgePermissionOutcome::Deny(reason) => {
                    state.bridge_waiters.lock().unwrap().remove(&tool_call_id);
                    SimpleResponse::json(200, json!({"allow": false, "reason": reason}))
                }
                turn::BridgePermissionOutcome::Parked => {
                    SimpleResponse::json(200, wait_bridge(state, id, &tool_call_id, rx).await)
                }
            }
        }
        ("POST", ["sessions", id, "abort"]) => match abort_turn(state, id) {
            true => SimpleResponse::status_only(204),
            false => SimpleResponse::status_only(404),
        },
        // A user message for the turn in flight, taken at its next
        // model step boundary (`run.rs`'s `RunLog::with_steers`) or, on a
        // CLI route or past its last step, run as the next turn when it
        // ends (`Sessions::finish_or_next_steer`).
        ("POST", ["sessions", id, "steer"]) => {
            if !session_exists(state, id) {
                return SimpleResponse::status_only(404);
            }
            cancel_idle_pass(&state.sessions, id);
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(text) = body
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
            else {
                return SimpleResponse::json(400, json!({"error": "text is required"}));
            };
            let expected = match body.get("expected_turn") {
                None | Some(Value::Null) => None,
                Some(Value::String(turn)) => Some(turn.as_str()),
                Some(_) => {
                    return SimpleResponse::json(
                        400,
                        json!({"error": "expected_turn must be a string"}),
                    );
                }
            };
            // A steer runs under the running turn's
            // mode, its pin or else the session's resolved one.
            let running_mode = state.sessions.turn_pin(id).mode.unwrap_or_else(|| {
                state
                    .sessions
                    .row(id)
                    .and_then(|r| r["mode"].as_str().map(str::to_string))
                    .unwrap_or_else(|| "default".into())
            });
            if let Some(error) = crate::remote::refuse_steer(principal, &running_mode) {
                return SimpleResponse::json(403, json!({"error": error}));
            }
            // `effort` raises the rest of the turn.
            let raise = match steer_effort_field(state, id, &body) {
                Ok(raise) => raise,
                Err(e) => return SimpleResponse::json(400, json!({"error": e})),
            };
            // The raise and the queueing share one lock, so the request that
            // carries this text already runs at the level.
            let steer = omnix::model::Steer::user(text);
            // A CLI route logs no notice of its own: the clients say the
            // running turn keeps its effort, and a notice written after the
            // lock could land after a Stop's `turn.done`.
            let queued = match &raise {
                Some((running, level)) => state
                    .sessions
                    .steer_raising(id, steer, expected, (level, running.effort.as_deref()))
                    .map(|_| ()),
                None => state.sessions.steer(id, steer, expected),
            };
            match queued {
                Ok(()) => SimpleResponse::status_only(202),
                Err(reason) => SimpleResponse::json(409, json!({"error": reason})),
            }
        }
        // A `!` line the terminal ran in the
        // session's pty, logged as its `shell` item (`tui_routes.rs`).
        ("POST", ["sessions", id, "shell"]) => {
            match crate::tui_routes::shell(&state.home, &state.sessions, id, &req.body) {
                (status, Some(body)) => SimpleResponse::json(status, body),
                (status, None) => SimpleResponse::status_only(status),
            }
        }
        // The compaction a full context would trigger, run now
        // and out of turn (`turn::compact_session`), with the session held
        // as an undo holds it, so no turn starts meanwhile.
        ("POST", ["sessions", id, "compact"]) => {
            if !session_exists(state, id) {
                return SimpleResponse::status_only(404);
            }
            cancel_idle_pass(&state.sessions, id);
            if let Err(reason) = state.sessions.hold(id) {
                return SimpleResponse::json(409, json!({"error": reason}));
            }
            let (st, sid) = (state.clone(), id.to_string());
            let ran = held_blocking(&state.sessions, id, move || {
                turn::compact_session(
                    &st.home,
                    &st.sessions,
                    &sid,
                    &st.router,
                    &st.providers,
                    &st.prices,
                    &st.server_cwd,
                )
            })
            .await;
            match ran {
                Ok(Ok(compacted)) => SimpleResponse::json(200, json!({"compacted": compacted})),
                Ok(Err(e)) => SimpleResponse::json(500, json!({"error": format!("compact: {e}")})),
                Err(_) => SimpleResponse::json(500, json!({"error": "the compaction panicked"})),
            }
        }
        // A drafted prompt for a fresh session (`handoff.rs`).
        ("POST", ["sessions", id, "handoff"]) => {
            match crate::handoff::answer(state.clone(), id.to_string()).await {
                Some((status, body)) => SimpleResponse::json(status, body),
                None => SimpleResponse::status_only(404),
            }
        }
        // Write back exactly the files a turn changed, or those of
        // an undone turn (`checkpoint.rs`). The session is held throughout
        // (`Sessions::hold`), so no turn starts, no steer is taken and two
        // undos never race.
        ("POST", ["sessions", id, "turns", turn, verb @ ("undo" | "redo")]) => {
            if !session_exists(state, id) {
                return SimpleResponse::status_only(404);
            }
            cancel_idle_pass(&state.sessions, id);
            if let Err(reason) = state.sessions.hold(id) {
                return SimpleResponse::json(409, json!({"error": reason}));
            }
            let (sessions, sid, turn) = (state.sessions.clone(), id.to_string(), turn.to_string());
            let dir = state.home.join("runs").join(id);
            let redo = *verb == "redo";
            let ran = held_blocking(&state.sessions, id, move || {
                crate::checkpoint::undo(&dir, &sessions, &sid, &turn, redo)
            })
            .await;
            match ran {
                Ok(Ok(files)) => SimpleResponse::json(200, json!({"files": files})),
                Ok(Err((status, error))) => SimpleResponse::json(status, json!({"error": error})),
                Err(_) => {
                    SimpleResponse::json(500, json!({"error": format!("the {verb} panicked")}))
                }
            }
        }
        // Open or attach a real pty for `id`'s session,
        // in that session's own cwd (`Sessions::row`'s `cwd`, or the
        // server's own launch cwd for a session that never got one). See
        // `docs/omnix.md` 4.10's terminal section for the route table and the
        // reused-SSE-transport reasoning.
        ("POST", ["sessions", id, "terminals"]) => {
            if state.sessions.row(id).is_none() {
                return SimpleResponse::status_only(404);
            }
            let cwd = state
                .sessions
                .row(id)
                .and_then(|row| row["cwd"].as_str().map(String::from))
                .unwrap_or_else(|| state.server_cwd.to_string_lossy().into_owned());
            match state.terminals.open(id, &cwd) {
                // Deleted while the shell spawned: `close_session` already
                // ran and missed it, so it goes here.
                Ok(handle) if state.sessions.is_deleted(id) => {
                    state.terminals.close(&handle.id);
                    SimpleResponse::status_only(404)
                }
                Ok(handle) => SimpleResponse::json(
                    200,
                    json!({
                        "id": handle.id,
                        "shell": handle.shell,
                        "cwd": handle.cwd,
                    }),
                ),
                Err(err) => SimpleResponse::json(500, json!({"error": format!("open pty: {err}")})),
            }
        }
        ("POST", ["terminals", tid, "input"]) => {
            let Some(handle) = state.terminals.get(tid) else {
                return SimpleResponse::status_only(404);
            };
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let Some(data) = body.get("data").and_then(Value::as_str) else {
                return SimpleResponse::json(400, json!({"error": "data is required"}));
            };
            let bytes = match browser_sidecar::base64_decode(data) {
                Ok(b) => b,
                Err(_) => return SimpleResponse::json(400, json!({"error": "data is not base64"})),
            };
            match handle.write_input(&bytes) {
                Ok(()) => SimpleResponse::status_only(204),
                Err(err) => SimpleResponse::json(500, json!({"error": format!("write: {err}")})),
            }
        }
        ("POST", ["terminals", tid, "resize"]) => {
            let Some(handle) = state.terminals.get(tid) else {
                return SimpleResponse::status_only(404);
            };
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let Ok(body) = parsed else {
                return SimpleResponse::json(400, json!({"error": "bad json"}));
            };
            let (Some(cols), Some(rows)) = (
                body.get("cols").and_then(Value::as_u64),
                body.get("rows").and_then(Value::as_u64),
            ) else {
                return SimpleResponse::json(400, json!({"error": "cols and rows are required"}));
            };
            match handle.resize(cols as u16, rows as u16) {
                Ok(()) => SimpleResponse::status_only(204),
                Err(err) => SimpleResponse::json(500, json!({"error": format!("resize: {err}")})),
            }
        }
        ("POST", ["terminals", tid, "close"]) => {
            state.terminals.close(tid);
            SimpleResponse::status_only(204)
        }
        _ => SimpleResponse::json(404, json!({"error": "not found"})),
    }
}

/// `/plugins` and everything under it (`plugins.rs`), off the async
/// workers since a plugin's own handler may block.
async fn plugin_route(
    req: &ParsedRequest,
    method: &str,
    segments: &[&str],
    query: &str,
) -> SimpleResponse {
    let Some(reg) = crate::plugins::registry() else {
        return SimpleResponse::status_only(404);
    };
    let method = method.to_string();
    let segments: Vec<String> = segments.iter().map(|s| s.to_string()).collect();
    let (query, body) = (parse_query(query), req.body.clone());
    let answered = tokio::task::spawn_blocking(move || {
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        crate::plugins::handle(&reg, &method, &segments, query, body)
    })
    .await;
    match answered {
        Ok(r) => {
            let mut headers = vec![("X-Content-Type-Options".into(), "nosniff".into())];
            // A bodiless answer (`Response::not_found`) has no type to send.
            if !r.content_type.is_empty() {
                headers.insert(0, ("Content-Type".into(), r.content_type));
            }
            SimpleResponse {
                status: r.status,
                headers,
                body: r.body,
            }
        }
        Err(_) => SimpleResponse::json(500, json!({"error": "the plugin panicked"})),
    }
}

/// A steer body's `effort`: none when absent or
/// null; else the candidate the turn runs on (the row's last `route`, else
/// the turn's pin, else the route's first candidate) and the level, which
/// that candidate's `efforts` must list. The error is the 400's sentence.
fn steer_effort_field(
    state: &ServeState,
    id: &str,
    body: &Value,
) -> Result<Option<(omnix::router::Candidate, String)>, String> {
    let level = match body.get("effort") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(level)) => level.clone(),
        Some(_) => return Err("effort must be a string".into()),
    };
    let row = state.sessions.row(id).unwrap_or(Value::Null);
    let named = |key: &str| row[key].as_str().map(str::to_string);
    let running = match (named("provider"), named("model")) {
        (Some(provider), Some(model)) => Some(omnix::router::Candidate {
            provider,
            model,
            effort: named("effort"),
        }),
        _ => {
            let pin = state.sessions.turn_pin(id);
            let capability = named("capability").unwrap_or_else(|| "default".into());
            let router = state.router.lock().unwrap_or_else(|p| p.into_inner());
            turn::pinned_candidate(
                &router,
                &capability,
                pin.model.as_deref(),
                pin.provider.as_deref(),
            )
        }
    };
    let Some(running) = running else {
        return Err(format!(
            "`{level}` is not an effort this turn's model takes: it has no route yet"
        ));
    };
    let local = crate::probe::cached_local_models(&state.home);
    let efforts = candidate_efforts(&running.provider, &running.model, &local);
    if efforts.contains(&level) {
        Ok(Some((running, level)))
    } else if efforts.is_empty() {
        Err(format!("{} takes no effort setting", running.model))
    } else {
        Err(format!(
            "`{level}` is not an effort {} takes: {}",
            running.model,
            efforts.join(", ")
        ))
    }
}

/// The presets by name, case insensitively (`Zed` after `alien`), ties
/// in byte order.
fn sorted_presets(
    presets: &BTreeMap<String, crate::config::Preset>,
) -> Vec<(&str, &crate::config::Preset)> {
    let mut list: Vec<_> = presets.iter().map(|(n, p)| (n.as_str(), p)).collect();
    list.sort_by_key(|(n, _)| (n.to_lowercase(), n.to_string()));
    list
}

/// A turn body's `preset` (`docs/omnix.md` 4.10's `GET /presets` row)
/// resolved onto its `model` and `effort`, either one given in
/// the body winning; an unknown name, a name that is no string, or another
/// capability's preset is the error a 400 carries.
fn resolve_preset(
    state: &ServeState,
    dir: &Path,
    body: &Value,
    model: Option<String>,
    effort: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    let Some(value) = body.get("preset").filter(|v| !v.is_null()) else {
        return Ok((model, effort));
    };
    let name = value.as_str().ok_or("preset must be a string")?;
    let presets = &state.cfg.presets;
    let Some(preset) = presets.get(name) else {
        let known: Vec<&str> = sorted_presets(presets)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        return Err(format!(
            "unknown preset `{name}`; known: {}",
            known.join(", ")
        ));
    };
    if let Some(wanted) = &preset.capability {
        // Read from the log's header, never assumed: a session whose
        // capability cannot be read takes no capability bound preset.
        let items = log::read(dir).map_err(|e| format!("the session's log is unreadable: {e}"))?;
        let session = items
            .first()
            .and_then(|h| h["capability"].as_str())
            .ok_or("the session's log names no capability")?;
        if wanted != session {
            return Err(format!(
                "preset `{name}` is for the {wanted} route, not this session's {session}"
            ));
        }
    }
    Ok((
        model.or_else(|| Some(preset.model.clone())),
        effort.or_else(|| preset.effort.clone()),
    ))
}

/// `POST /sessions/{id}/turns` past its body: checks the options against
/// this session, marks it running and spawns the turn; the new turn's id.
/// The plugin host's `start_turn` runs it too, so both answer alike. An
/// error is the route's status and its `{error}` sentence, `None` for a
/// bare status.
pub(crate) fn start_turn(
    state: &Arc<ServeState>,
    id: &str,
    text: String,
    opts: TurnOptions,
    uploads: Vec<Upload>,
    starter: Option<&str>,
    principal: &crate::remote::Principal,
) -> Result<String, (u16, Option<String>)> {
    start_turn_marked(
        state,
        id,
        text,
        opts,
        uploads,
        starter,
        principal,
        Value::Null,
    )
}

/// `start_turn` whose `user` item also carries `marks`, an object of
/// fields (a goal round's `goal: true`, a
/// loop run's `loop: true` and `loop_id`), or null for none.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_turn_marked(
    state: &Arc<ServeState>,
    id: &str,
    text: String,
    opts: TurnOptions,
    uploads: Vec<Upload>,
    starter: Option<&str>,
    principal: &crate::remote::Principal,
    marks: Value,
) -> Result<String, (u16, Option<String>)> {
    let dir = state.home.join("runs").join(id);
    if !dir.join(log::FILE_NAME).is_file() {
        return Err((404, None));
    }
    // A phone's scope bounds the mode it may ask
    // for, before anything starts.
    if let Some(error) = crate::remote::refuse_mode(principal, opts.mode.as_deref()) {
        return Err((403, Some(error)));
    }
    // The permission mode to run this turn under
    // (`docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row): `ask` is the
    // desktop composer's own label for the no-op default mode, so it
    // is normalised to `default` here rather than taught to every
    // internal mode consumer. An unknown string is a 400 before any
    // provider is dialed, never a silent fallback the way
    // `claude_code.rs`'s own internal `parse_omnix_mode` allows
    // itself for a value it already trusts.
    let mode = match opts.mode.as_deref() {
        Some("ask") => Some("default".to_string()),
        Some(m) if KNOWN_MODES.contains(&m) => Some(m.to_string()),
        Some(m) => {
            return Err((
                400,
                Some(format!(
                    "`{m}` is not a known mode; expected one of \"ask\", {}",
                    KNOWN_MODES.join(", ")
                )),
            ));
        }
        None => None,
    };
    // An idle compaction pass holding the session gives way to the send,
    // once the request has passed its checks above: the turn starts at
    // once, no 409. A model or provider refused below, once the log is
    // read, has already cancelled it.
    cancel_idle_pass(&state.sessions, id);
    // The running flag is checked before the log is read: while a
    // turn appends, a read of the same file can fail on Windows, and
    // that must be a 409, never a 404 for a session that exists.
    if !state.sessions.try_start_turn(id) {
        // Deleted since the route's own check: absent, not busy.
        if state.sessions.is_deleted(id) {
            return Err((404, None));
        }
        // The route waited `TURN_END_CAP` for this end (`await_turn_end`).
        if state.sessions.ending(id) {
            return Err((409, Some(STUCK_END.into())));
        }
        return Err((409, Some("a turn is already running".into())));
    }
    let items = match log::read(&dir) {
        Ok(items) => items,
        Err(e) => {
            state.sessions.finish_turn(id);
            return Err((500, Some(format!("log unreadable: {e}"))));
        }
    };
    // A phone's missing mode never lets the
    // settings' default run writers its scope cannot approve.
    let mode = crate::remote::phone_mode(principal, mode, || {
        let (cwd, _) = turn::session_settings(&items, &state.server_cwd);
        turn::capped_mode(&cwd, &turn::user_home(), None)
    });
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default")
        .to_string();
    // A named `model` must be a candidate of this session's route
    // (or `default`'s, the same fallback `Router::pick` uses), or a
    // catalog model of one of its candidates' providers
    // (`route_models`); any other is a 400 before any provider is ever
    // dialed, never a router failure surfaced as a 500.
    // A named `provider` narrows both to that provider, so a
    // pick under one heading never runs on another provider offering the
    // same id (a plan against an API key).
    let route = state
        .cfg
        .routes
        .get(&capability)
        .or_else(|| state.cfg.routes.get("default"));
    let of_provider = |p: &str| opts.provider.as_deref().is_none_or(|want| want == p);
    if let Some(p) = &opts.provider
        && !route.is_some_and(|r| r.candidates.iter().any(|c| &c.provider == p))
    {
        state.sessions.finish_turn(id);
        return Err((
            400,
            Some(format!("`{p}` is not a provider of this session's route")),
        ));
    }
    if let Some(m) = &opts.model {
        let known = route.is_some_and(|r| {
            r.candidates
                .iter()
                .any(|c| &c.model == m && of_provider(&c.provider))
                || route_models(
                    r,
                    &state.prices,
                    &crate::probe::cached_local_models(&state.home),
                )
                .iter()
                .any(|e| &e.model == m && of_provider(&e.provider))
        });
        if !known {
            state.sessions.finish_turn(id);
            return Err((
                400,
                Some(format!(
                    "`{m}` is neither a candidate of this session's route nor a model its providers offer"
                )),
            ));
        }
    }
    // `bypassPermissions` runs `codex exec` with no sandbox at all
    // (`codex.rs`'s `exec_mode_args`), so a turn that would start on a
    // codex candidate under it, after the own loop's cap (a refused
    // settings file or `disableBypassPermissionsMode` makes it `default`),
    // needs the session's sandbox unconfined: otherwise a 400 before any
    // CLI starts.
    if mode.as_deref() == Some("bypassPermissions") {
        let starts_on = opts.provider.clone().or_else(|| {
            let route = route?;
            match &opts.model {
                Some(m) => route
                    .candidates
                    .iter()
                    .find(|c| &c.model == m)
                    .map(|c| c.provider.clone())
                    .or_else(|| {
                        route_models(
                            route,
                            &state.prices,
                            &crate::probe::cached_local_models(&state.home),
                        )
                        .into_iter()
                        .find(|e| &e.model == m)
                        .map(|e| e.provider)
                    }),
                None => route.candidates.first().map(|c| c.provider.clone()),
            }
        });
        if starts_on.as_deref() == Some("codex") {
            let (cwd, _) = turn::session_settings(&items, &state.server_cwd);
            let capped = turn::capped_mode(&cwd, &turn::user_home(), mode.as_deref());
            let sandbox = state.sessions.sandbox_policy(id, &cwd).mode;
            if let Err(e) = omnix::providers::codex::exec_mode_args(&capped, sandbox.as_str()) {
                state.sessions.finish_turn(id);
                return Err((400, Some(e)));
            }
        }
    }
    let turn_id = ids::new_run_id();
    state.sessions.set_turn(
        id,
        &turn_id,
        crate::session::TurnPin {
            model: opts.model.clone(),
            provider: opts.provider.clone(),
            effort: opts.effort.clone(),
            mode: mode.clone(),
        },
    );
    // Before the turn's thread starts, so its `user` item carries the
    // plugin that started it (`Sessions::starter_now`).
    if let Some(plugin) = starter {
        state.sessions.set_starter(id, &turn_id, plugin);
    }
    let attachments = match store_attachments(&dir, &turn_id, uploads) {
        Ok(a) => a,
        Err(e) => {
            state.sessions.finish_turn(id);
            return Err((500, Some(format!("could not store an attachment: {e}"))));
        }
    };
    let ctx = turn::TurnContext {
        home: state.home.clone(),
        id: id.to_string(),
        capability,
        text,
        router: state.router.clone(),
        providers: state.providers.clone(),
        prices: state.prices.clone(),
        sessions: state.sessions.clone(),
        server_cwd: state.server_cwd.clone(),
        brain_workspace: state.cfg.brain.workspace.clone(),
        model: opts.model,
        provider: opts.provider,
        effort: opts.effort,
        mode,
        attachments,
        marks,
    };
    let idle = IdleCtx::of_state(state);
    let sid = id.to_string();
    std::thread::spawn(move || {
        let began = idle_generation(&sid);
        turn::run_turn(ctx);
        idle_compact(&idle, &sid, began);
    });
    Ok(turn_id)
}

/// What an idle pass needs of the server, copied out of
/// a `ServeState` or a `TurnContext`, so every place a turn ends can start
/// one.
#[derive(Clone)]
pub(crate) struct IdleCtx {
    home: PathBuf,
    sessions: Sessions,
    router: Arc<Mutex<Router>>,
    providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    prices: Arc<BTreeMap<String, Price>>,
    server_cwd: PathBuf,
}

impl IdleCtx {
    pub(crate) fn of_state(state: &ServeState) -> Self {
        IdleCtx {
            home: state.home.clone(),
            sessions: state.sessions.clone(),
            router: state.router.clone(),
            providers: state.providers.clone(),
            prices: state.prices.clone(),
            server_cwd: state.server_cwd.clone(),
        }
    }

    pub(crate) fn of_turn(ctx: &turn::TurnContext) -> Self {
        IdleCtx {
            home: ctx.home.clone(),
            sessions: ctx.sessions.clone(),
            router: ctx.router.clone(),
            providers: ctx.providers.clone(),
            prices: ctx.prices.clone(),
            server_cwd: ctx.server_cwd.clone(),
        }
    }
}

/// An idle pass running on a session: its own cancel flag (never the
/// session's Stop flag, which the next turn's start clears) and whether it
/// still holds the session.
struct IdlePass {
    cancel: Arc<std::sync::atomic::AtomicBool>,
    held: std::sync::atomic::AtomicBool,
}

/// The passes running, and per session a generation each cancel bumps, both
/// under one lock. A pass reads the generation when its turn ends and, under
/// this lock and before it holds, refuses if it moved: a cancel that arrived
/// while the pass was still deciding (it finds nothing to remove) is thereby
/// never followed by a hold its caller would meet as a 409.
struct IdleRegistry {
    passes: BTreeMap<String, Arc<IdlePass>>,
    gens: BTreeMap<String, u64>,
}

static IDLE_PASSES: Mutex<IdleRegistry> = Mutex::new(IdleRegistry {
    passes: BTreeMap::new(),
    gens: BTreeMap::new(),
});

fn idle_passes() -> std::sync::MutexGuard<'static, IdleRegistry> {
    IDLE_PASSES.lock().unwrap_or_else(|p| p.into_inner())
}

/// Test hook: the next pass on the named session tells the first channel it
/// has decided, then waits on the second, between its decision and its
/// registration, so a cancel can be driven into that gap. Keyed by the
/// session, so a pass another test runs at the same time never takes it.
#[cfg(test)]
type IdleGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
#[cfg(test)]
static IDLE_GATE: Mutex<Option<(String, IdleGate)>> = Mutex::new(None);

/// Ends the idle pass on `id`, if one runs: its flag is raised (the summary
/// call is abandoned, a result that lands later is dropped, nothing is
/// logged for it) and the hold is released here, at once, so what called
/// this goes on as if no pass ran. A send (a goal's round starts through
/// one), a steer, an undo or a redo, a manual compact, a delete, a worktree
/// apply, a parent's message to a child and an asyncRewake wake call it
/// first, so no client sees a 409 from the pass. The pass's thread may run on a moment, and then
/// releases nothing.
pub(crate) fn cancel_idle_pass(sessions: &Sessions, id: &str) {
    let pass = {
        let mut registry = idle_passes();
        // Only an idle session's cancel moves the generation: a cancel that
        // lands while a turn runs (its caller is refused anyway) must not
        // stand down the pass that turn's end is about to start. A deleted
        // session's entry is gone for good (`delete_family_with`); a send
        // racing the delete reaches here before its own 404 and must not put
        // it back (no pass can hold a deleted session anyway).
        if !sessions.is_running(id) && !sessions.is_deleted(id) {
            *registry.gens.entry(id.to_string()).or_default() += 1;
        }
        registry.passes.remove(id)
    };
    let Some(pass) = pass else {
        return;
    };
    pass.cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    if pass.held.swap(false, std::sync::atomic::Ordering::AcqRel) {
        sessions.release(id);
        sessions.notify(id);
    }
}

/// The generation a turn's thread reads while the turn runs (`running`
/// holds), before the turn can end, and hands to `idle_compact`: every cancel
/// that can matter comes once the session is idle, after it, and moves the
/// number past this one.
pub(crate) fn idle_generation(id: &str) -> u64 {
    idle_passes().gens.get(id).copied().unwrap_or(0)
}

/// Removes a finished pass and releases its hold unless a cancel did.
struct PassEnd {
    sessions: Sessions,
    id: String,
    pass: Arc<IdlePass>,
}

impl Drop for PassEnd {
    fn drop(&mut self) {
        {
            let mut registry = idle_passes();
            if registry
                .passes
                .get(&self.id)
                .is_some_and(|p| Arc::ptr_eq(p, &self.pass))
            {
                registry.passes.remove(&self.id);
            }
        }
        if self
            .pass
            .held
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.sessions.release(&self.id);
            self.sessions.notify(&self.id);
        }
    }
}

/// Once a turn's thread ends, an own-loop session whose
/// transcript is past `compact_percent` of its window is compacted, the
/// pass `POST /sessions/{id}/compact` runs, so the next turn never starts
/// with the pause (Claude Code's "Idle compaction"). Off with
/// `[compact] idle = false`, read at each turn end. The session
/// is held while it runs, so nothing else runs meanwhile; a refused hold
/// (a turn running or parked) ends this. Anything that wants the session
/// cancels the pass instead of meeting its hold (`cancel_idle_pass`). A
/// session with a goal, a best of N group or a loop still to run, and a best
/// of N candidate, is left alone (`idle_skips`): a goal's or loop's driver
/// reads the held session as idle and its next round would meet the hold;
/// their next turn's own loop compacts as it always did. A send's thread, a
/// decision's resume thread (a trust resume runs inside it) and a top level
/// session's asyncRewake wake reach this; a child agent's turn ended that
/// way is compacted only while its parent is idle (`idle_skips`), and one
/// its parent started never reaches this. An error is reported on stderr
/// and as a guarded `error` item. The PreCompact trigger is `auto`.
pub(crate) fn idle_compact(ctx: &IdleCtx, id: &str, began: u64) {
    let dir = ctx.home.join("runs").join(id);
    // `began` is the generation read while the turn still ran
    // (`idle_generation`): a cancel after it, even one that arrives before
    // this function is called or while the checks below run, beats this pass.
    if !idle_on(&ctx.home)
        || ctx.sessions.is_deleted(id)
        || !dir.join(log::FILE_NAME).is_file()
        || idle_skips(&ctx.sessions, &dir)
        || !idle_due(ctx, id)
    {
        return;
    }
    #[cfg(test)]
    {
        let gate = {
            let mut slot = IDLE_GATE.lock().unwrap_or_else(|p| p.into_inner());
            slot.take_if(|(for_id, _)| for_id == id)
                .map(|(_, gate)| gate)
        };
        if let Some((reached, open)) = gate {
            let _ = reached.send(());
            let _ = open.recv();
        }
    }
    // The generation check, the hold and the registration are one step under
    // the registry's lock, which a cancel takes: it finds the pass already
    // holding, or it has moved the generation and the pass stands down.
    let pass = Arc::new(IdlePass {
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        held: std::sync::atomic::AtomicBool::new(false),
    });
    {
        let mut registry = idle_passes();
        if registry.gens.get(id).copied().unwrap_or(0) != began || ctx.sessions.hold(id).is_err() {
            return;
        }
        pass.held.store(true, std::sync::atomic::Ordering::Release);
        registry.passes.insert(id.to_string(), pass.clone());
    }
    let _end = PassEnd {
        sessions: ctx.sessions.clone(),
        id: id.to_string(),
        pass: pass.clone(),
    };
    let first = log::last_seq(&dir);
    let done = turn::compact_session_as(
        &ctx.home,
        &ctx.sessions,
        id,
        &ctx.router,
        &ctx.providers,
        &ctx.prices,
        &ctx.server_cwd,
        "auto",
        Some(pass.cancel.clone()),
    );
    // A pass's failure is reported, never swallowed (the crate has no
    // `tracing` dependency, so stderr is the log): an `error` item with
    // `hook: true`, written as the pass's every item is, one batch under
    // the log's writer lock and only while no cancel or new `user` item
    // gave the session to a new turn.
    if let Err(e) = done {
        let message = format!("The idle compaction failed: {e:#}");
        eprintln!("omnix: {id}: {message}");
        let quiet = || {
            !pass.cancel.load(std::sync::atomic::Ordering::Relaxed)
                && log::read(&dir).is_ok_and(|items| {
                    !items
                        .iter()
                        .any(|i| i["item"] == "user" && i["seq"].as_u64().unwrap_or(0) > first)
                })
        };
        let note = [(
            "error".to_string(),
            json!({"message": message, "hook": true}),
        )];
        if let Err(w) = log::append_batch_if(&dir, &note, &quiet, |_, _, _| {}) {
            eprintln!("omnix: {id}: and the log refused the note: {w:#}");
        }
    }
}

/// Sessions the idle pass leaves alone: work still to run (`retention`'s
/// rule: an active goal, an unfinished best of N group, an active loop), a
/// best of N candidate (its session item names a `best_of` source: the
/// group's watcher reads a candidate that reads idle as ended) and a child
/// agent whose parent is running a turn or parked on a decision (that turn
/// drives the child and would talk to it next). A child whose parent is
/// idle is a plain session here: its parent's
/// `agent_send` cancels the pass as a send does. One check for every path
/// that ends a turn.
fn idle_skips(sessions: &Sessions, dir: &Path) -> bool {
    crate::retention::work_left(dir)
        || log::read_session(dir).ok().flatten().is_some_and(|header| {
            header.get("best_of").is_some_and(Value::is_object)
                || (header["kind"] == "agent"
                    && header["parent"].as_str().is_none_or(|parent| {
                        sessions.is_running(parent) || sessions.parked(parent).is_some()
                    }))
        })
}

/// `[compact] idle` as `<home>/config.toml` holds it now, true
/// when unset or when the file will not read.
fn idle_on(home: &Path) -> bool {
    let _config = crate::account::config_lock();
    Config::load(home)
        .map(|cfg| cfg.compact.idle_on())
        .unwrap_or(true)
}

/// Whether the session's last turn ended and its transcript is due a
/// compaction (`omnix::compact::idle_due`), judged from the log: the last
/// `turn.done` after the last `user` item stopped on `end_turn` (a Stop, an
/// error and a guard stop never trigger it), the last answered `route`'s
/// provider and window (the price table's when that item carries none). The
/// size is the larger of the transcript's own estimate and the turn's last
/// request's prompt size, the `usage` item's `last_input`, so the system
/// prompt and tools the estimate cannot see count. A turn with no
/// `last_input` (a log from before the field, or a request that reported no
/// usage) is never due: no pass. A monitor wake turn (its `user` item
/// carries `monitor`) is a system turn and never starts one.
fn idle_due(ctx: &IdleCtx, id: &str) -> bool {
    turn::read_retried(&ctx.home.join("runs").join(id))
        .is_ok_and(|items| idle_due_in(&items, &ctx.prices))
}

/// `idle_due` over the log's items.
fn idle_due_in(items: &[Value], prices: &BTreeMap<String, Price>) -> bool {
    let Some(user) = items.iter().rposition(|i| i["item"] == "user") else {
        return false;
    };
    if items[user]["data"]["monitor"] == true {
        return false;
    }
    let ended = items[user..]
        .iter()
        .rev()
        .find(|i| i["item"] == "turn.done");
    if ended.is_none_or(|d| d["data"]["stop"]["type"] != "end_turn") {
        return false;
    }
    let Some(route) = items
        .iter()
        .rev()
        .find(|i| i["item"] == "route" && i["data"]["planned"] != true)
    else {
        return false;
    };
    let (Some(provider), Some(model)) = (
        route["data"]["provider"].as_str(),
        route["data"]["model"].as_str(),
    ) else {
        return false;
    };
    let window = route["data"]["context_window"]
        .as_u64()
        .filter(|w| *w > 0)
        .unwrap_or_else(|| omnix::prices::context_window(prices, model));
    // The turn's last request's prompt size, `usage`'s `last_input` (its
    // other fields sum every step). A goal judge's or a handoff's `usage`
    // item carries a `kind` and is not the turn's.
    let Some(last_input) = items[user..]
        .iter()
        .rev()
        .find(|i| i["item"] == "usage" && i["data"]["kind"].is_null())
        .and_then(|u| u["data"]["last_input"].as_u64())
    else {
        return false;
    };
    let req = omnix::model::Request {
        messages: turn::rebuild_messages(items),
        last_input_tokens: last_input,
        ..Default::default()
    };
    omnix::compact::idle_due(
        provider,
        model,
        omnix::compact::estimate_prompt_tokens(&req),
        window,
    )
}

/// A session `Sessions::hold` held, released when this drops.
struct Held(Sessions, String);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.release(&self.1);
        // The row reads running again, so a client holding a message it
        // was refused during the hold sends it now.
        self.0.notify(&self.1);
    }
}

/// Runs `work` on a blocking thread for a route that took `id`'s hold
/// (`Sessions::hold`): the hold moves into that thread and is released
/// when the work ends, a panic included, never when the route's future is
/// dropped (a client that hung up), so it spans every write the work makes.
async fn held_blocking<T: Send + 'static>(
    sessions: &Sessions,
    id: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let held = Held(sessions.clone(), id.to_string());
    tokio::task::spawn_blocking(move || {
        let _held = held;
        work()
    })
    .await
}

/// `POST /sessions/{id}/abort` past the route's prelude: stops the turn after
/// its current step, cancelling a call parked on its approval, and every child
/// agent under it first, the deepest first (`turn::abort_tree`). False,
/// touching nothing, when the session has no log. The plugin host's
/// `abort_turn` runs it too.
pub(crate) fn abort_turn(state: &ServeState, id: &str) -> bool {
    let dir = state.home.join("runs").join(id);
    // A stat, not `log::read`: abort is meant to land while a turn is mid
    // append (the whole point of aborting one in flight), and a full read
    // racing that append can fail on Windows the same way the `turns`
    // route's own comment above describes.
    if !dir.join(log::FILE_NAME).is_file() {
        return false;
    }
    turn::abort_tree(&state.sessions, &state.home, id);
    true
}

/// `abort_turn` for `id`'s turn `turn` alone (a plugin's disable): the
/// stop lands, and its park is taken, only while that turn is still the
/// one in flight (`Sessions::stop_turn`), so a later turn is never
/// stopped. False when it is not.
pub(crate) fn abort_started_turn(sessions: &Sessions, home: &Path, id: &str, turn: &str) -> bool {
    let Some(parked) = sessions.stop_turn(id, turn) else {
        return false;
    };
    turn::close_park(sessions, &home.join("runs").join(id), id, parked);
    true
}

/// The rename route's rules for a trimmed title, which the plugin host's
/// `rename_session` runs too; the error is the route's 400 sentence.
pub(crate) fn check_title(title: &str) -> Result<(), String> {
    if title.chars().all(|c| c.is_whitespace() || is_invisible(c)) {
        return Err("title is blank".into());
    }
    if title.chars().count() > TITLE_MAX {
        return Err(format!("title is longer than {TITLE_MAX} characters"));
    }
    if title.chars().any(is_line_break) {
        return Err("title must be one line".into());
    }
    if title.chars().any(char::is_control) {
        return Err("title may not contain control characters".into());
    }
    Ok(())
}

/// A character that ends a line wherever a title is drawn: the ASCII line
/// breaks, NEL, and Unicode's own line and paragraph separators, which
/// `char::is_control` does not cover.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// A format character that draws nothing (zero width spaces and joiners,
/// direction marks, the soft hyphen, the byte order mark), so a title made
/// only of these reads as blank.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Whether `id` names a live session: not deleted (a second delete may
/// have tombstoned it since the route's prelude ran), with a log on disk.
/// The prelude in `route` already refused an id that is not a run folder's
/// canonical name.
fn session_exists(state: &ServeState, id: &str) -> bool {
    !state.sessions.is_deleted(id)
        && state
            .home
            .join("runs")
            .join(id)
            .join(log::FILE_NAME)
            .is_file()
}

/// `DELETE /sessions/{id}`: the session and every child
/// agent under it, since a child row is the parent's own work and its
/// `agent_done` hand back has nowhere to land once the parent is gone. A 409
/// while any of them runs a turn or waits on a decision (a `claude_code`
/// turn parked on a bridge approval still has its CLI alive), unless
/// `force`, and a 409 under any force while an undo holds one of them, each
/// with its own `refused` field. A child found on a later pass, after its
/// parent went, is never refused (`tombstone_after_parent`). Every one is
/// tombstoned first, parent first, so each turn is told to stop and no
/// running turn can hang a new child off a doomed row; a bridge request
/// parked on one is answered with a denial. Then, off the async workers
/// since each step can block, its terminals close, every provider forgets
/// it (a subscription transport kills its running CLI and drops its resume
/// id), and its run folder (log, title, attachments) is removed or left to
/// `Sessions::remove_folder`'s deferred sweep. Answers `{deleted: [ids]}`,
/// the session first, so a client drops every row it removed without
/// walking `parent` itself.
#[cfg(test)]
async fn delete_session(state: Arc<ServeState>, id: String, force: bool) -> SimpleResponse {
    delete_session_with(state, id, force, false).await
}

/// `delete_session` with `?discard=1` read.
async fn delete_session_with(
    state: Arc<ServeState>,
    id: String,
    force: bool,
    discard: bool,
) -> SimpleResponse {
    match delete_family_with(state, id, force, discard).await {
        // `kept` only when a worktree was kept.
        Ok((doomed, kept)) if kept.is_empty() => {
            SimpleResponse::json(200, json!({"deleted": doomed}))
        }
        Ok((doomed, kept)) => SimpleResponse::json(200, json!({"deleted": doomed, "kept": kept})),
        Err(None) => SimpleResponse::status_only(404),
        Err(Some(refusal)) => refused(refusal),
    }
}

/// `delete_session` short of its answer, which the plugin host's
/// `delete_session` runs too: the ids it deleted, the session first, or
/// `None` for an absent session and the refusal for a 409.
pub(crate) async fn delete_family(
    state: Arc<ServeState>,
    id: String,
    force: bool,
) -> Result<Vec<String>, Option<Refusal>> {
    delete_family_with(state, id, force, false)
        .await
        .map(|(doomed, _)| doomed)
}

/// `delete_family`, also answering the worktrees it kept: a deleted session's
/// worktree and branch go only when it was applied or `discard` holds
/// (`worktrees::after_delete`).
pub(crate) async fn delete_family_with(
    state: Arc<ServeState>,
    id: String,
    force: bool,
    discard: bool,
) -> Result<(Vec<String>, Vec<Value>), Option<Refusal>> {
    if !session_exists(&state, &id) {
        return Err(None);
    }
    let mut doomed = vec![id];
    add_children(&state.sessions.list_rows(), &mut doomed);
    // An idle compaction pass holding the session, or one of its
    // children, gives way to a delete from either caller, the route and
    // the plugin host.
    for one in &doomed {
        cancel_idle_pass(&state.sessions, one);
    }
    // The first pass tombstones the family at once or refuses, touching
    // nothing, if a turn (unless `force`) or an undo holds any of it; both
    // are checked under the lock that starts them (`Sessions::tombstone`),
    // so this route keeps no check of its own. A child a running turn
    // spawned before its parent's tombstone is on disk by now
    // (`create_session` holds the tombstone lock), so one more pass over the
    // rows finds it. Its parent is already gone and the delete must stand,
    // so it goes whatever it is doing (`tombstone_after_parent`).
    let mut stopped = 0;
    while stopped < doomed.len() {
        let pass = if stopped == 0 {
            let force = if force { Force::Turns } else { Force::No };
            match state.sessions.tombstone(&doomed, force) {
                Ok(parked) => parked,
                Err(refusal) => return Err(Some(refusal)),
            }
        } else {
            tombstone_after_parent(&state.sessions, &doomed[stopped..]).await
        };
        for tool_call_id in pass {
            if let Some(tx) = state.bridge_waiters.lock().unwrap().remove(&tool_call_id) {
                let reason = "the session was deleted";
                let _ = tx.send(
                    json!({"content": reason, "is_error": true, "allow": false, "reason": reason}),
                );
            }
        }
        stopped = doomed.len();
        add_children(&state.sessions.list_rows(), &mut doomed);
    }
    // The idle pass registry keeps no number for a session that is
    // gone: the tombstone is down, so a pass that read the old number
    // meets `Sessions::hold`'s refusal of a deleted session.
    {
        let mut registry = idle_passes();
        for gone in &doomed {
            registry.gens.remove(gone);
        }
    }
    let kept = {
        let (state, doomed) = (state.clone(), doomed.clone());
        tokio::task::spawn_blocking(move || cleanup_deleted(&state, &doomed, discard))
            .await
            .unwrap_or_default()
    };
    Ok((doomed, kept))
}

/// What follows the tombstone of `doomed` (a session and its children), shared
/// by `DELETE /sessions/{id}` and the boot retention sweep: the worktrees read
/// while the folders are there, SessionEnd, every child's watches, terminals,
/// background jobs, provider and MCP state, the folders, and the worktrees that
/// go (applied ones, or all when `discard`) with the ones kept listed.
pub(crate) fn cleanup_deleted(
    state: &Arc<ServeState>,
    doomed: &[String],
    discard: bool,
) -> Vec<Value> {
    // Read while the folders are still there.
    let worktrees = crate::worktrees::of_sessions(&state.home, doomed);
    // Claude Code's SessionEnd (reason `other`) for the session the
    // client closed, while its folder and cwd are still there; a
    // child agent's end is SubagentStop, never this.
    turn::session_end(&state.home, &state.server_cwd, &doomed[0], "other");
    for d in doomed {
        // Its watches and pending context.
        turn::child_turn_ended(&state.home, d);
        state.terminals.close_session(d);
        omnix::process::stop_session_jobs(d);
        for provider in state.providers.values() {
            provider.forget_session(d);
        }
        state.sessions.mcp().detach(d);
        state.sessions.remove_folder(d);
    }
    crate::worktrees::after_delete(worktrees, discard)
}

/// A decision's 409. A `trust` proposal lives in this
/// process's memory alone, so one a restart left in the log can no longer
/// be answered: the 409 says to start the turn again, which asks anew.
/// One decision on a parked call: `POST /sessions/{id}/decisions`' body,
/// and the plugin host's (`plugins.rs`' `AppHost::decide`).
pub(crate) struct Decide {
    pub tool_call_id: String,
    pub allow: bool,
    pub remember: bool,
    pub note: Option<String>,
    /// `plugin:<id>` for a plugin's decision: never
    /// remembered, never a hooks trust answer, logged as the `decision`
    /// item's `origin`.
    pub decided_by: Option<String>,
    /// The deciding plugin's turn gate (`plugins.rs`' `Entry::open`),
    /// read again once the park is waited out and held across the
    /// resume, so a decide never resumes a turn after its plugin's
    /// disable returned.
    pub open: Option<Arc<Mutex<bool>>>,
}

/// `POST /sessions/{id}/decisions` past its body, for a session whose log
/// reads: waits for the park, takes it and resumes the turn on a thread of
/// its own. 204, or the route's 409; 403 for a plugin answering a trust
/// request.
async fn decide(state: &Arc<ServeState>, id: &str, d: Decide) -> SimpleResponse {
    let dir = state.home.join("runs").join(id);
    let tool_call_id = d.tool_call_id.as_str();
    // The loop logs `approval.needed` before its turn records `route`
    // and `usage` and parks, so a client answering the item at once
    // lands in that window: wait for the park instead of a 409.
    // A plugin's wait ends at once when its plugin is disabled meanwhile.
    let closed = || {
        d.open
            .as_ref()
            .is_some_and(|o| !*o.lock().unwrap_or_else(|p| p.into_inner()))
    };
    await_park(state, id, &dir, tool_call_id, &closed).await;
    if d.decided_by.is_some() && turn::is_trust_park(&dir, tool_call_id) {
        return SimpleResponse::json(
            403,
            json!({"error": "a hooks trust request is the user's to answer"}),
        );
    }
    // Held from here to the resume, as `AppHost::start_turn` holds it, so
    // a disable either lands before (a 404) or after the resume, whose
    // turn it then meets in its sweep.
    let gate = d
        .open
        .as_ref()
        .map(|o| o.lock().unwrap_or_else(|p| p.into_inner()));
    if gate.as_ref().is_some_and(|open| !**open) {
        return SimpleResponse::json(404, json!({"error": "the plugin was disabled"}));
    }
    // A plugin's answer is never remembered: that stays the user's.
    let remember = d.remember && d.decided_by.is_none();
    // The person's words to the model beside the answer, kept on
    // the `decision` item and, on a denial, in the call's result.
    let note = d
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    // The park is taken and the session marked running in one lock, so a
    // turn's end never lands between the two.
    let (parked, generation) = match state.sessions.resume_parked(id, tool_call_id) {
        Ok(resumed) => resumed,
        Err(error) => return decision_conflict(&dir, tool_call_id, error),
    };
    let ctx = turn::DecisionContext {
        home: state.home.clone(),
        id: id.to_string(),
        tool_call_id: tool_call_id.to_string(),
        allow: d.allow,
        remember,
        note,
        decided_by: d.decided_by,
        router: state.router.clone(),
        providers: state.providers.clone(),
        prices: state.prices.clone(),
        sessions: state.sessions.clone(),
        server_cwd: state.server_cwd.clone(),
        brain_workspace: state.cfg.brain.workspace.clone(),
        bridge_waiters: state.bridge_waiters.clone(),
        bridge_park: parked.bridge,
        generation,
    };
    let idle = IdleCtx::of_state(state);
    let sid = id.to_string();
    std::thread::spawn(move || {
        let began = idle_generation(&sid);
        turn::resume_turn(ctx);
        idle_compact(&idle, &sid, began);
    });
    drop(gate);
    SimpleResponse::status_only(204)
}

/// `decide` for the plugin host: `Ok` for its 204, else the status and the
/// route's `{error}` sentence.
pub(crate) async fn decide_for_plugin(
    state: &Arc<ServeState>,
    id: &str,
    d: Decide,
) -> Result<(), (u16, String)> {
    let r = decide(state, id, d).await;
    if r.status == 204 {
        return Ok(());
    }
    let error = serde_json::from_slice::<Value>(&r.body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("refused with status {}", r.status));
    Err((r.status, error))
}

fn decision_conflict(dir: &Path, tool_call_id: &str, error: impl Into<String>) -> SimpleResponse {
    let error = if turn::is_trust_park(dir, tool_call_id) {
        "This trust request was asked before the server restarted, so it can no longer be answered: start the turn again and it asks anew.".to_string()
    } else {
        error.into()
    };
    SimpleResponse::json(409, json!({ "error": error }))
}

/// `GET /trust?cwd=`: the folder's project, its hooks and whether they are
/// trusted at their present hash.
fn trust_of(omnix_home: &Path, cwd: &Path) -> Value {
    let home = turn::user_home();
    let loaded = omnix::conventions::settings::load(cwd, &home);
    let project = omnix::conventions::hooks::project_hooks(&loaded, cwd, &home);
    crate::desk::project_trust(omnix_home, project.as_ref(), cwd)
}

/// `POST /trust {root, hooks_hash, trust}`: the user's answer, written to
/// `~/.omnix/trust.json` (`hooks::set_trust`), which every turn waiting on
/// that root at that hash reads.
fn post_trust(omnix_home: &Path, body: &[u8]) -> SimpleResponse {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return SimpleResponse::json(400, json!({"error": "bad json"}));
    };
    if body["kind"] == "mcp" {
        return answer(crate::mcp_routes::post_trust(omnix_home, &body));
    }
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    // `kind: "mods"` answers for the project's mods
    // (`mods_hash`), beside its hooks.
    let mods = text("kind") == Some("mods");
    let key = if mods { "mods_hash" } else { "hooks_hash" };
    let (Some(root), Some(hash)) = (text("root"), text(key)) else {
        return SimpleResponse::json(
            400,
            json!({"error": format!("root and {key} are required")}),
        );
    };
    let Some(trusted) = body.get("trust").and_then(Value::as_bool) else {
        return SimpleResponse::json(400, json!({"error": "trust must be true or false"}));
    };
    let set = if mods {
        omnix::conventions::hooks::set_mods_trust
    } else {
        omnix::conventions::hooks::set_trust
    };
    match set(omnix_home, root, hash, trusted) {
        Ok(at) => {
            let mut answer = json!({"root": root, key: hash, "trusted": trusted});
            if mods {
                answer["kind"] = json!("mods");
            }
            if let Some(at) = at {
                answer["at"] = json!(at);
            }
            SimpleResponse::json(200, answer)
        }
        Err(e) => SimpleResponse::json(
            500,
            json!({"error": format!("could not write the trust store: {e}")}),
        ),
    }
}

/// `<home>/config.toml` as it stands now, the boot config when it will not
/// read: the CLI routes read what `GET /doctor` reads, and
/// a config that reads seeds the live claude environment again, so a hand
/// edit of `[providers.claude_code.env]` reaches the next spawn.
fn live_config(state: &ServeState) -> Config {
    let _config = crate::account::config_lock();
    match Config::load(&state.home) {
        Ok(cfg) => {
            crate::account::reseed_claude_env(&cfg);
            cfg
        }
        Err(_) => state.cfg.clone(),
    }
}

/// A `desk.rs` answer as a response.
fn answer((status, body): crate::desk::Answer) -> SimpleResponse {
    SimpleResponse::json(status, body)
}

/// An answer whose 404 carries no body, as every other
/// `/sessions/{id}/...` route's does.
fn sessions_answer((status, body): crate::desk::Answer) -> SimpleResponse {
    match (status, body) {
        (404, Value::Null) => SimpleResponse::status_only(404),
        (status, body) => SimpleResponse::json(status, body),
    }
}

/// A `desk.rs` route that blocks (a CLI, a probe, a download, a
/// recording), run off the async runtime.
async fn blocking(work: impl FnOnce() -> crate::desk::Answer + Send + 'static) -> SimpleResponse {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => answer(done),
        Err(_) => SimpleResponse::json(500, json!({"error": "the request failed"})),
    }
}

/// A delete's 409 for `refusal`, whose `refused` field (`busy` or `undo`)
/// a client matches instead of the sentence.
fn refused(refusal: Refusal) -> SimpleResponse {
    let refused = match refusal {
        Refusal::Busy => "busy",
        Refusal::Undoing => "undo",
        Refusal::Changed => "changed",
    };
    SimpleResponse::json(
        409,
        json!({"error": refusal_sentence(refusal), "refused": refused}),
    )
}

/// A delete's refusal as the 409 states it, for the route and the plugin
/// host alike.
pub(crate) fn refusal_sentence(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Busy => "the session is running or waiting on a decision",
        Refusal::Undoing => "an undo is running; delete the session once it ends",
        Refusal::Changed => "the session changed while the delete was planned",
    }
}

/// How long a delete's later pass waits for an undo on a child found after
/// its parent was tombstoned before it tombstones the child anyway.
const UNDO_WAIT: Duration = Duration::from_secs(10);

/// Tombstones children found after their parent was, where a 409 would
/// leave the parent half deleted. Each goes on its own, so one child's undo
/// never holds back another: a running turn is stopped at once, as under
/// `?force=1`. An undo still writing a child's files is waited out, up to
/// `UNDO_WAIT`, so they are not cut off half written; past it that child
/// goes anyway (`Force::All`) and the undo's writes may stop partway.
async fn tombstone_after_parent(sessions: &Sessions, ids: &[String]) -> Vec<String> {
    let mut parked = Vec::new();
    // `Force::Turns` refuses only for an undo (`Refusal::Undoing`).
    let mut try_one = |id: &String| match sessions.tombstone(std::slice::from_ref(id), Force::Turns)
    {
        Ok(p) => {
            parked.extend(p);
            false
        }
        Err(_) => true,
    };
    let mut undoing: Vec<String> = ids.iter().filter(|&id| try_one(id)).cloned().collect();
    let start = std::time::Instant::now();
    while !undoing.is_empty() && start.elapsed() < UNDO_WAIT {
        tokio::time::sleep(Duration::from_millis(50)).await;
        undoing.retain(&mut try_one);
    }
    parked.extend(sessions.tombstone(&undoing, Force::All).unwrap_or_default());
    parked
}

/// Appends every row under any id in `doomed`, at any depth, parents first.
fn add_children(rows: &[Value], doomed: &mut Vec<String>) {
    let mut next = 0;
    while next < doomed.len() {
        for row in rows {
            if row["parent"] == doomed[next].as_str()
                && let Some(child) = row["id"].as_str()
                && !doomed.iter().any(|d| d == child)
            {
                doomed.push(child.to_string());
            }
        }
        next += 1;
    }
}

/// One decoded attachment from a turn's body, accepted and not yet stored.
pub(crate) struct Upload {
    name: String,
    mime: String,
    bytes: Vec<u8>,
}

const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Extensions read as text whatever type the client named (a browser names
/// most source files `application/octet-stream` or nothing at all).
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "json", "jsonl", "toml", "yaml", "yml", "csv", "log", "ini", "cfg", "xml", "html",
    "css", "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "java", "kt", "c", "h", "cc",
    "cpp", "hpp", "cs", "rb", "php", "swift", "dart", "lua", "sh", "ps1", "bat", "sql",
];

/// `attachments: [{name, mime, data}]` off a turn's body, or the 400's
/// message naming the file and why it was refused (`docs/omnix.md` 4.10's
/// "Attachments").
fn parse_attachments(body: &Value) -> Result<Vec<Upload>, String> {
    let list = match body.get("attachments") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err("attachments must be a list".into()),
    };
    if list.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "at most {MAX_ATTACHMENTS} attachments per turn, this one has {}",
            list.len()
        ));
    }
    list.iter()
        .map(|a| {
            let name = a["name"].as_str().unwrap_or_default().to_string();
            if name.is_empty() {
                return Err("an attachment has no name".to_string());
            }
            let data = a["data"]
                .as_str()
                .ok_or_else(|| format!("{name}: no data"))?;
            let too_big = || format!("{name}: over the 10 MB limit");
            if data.len() / 4 * 3 > MAX_ATTACHMENT_BYTES + 3 {
                return Err(too_big());
            }
            let bytes = browser_sidecar::base64_decode(data)
                .map_err(|_| format!("{name}: data is not base64"))?;
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                return Err(too_big());
            }
            let mime = accepted_mime(&name, a["mime"].as_str().unwrap_or_default(), &bytes)?;
            Ok(Upload { name, mime, bytes })
        })
        .collect()
}

fn accepted_mime(name: &str, mime: &str, bytes: &[u8]) -> Result<String, String> {
    let mime = mime.to_ascii_lowercase();
    if IMAGE_MIMES.contains(&mime.as_str()) {
        let signed = match mime.as_str() {
            "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "image/gif" => bytes.starts_with(b"GIF8"),
            _ => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        };
        return if signed {
            Ok(mime)
        } else {
            Err(format!("{name}: the bytes are not a valid {mime} file"))
        };
    }
    if mime.starts_with("text/") || mime == "application/json" {
        return Ok(mime);
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if TEXT_EXTENSIONS.contains(&ext.as_str()) {
        return Ok("text/plain".into());
    }
    let named = if mime.is_empty() {
        "an unknown type"
    } else {
        mime.as_str()
    };
    Err(format!(
        "{name}: {named} is not accepted, only png, jpeg, gif and webp images or text files"
    ))
}

/// A file name with nothing but `[A-Za-z0-9._-]` in it, no leading dot, at
/// most 80 characters kept from its end (so the extension survives): what a
/// stored attachment is named after, so the attachments route can refuse
/// anything else outright.
fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    let cut = &trimmed[trimmed.len().saturating_sub(80)..];
    if cut.is_empty() {
        "file".into()
    } else {
        cut.to_string()
    }
}

/// Whether `id` names a folder under `<home>/runs` in its one canonical
/// spelling. Every run id is `ids::new_run_id`'s lowercase hex, so the shape
/// alone refuses what a path lookup would let through: NTFS and default APFS
/// ignore case and Windows drops a trailing dot, so `6AB9...` or `6ab9....`
/// would open the real run's folder while every later step (children, the
/// busy check, the tombstone, the broadcast) compares ids as strings and
/// finds nothing; `..`, a separator, an 8.3 short name or a `:stream` suffix
/// are refused the same way, with no directory scan.
fn is_run_folder(home: &Path, id: &str) -> bool {
    ids::is_run_id(id) && home.join("runs").join(id).is_dir()
}

/// Writes each upload to `<dir>/attachments/<turn>-<n>-<safe name>` and
/// returns what the `user` item logs for it: `{name, mime, path, bytes}`,
/// never the base64.
fn store_attachments(dir: &Path, turn_id: &str, uploads: Vec<Upload>) -> Result<Vec<Value>> {
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    let folder = dir.join("attachments");
    std::fs::create_dir_all(&folder)?;
    uploads
        .into_iter()
        .enumerate()
        .map(|(n, u)| {
            let path = folder.join(format!("{turn_id}-{}-{}", n + 1, safe_name(&u.name)));
            std::fs::write(&path, &u.bytes)?;
            Ok(json!({
                "name": u.name,
                "mime": u.mime,
                "path": path.display().to_string(),
                "bytes": u.bytes.len(),
            }))
        })
        .collect()
}

/// `GET /sessions/{id}/attachments/{file}`: one stored attachment's bytes.
/// Both segments must be plain names, so `..` or an encoded separator never
/// leaves the session's own attachments folder; anything else is a 404.
fn serve_attachment(state: &ServeState, id: &str, file: &str) -> SimpleResponse {
    if !ids::is_plain_name(id) || !ids::is_plain_name(file) {
        return SimpleResponse::status_only(404);
    }
    let path = state
        .home
        .join("runs")
        .join(id)
        .join("attachments")
        .join(file);
    let Ok(bytes) = std::fs::read(&path) else {
        return SimpleResponse::status_only(404);
    };
    let ext = file
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "text/plain; charset=utf-8",
    };
    SimpleResponse {
        status: 200,
        headers: vec![
            ("Content-Type".into(), mime.into()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
        ],
        body: bytes,
    }
}

/// The bundle `turn::bridge_tool_call`/`turn::bridge_permission_decide` need,
/// built fresh per request from the shared server state.
fn bridge_ctx(state: &Arc<ServeState>, id: &str) -> turn::BridgeToolContext {
    turn::BridgeToolContext {
        home: state.home.clone(),
        id: id.to_string(),
        router: state.router.clone(),
        providers: state.providers.clone(),
        prices: state.prices.clone(),
        sessions: state.sessions.clone(),
        server_cwd: state.server_cwd.clone(),
        brain_workspace: state.cfg.brain.workspace.clone(),
    }
}

/// Registers `tool_call_id`'s waiter *before* the caller does anything that
/// could park it (`turn::BridgeWaiters`'s own doc explains why the order
/// matters): a decision that lands between the park and the registration
/// would otherwise find nobody to answer.
fn register_bridge_waiter(
    state: &Arc<ServeState>,
    tool_call_id: &str,
) -> tokio::sync::oneshot::Receiver<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    state
        .bridge_waiters
        .lock()
        .unwrap()
        .insert(tool_call_id.to_string(), tx);
    rx
}

const BRIDGE_DECISION_TIMEOUT: Duration = Duration::from_secs(600);

/// Blocks the bridge route's own HTTP response on a parked call's decision,
/// up to ten minutes (`docs/omnix.md` 4.16): `turn::resume_bridge_decision`
/// sends the outcome the moment `POST .../decisions` answers it; a timeout
/// with nobody answering reads as a denial, the shape both bridge routes'
/// callers already expect (`content`/`is_error` for a tool call, `allow`/
/// `reason` for a permission request; returning both means neither caller
/// has to special-case a timeout).
async fn wait_bridge(
    state: &Arc<ServeState>,
    id: &str,
    tool_call_id: &str,
    rx: tokio::sync::oneshot::Receiver<Value>,
) -> Value {
    wait_bridge_for(state, id, tool_call_id, rx, BRIDGE_DECISION_TIMEOUT).await
}

/// `wait_bridge` with its bound. A timeout also takes back the session's
/// park on this call and reads it `running` again (`unpark_running`): the
/// CLI read the denial and goes on, so a decision landing later is a 409,
/// never a resume, and no second turn starts beside the CLI's.
async fn wait_bridge_for(
    state: &Arc<ServeState>,
    id: &str,
    tool_call_id: &str,
    rx: tokio::sync::oneshot::Receiver<Value>,
    bound: Duration,
) -> Value {
    let outcome = match tokio::time::timeout(bound, rx).await {
        Ok(Ok(v)) => v,
        _ => {
            if state.sessions.unpark_running(id, tool_call_id) {
                let dir = state.home.join("runs").join(id);
                turn::close_timed_out_park(&dir, &state.sessions, id, tool_call_id);
            }
            let reason = "timed out waiting for a decision";
            json!({"content": reason, "is_error": true, "allow": false, "reason": reason})
        }
    };
    // Cleared either way: a real decision already removed it, and a timeout
    // must not leave a stale sender for a decision that lands after this
    // request has already answered its own caller.
    state.bridge_waiters.lock().unwrap().remove(tool_call_id);
    outcome
}

/// A page of the log when `GET /sessions/{id}/log` names no `limit`.
const LOG_PAGE: u64 = 500;
/// The most items one page returns; a larger `limit` reads as this.
const LOG_PAGE_MAX: u64 = 1000;

/// `GET /sessions/{id}/log?after=<seq>&limit=<n>`: the
/// items above `after`, oldest first, at most `limit`, never the header, and
/// whether more remain past them.
fn serve_log_page(state: &Arc<ServeState>, id: &str, query: &str) -> SimpleResponse {
    let params = parse_query(query);
    let number = |key: &str| params.get(key).map(|v| v.parse::<u64>()).transpose();
    let (Ok(after), Ok(limit)) = (number("after"), number("limit")) else {
        let error = json!({"error": "after and limit must be whole numbers"});
        return SimpleResponse::json(400, error);
    };
    let limit = match limit {
        Some(0) => return SimpleResponse::json(400, json!({"error": "limit must be at least 1"})),
        Some(n) => n.min(LOG_PAGE_MAX),
        None => LOG_PAGE,
    } as usize;
    let after = after.unwrap_or(0);
    state.sessions.reopen(id);
    // Read from the first item above `after`, never the whole log.
    let dir = state.home.join("runs").join(id);
    let Some(offset) = state.sessions.log_offset(id, after) else {
        return SimpleResponse::status_only(404);
    };
    let Ok((items, _, _)) = log::read_from(&dir, offset) else {
        return SimpleResponse::status_only(404);
    };
    let mut page: Vec<Value> = items
        .into_iter()
        .filter(|i| i["seq"].as_u64().is_some_and(|s| s > after))
        .collect();
    let more = page.len() > limit;
    page.truncate(limit);
    SimpleResponse::json(200, json!({"items": page, "more": more}))
}

/// Where a session stream resumes: the `seq` after
/// which items are sent. `Last-Event-ID`, which an `EventSource` sends on
/// its own reconnect, wins over `?after=`, since the URL keeps the first
/// connect's; neither, or 0, replays the whole log, header first. `None`
/// for a value that is not a whole number.
fn resume_point(last_event_id: Option<&str>, query: &str) -> Option<u64> {
    let params = parse_query(query);
    match last_event_id.or(params.get("after").map(String::as_str)) {
        None => Some(0),
        Some(v) if v.trim().is_empty() => Some(0),
        Some(v) => v.trim().parse().ok(),
    }
}

async fn serve_events(
    mut stream: TcpStream,
    state: Arc<ServeState>,
    id: String,
    resume: Option<u64>,
) {
    let dir = state.home.join("runs").join(&id);
    if state.sessions.is_deleted(&id) || !is_run_folder(&state.home, &id) {
        respond(&mut stream, SimpleResponse::status_only(404)).await;
        return;
    }
    let Some(after) = resume else {
        let error = json!({"error": "Last-Event-ID, or after when no Last-Event-ID is sent, must be a whole number"});
        respond(&mut stream, SimpleResponse::json(400, error)).await;
        return;
    };
    state.sessions.reopen(&id);
    // Subscribed before the log is read: an item logged in between is in
    // the read, the broadcast or both, and `follow` drops the copy.
    let mut rx = state.sessions.sender(&id).subscribe();
    // A resume reads from the first item above `after`, every item as
    // written, never the whole log; a whole replay reads from the header
    // with each run of deltas merged (`log::read_coalesced`).
    let read = if after == 0 {
        log::read_coalesced(&dir).ok()
    } else {
        state
            .sessions
            .log_offset(&id, after)
            .and_then(|o| log::read_from(&dir, o).ok())
            .map(|(items, _, _)| items)
    };
    let Some(items) = read else {
        respond(&mut stream, SimpleResponse::status_only(404)).await;
        return;
    };
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n",
    );
    let mut sent = after;
    for item in &items {
        let seq = item["seq"].as_u64();
        // The header (no `seq`) only on a whole replay.
        if seq.map_or(after > 0, |s| s <= after) {
            continue;
        }
        let (kind, data) = split_log_item(item);
        out.push_str(&sse_frame(seq, &kind, &data));
        sent = sent.max(seq.unwrap_or(0));
        // The replay goes out in a few large writes, never one per item.
        if out.len() >= REPLAY_CHUNK {
            if stream.write_all(out.as_bytes()).await.is_err() {
                return;
            }
            out.clear();
        }
    }
    if stream.write_all(out.as_bytes()).await.is_err() {
        return;
    }
    let index = Some((state.sessions.clone(), id.clone()));
    follow(&mut stream, &mut rx, &dir, index, sent).await;
}

/// The live half of a session stream: each broadcast
/// item above `floor`, the last `seq` the replay sent, with its `seq` as
/// the frame's id, so none is sent twice. A receiver the broadcast left
/// behind sends `stream.lagged {from, to}`, `from` the highest `seq` sent
/// and `to` the log's last then, and goes on above `to`; the client reads
/// the gap from `GET /sessions/{id}/log?after=<from>`. Returns when the
/// client is gone or the channel closes.
async fn follow<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    rx: &mut tokio::sync::broadcast::Receiver<crate::session::LogEvent>,
    dir: &Path,
    index: Option<(Sessions, String)>,
    mut floor: u64,
) {
    use tokio::sync::broadcast::error::RecvError;
    let mut last = floor;
    loop {
        tokio::select! {
            recvd = rx.recv() => {
                match recvd {
                    Ok(event) => {
                        if event.seq != 0 && event.seq <= floor {
                            continue;
                        }
                        let seq = (event.seq != 0).then_some(event.seq);
                        if write_item_sse(stream, seq, &event.kind, &event.data).await.is_err() {
                            return;
                        }
                        last = last.max(event.seq);
                    }
                    Err(RecvError::Lagged(_)) => {
                        let (at, index) = (dir.to_path_buf(), index.clone());
                        let (to, gap) = tokio::task::spawn_blocking(move || read_gap(&at, index, last))
                            .await
                            .unwrap_or((last, Vec::new()));
                        if to > last {
                            // Only the droppable kinds
                            // are left to the client's gap read; every
                            // other item follows the notice, in order.
                            let (must, dropped): (Vec<Value>, Vec<Value>) = gap
                                .into_iter()
                                .partition(|i| !DROPPABLE.contains(&i["item"].as_str().unwrap_or_default()));
                            let notice = json!({"from": last, "to": to, "dropped": dropped.len()});
                            let mut out = sse_frame(None, "stream.lagged", &notice);
                            for item in &must {
                                let (kind, data) = split_log_item(item);
                                out.push_str(&sse_frame(item["seq"].as_u64(), &kind, &data));
                            }
                            if stream.write_all(out.as_bytes()).await.is_err() {
                                return;
                            }
                            last = to;
                        }
                        floor = floor.max(last);
                    }
                    Err(RecvError::Closed) => return,
                }
            }
            _ = tokio::time::sleep(HEARTBEAT) => {
                if stream.write_all(b": keep-alive\n\n").await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The item kinds a lagged stream may leave out: each is
/// a step toward an item that is still sent (a delta toward its finished
/// reply or result) or a running count the row also carries.
const DROPPABLE: [&str; 4] = ["text.delta", "reasoning", "tool.delta", "usage"];

/// The log's last `seq` now, and the items above `after` up to it, read
/// from `after`'s offset when the session's index is given.
fn read_gap(dir: &Path, index: Option<(Sessions, String)>, after: u64) -> (u64, Vec<Value>) {
    let to = log::last_seq(dir);
    let offset = index
        .and_then(|(sessions, id)| sessions.log_offset(&id, after))
        .unwrap_or(0);
    let items = log::read_from(dir, offset)
        .map(|(items, _, _)| items)
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i["seq"].as_u64().is_some_and(|s| s > after && s <= to))
        .collect();
    (to, items)
}

/// `GET /terminals/{tid}/events`: raw pty output, base64 wrapped one chunk
/// per SSE `data:` line (`event: output`, `{"data": "<base64>"}`), so binary
/// bytes (control sequences, non-UTF8) survive the same text framing every
/// other event on this server already uses. A closed or unknown terminal is
/// a 404, same as `GET .../events` for a session that never ran.
async fn serve_terminal_events(mut stream: TcpStream, state: Arc<ServeState>, id: String) {
    let Some(handle) = state.terminals.get(&id) else {
        respond(&mut stream, SimpleResponse::status_only(404)).await;
        return;
    };
    let mut rx = handle.subscribe();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    loop {
        if handle.is_closed() {
            let _ = write_sse(&mut stream, "closed", &json!({})).await;
            return;
        }
        tokio::select! {
            recvd = rx.recv() => {
                match recvd {
                    Ok(chunk) => {
                        let data = json!({"data": browser_sidecar::base64_encode(&chunk)});
                        if write_sse(&mut stream, "output", &data).await.is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let _ = write_sse(&mut stream, "closed", &json!({})).await;
                        return;
                    }
                }
            }
            _ = tokio::time::sleep(HEARTBEAT) => {
                if stream.write_all(b": keep-alive\n\n").await.is_err() {
                    return;
                }
            }
        }
    }
}

/// `GET /events`: one `text/event-stream` for the whole server, `session.
/// list` (the same rows `GET /sessions` returns) replayed once, then a live
/// `session.changed` for every row `Sessions::notify` publishes, from the
/// same firehose `GET .../wait` also reads (`docs/omnix.md` 4.10).
async fn serve_firehose(
    mut stream: TcpStream,
    state: Arc<ServeState>,
    query: &str,
    principal: &crate::remote::Principal,
) {
    let mut rx = state.sessions.subscribe_firehose();
    // The client's surface and width (`?surface=terminal|desktop
    // &columns=<n>`), its `mod.*` frames subscribed before its snapshot is
    // taken, so none falls between.
    let params = parse_query(query);
    let surface = match params.get("surface").map(String::as_str) {
        Some("terminal") => "terminal",
        _ => "desktop",
    };
    let columns = params
        .get("columns")
        .and_then(|c| c.parse::<u64>().ok())
        .filter(|c| (1..=10_000).contains(c));
    let mut mods_rx = state.mod_frames.subscribe();
    // A paired phone gets none of it: the mods are the desktop's (their
    // names, folders, errors and drawings).
    let phone = !matches!(principal, crate::remote::Principal::Loopback);
    let client = if phone {
        crate::mods_routes::Client::none()
    } else {
        crate::mods_routes::Client::connect(&state, surface, columns).await
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if write_sse(
        &mut stream,
        "session.list",
        &json!(state.sessions.list_rows()),
    )
    .await
    .is_err()
    {
        return;
    }
    for frame in &client.snapshot {
        let out = sse_frame(
            None,
            frame["event"].as_str().unwrap_or("mod.ui"),
            &frame["data"],
        );
        if stream.write_all(out.as_bytes()).await.is_err() {
            return;
        }
    }
    firehose_live(
        &mut stream,
        &mut rx,
        &state.sessions,
        (!phone).then_some((&mut mods_rx, &client)),
    )
    .await;
    drop(client);
}

/// The live half of `GET /events`: each frame's shared text as it comes. A
/// subscriber the broadcast left behind gets `stream.lagged {dropped}` and
/// then a fresh `session.list`, which every client takes whole, so no row
/// stays stale and no deletion is missed.
async fn firehose_live<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    rx: &mut tokio::sync::broadcast::Receiver<Arc<crate::session::Fire>>,
    sessions: &Sessions,
    mut mods: Option<(
        &mut tokio::sync::broadcast::Receiver<Arc<Value>>,
        &crate::mods_routes::Client,
    )>,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        // A `mod.*` frame, written when it is for this client
        // (every surface, its own, its width, or it alone); a client the
        // broadcast left behind gets its whole snapshot again, so no
        // drawing or close is missed.
        let mod_frame = async {
            match mods.as_mut() {
                Some((mods_rx, _)) => mods_rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            got = mod_frame => {
                match got {
                    Ok(frame) => {
                        let mine = mods.as_ref().is_some_and(|(_, client)| client.wants(&frame));
                        if mine {
                            let out = sse_frame(None, frame["event"].as_str().unwrap_or("mod.ui"), &frame["data"]);
                            if stream.write_all(out.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let again = match mods.as_ref() {
                            Some((_, client)) => client.again().await,
                            None => Vec::new(),
                        };
                        let mut out = String::new();
                        for frame in &again {
                            out.push_str(&sse_frame(None, frame["event"].as_str().unwrap_or("mod.ui"), &frame["data"]));
                        }
                        if stream.write_all(out.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => mods = None,
                }
            }
            recvd = rx.recv() => {
                match recvd {
                    Ok(fire) => {
                        if stream.write_all(fire.sse().as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(dropped)) => {
                        let list = sessions.clone();
                        let rows = tokio::task::spawn_blocking(move || list.list_rows())
                            .await
                            .unwrap_or_default();
                        let mut out = sse_frame(None, "stream.lagged", &json!({"dropped": dropped}));
                        out.push_str(&sse_frame(None, "session.list", &json!(rows)));
                        if stream.write_all(out.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => return,
                }
            }
            _ = tokio::time::sleep(HEARTBEAT) => {
                if stream.write_all(b": keep-alive\n\n").await.is_err() {
                    return;
                }
            }
        }
    }
}

const DEFAULT_WAIT_SECS: u64 = 30;
const MAX_WAIT_SECS: u64 = 300;

fn parse_query(qs: &str) -> BTreeMap<String, String> {
    qs.split('&')
        .filter(|s| !s.is_empty())
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), percent_decode(v)))
        .collect()
}

/// Just enough percent-decoding for a query value that names a filesystem
/// path (`cwd` on `GET /launch-config`, below): `%XX` bytes and `+` as a
/// space, the same minimal decode a browser's `URLSearchParams` already did
/// for every other query value this server has read so far, none of which
/// happened to need it until a Windows path with a space in it did.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && hex.iter().all(u8::is_ascii_hexdigit)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `GET /launch-config?cwd=<path>` (`docs/omnix.md` 4.10): the
/// same shape the Tauri app's own `launch_config` command returns
/// (`apps/omnix-desktop/src/commands.rs`) over `<cwd>/.claude/launch.json`,
/// mirrored here so a client that only ever talks to this server (never the
/// Tauri IPC) can still read a project's dev server entries. Empty for a
/// missing or malformed file, exactly as the desktop command reads it; a
/// missing `cwd` is a 400, since there is no server-wide default to fall
/// back to the way `POST /sessions`' own `cwd` falls back to `server_cwd`.
fn serve_launch_config(query: &str) -> SimpleResponse {
    let params = parse_query(query);
    let Some(cwd) = params.get("cwd") else {
        return SimpleResponse::json(400, json!({"error": "cwd is required"}));
    };
    SimpleResponse::json(200, json!(launch_config_at(Path::new(cwd))))
}

#[derive(serde::Serialize)]
struct LaunchEntry {
    name: String,
    port: Option<u16>,
    url: Option<String>,
}

/// Reads `<cwd>/.claude/launch.json`'s `configurations` array, keeping only
/// `name`, `port` and `url`: the command line stays on disk, this route
/// never starts anything: starting a process stays a Tauri command
/// (`docs/omnix.md` 4.10's `GET /launch-config` row). A missing file, unreadable JSON, or an
/// entry with no `name` at all reads as absent rather than a hard error, the
/// same "missing is empty" rule `commands::launch_config_at` already uses.
fn launch_config_at(cwd: &Path) -> Vec<LaunchEntry> {
    let Ok(text) = std::fs::read_to_string(cwd.join(".claude").join("launch.json")) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value["configurations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(LaunchEntry {
                name: c["name"].as_str()?.to_string(),
                port: c["port"].as_u64().and_then(|p| u16::try_from(p).ok()),
                url: c["url"].as_str().map(String::from),
            })
        })
        .collect()
}

/// Whether the log's last open question is `approval.needed` for
/// `tool_call_id`, with no `decision`, `turn.done`, `error` or result of
/// that call after it. A hook's own line (`error` with `hook: true`, a
/// Notification hook's message as the card appears) settles nothing, nor
/// does a notice (`notice: true`, the env scrub's as that hook runs); a
/// `tool.result` of the call (closed `timed_out` or `aborted`) does, so a
/// late decision for it is a 409 at once.
fn asks_for(items: &[Value], tool_call_id: &str) -> bool {
    items
        .iter()
        .rev()
        .find(|i| {
            matches!(
                i["item"].as_str(),
                Some("approval.needed" | "decision" | "turn.done")
            ) || (i["item"] == "error" && i["data"]["hook"] != true && i["data"]["notice"] != true)
                || (i["item"] == "tool.result" && i["data"]["id"] == tool_call_id)
        })
        .is_some_and(|i| {
            i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id
        })
}

/// Waits, up to ten seconds, while `id`'s turn is still running on its way
/// to the park its `approval.needed` for `tool_call_id` announced. Every park
/// (the own loop's, a trust proposal's in `turn.rs`'s `park_for_trust`, a
/// bridge's) is registered after its item is sent, so this wait is what lets
/// a client answer the item the moment it arrives. The log
/// is read again on every wakeup, so a second decision for a call another
/// request just decided (its resumed turn logs `decision`) stops waiting
/// at once instead of holding a connection while that turn runs.
async fn await_park(
    state: &Arc<ServeState>,
    id: &str,
    dir: &Path,
    tool_call_id: &str,
    closed: &(dyn Fn() -> bool + Sync),
) {
    let mut rx = state.sessions.subscribe_firehose();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while state.sessions.parked(id).is_none()
        && !closed()
        && state.sessions.is_running(id)
        && tokio::time::Instant::now() < deadline
        && log::read(dir).is_ok_and(|items| asks_for(&items, tool_call_id))
    {
        // The firehose wakes this at the park; the short sleep covers a
        // notify that could not build its row.
        tokio::select! {
            _ = rx.recv() => {}
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

/// How long a post for the next turn waits for the last turn's end once
/// its `turn.done` is logged (`await_turn_end`). That end follows the item
/// within microseconds; past this cap it is stuck, and the post is a 409
/// saying so (`STUCK_END`).
const TURN_END_CAP: Duration = Duration::from_secs(2);

/// The 409 of a post whose wait for the last turn's end ran out.
const STUCK_END: &str = "the last turn logged turn.done but its end has not landed after 2 s, so a turn is still running";

/// Waits, up to `TURN_END_CAP`, while `id`'s turn has logged `turn.done`
/// but its thread has not ended it yet (`Sessions::ending`), so a post sent
/// the moment the item arrived starts rather than meeting a 409. Awaited on
/// the firehose every end notifies, so no worker thread is held.
pub(crate) async fn await_turn_end(state: &Arc<ServeState>, id: &str) {
    let mut rx = state.sessions.subscribe_firehose();
    let deadline = tokio::time::Instant::now() + TURN_END_CAP;
    while state.sessions.ending(id) && tokio::time::Instant::now() < deadline {
        // The short sleep covers a notify that could not build its row.
        tokio::select! {
            _ = rx.recv() => {}
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
}

/// `GET /sessions/{id}/wait?until=<state>&timeout=<secs>`: a long poll that
/// answers 200 `{id, state}` the moment `id` reaches `until` (`idle`,
/// `parked` or `done`, `Sessions::wait_state`), or 408 `{state}` at the
/// timeout (default 30 s, capped at 300). Subscribes to the same firehose
/// `GET /events` follows rather than polling in a loop: a wakeup that is not
/// this session, or does not yet match `until`, just goes back to waiting.
async fn serve_wait(mut stream: TcpStream, state: Arc<ServeState>, id: String, query: &str) {
    let params = parse_query(query);
    let until = params.get("until").cloned().unwrap_or_default();
    if !matches!(until.as_str(), "idle" | "parked" | "done") {
        respond(
            &mut stream,
            SimpleResponse::json(400, json!({"error": "until must be idle, parked or done"})),
        )
        .await;
        return;
    }
    let timeout_secs = params
        .get("timeout")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_WAIT_SECS)
        .min(MAX_WAIT_SECS);

    // An alias of a real id (another case, a trailing dot) would read a
    // running session as idle: only the canonical id is known here too.
    if !is_run_folder(&state.home, &id) {
        respond(&mut stream, SimpleResponse::status_only(404)).await;
        return;
    }
    let Some(reached) = state.sessions.wait_state(&id, &until) else {
        respond(&mut stream, SimpleResponse::status_only(404)).await;
        return;
    };
    if reached {
        respond(
            &mut stream,
            SimpleResponse::json(200, json!({"id": id, "state": until})),
        )
        .await;
        return;
    }

    let mut rx = state.sessions.subscribe_firehose();
    let sleep = tokio::time::sleep(Duration::from_secs(timeout_secs));
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            recvd = rx.recv() => {
                match recvd {
                    Ok(fire) if fire.row["id"] == json!(id) => {
                        match state.sessions.wait_state(&id, &until) {
                            Some(true) => {
                                respond(
                                    &mut stream,
                                    SimpleResponse::json(200, json!({"id": id, "state": until})),
                                )
                                .await;
                                return;
                            }
                            // Deleted while waited on.
                            None => {
                                respond(&mut stream, SimpleResponse::status_only(404)).await;
                                return;
                            }
                            Some(false) => {}
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            () = &mut sleep => break,
        }
    }
    respond(
        &mut stream,
        SimpleResponse::json(408, json!({"state": until})),
    )
    .await;
}

fn split_log_item(item: &Value) -> (String, Value) {
    match item.get("item").and_then(Value::as_str) {
        Some(kind) => (
            kind.to_string(),
            item.get("data").cloned().unwrap_or(Value::Null),
        ),
        None => ("header".to_string(), item.clone()),
    }
}

async fn write_sse(stream: &mut TcpStream, kind: &str, data: &Value) -> std::io::Result<()> {
    write_item_sse(stream, None, kind, data).await
}

/// One SSE frame, with `id: <seq>` first for a log item, which an `EventSource`
/// sends back as `Last-Event-ID`.
async fn write_item_sse<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    seq: Option<u64>,
    kind: &str,
    data: &Value,
) -> std::io::Result<()> {
    stream
        .write_all(sse_frame(seq, kind, data).as_bytes())
        .await
}

/// [`write_item_sse`]'s frame as text.
fn sse_frame(seq: Option<u64>, kind: &str, data: &Value) -> String {
    let id = seq.map(|s| format!("id: {s}\n")).unwrap_or_default();
    format!("{id}event: {kind}\ndata: {data}\n\n")
}

/// How much of a replay is gathered before it is written.
const REPLAY_CHUNK: usize = 64 * 1024;

// ---- Ten reusable prompt slots ----------------------
//
// `GET /slots`, `PUT /slots/{n}`, `DELETE /slots/{n}` over
// `<home>/slots.json` (`docs/omnix.md` 4.10's "Prompt slots"). Every answer is the
// whole list, so a client redraws from what the server holds.

const SLOTS_FILE: &str = "slots.json";
const SLOT_COUNT: u64 = 10;

/// One write at a time, so two puts never lose one of them.
static SLOTS_LOCK: Mutex<()> = Mutex::new(());

/// The slot number in a path, 1 to 10: ASCII digits with no leading zero,
/// since `parse` alone takes `+3` and `03`.
fn slot_number(segment: &str) -> Result<u64, crate::desk::Answer> {
    Some(segment)
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0'))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=SLOT_COUNT).contains(n))
        .ok_or_else(|| (400, json!({"error": "a slot is numbered 1 to 10"})))
}

/// The ten slots as `slots.json` holds them, a missing file ten empty ones.
fn read_slots(home: &Path) -> Result<Vec<Value>, crate::desk::Answer> {
    let path = home.join(SLOTS_FILE);
    let mut slots: Vec<Value> = (1..=SLOT_COUNT)
        .map(|n| json!({"n": n, "text": "", "name": null}))
        .collect();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(slots),
        Err(e) => {
            let error = format!("could not read {} ({e})", path.display());
            return Err((500, json!({ "error": error })));
        }
    };
    let refuse = |why: String| {
        let error = format!(
            "{} does not parse ({why}); fix or delete it",
            path.display()
        );
        (500, json!({ "error": error }))
    };
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|e| refuse(e.to_string()))?;
    // A file of another shape is refused whole, never read as empty slots
    // that the next write would then save over it.
    let shape = || refuse("it is not {slots: [{n, text, name}]}".to_string());
    // Exactly ten entries, `n` 1 to 10 in order, as `write_slot` writes them.
    let Some(entries) = parsed
        .get("slots")
        .and_then(Value::as_array)
        .filter(|e| e.len() as u64 == SLOT_COUNT)
    else {
        return Err(shape());
    };
    for (slot, n) in entries.iter().zip(1..=SLOT_COUNT) {
        let name_ok = slot["name"].is_null() || slot["name"].is_string();
        let (true, Some(text), true) = (slot["n"] == n, slot["text"].as_str(), name_ok) else {
            return Err(shape());
        };
        slots[(n - 1) as usize] = json!({"n": n, "text": text, "name": slot["name"].as_str()});
    }
    Ok(slots)
}

fn slots_body(slots: Vec<Value>) -> Value {
    json!({ "slots": slots })
}

/// Slot `n` set to `text` (empty clears it) and the file rewritten.
fn write_slot(home: &Path, n: u64, text: &str, name: Option<&str>) -> crate::desk::Answer {
    let _held = SLOTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut slots = match read_slots(home) {
        Ok(slots) => slots,
        Err(refusal) => return refusal,
    };
    slots[(n - 1) as usize] = json!({"n": n, "text": text, "name": name});
    let body = slots_body(slots);
    let tmp = home.join(format!("{SLOTS_FILE}.tmp"));
    // On disk before the rename, so a crash never leaves an empty file
    // under the name.
    let written = std::fs::File::create(&tmp)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(&serde_json::to_vec_pretty(&body).unwrap_or_default())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, home.join(SLOTS_FILE)));
    match written {
        Ok(()) => (200, body),
        Err(e) => (
            500,
            json!({"error": format!("could not write {SLOTS_FILE}: {e}")}),
        ),
    }
}

fn get_slots(home: &Path) -> crate::desk::Answer {
    match read_slots(home) {
        Ok(slots) => (200, slots_body(slots)),
        Err(refusal) => refusal,
    }
}

fn put_slot(home: &Path, segment: &str, body: &[u8]) -> crate::desk::Answer {
    let n = match slot_number(segment) {
        Ok(n) => n,
        Err(refusal) => return refusal,
    };
    let shape = || (400, json!({"error": "the body is {text, name?}"}));
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) else {
        return shape();
    };
    let Some(text) = body.get("text").and_then(Value::as_str) else {
        return shape();
    };
    let name = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.as_str()),
        Some(_) => return shape(),
    };
    // ASCII whitespace only, the rule both clients trim by.
    if text.bytes().all(|b| b.is_ascii_whitespace()) {
        return (400, json!({"error": "a slot's text is empty"}));
    }
    write_slot(home, n, text, name)
}

fn delete_slot(home: &Path, segment: &str) -> crate::desk::Answer {
    match slot_number(segment) {
        Ok(n) => write_slot(home, n, "", None),
        Err(refusal) => refusal,
    }
}

#[cfg(test)]
mod sandbox_peer_tests {
    use super::*;

    /// A confined peer and a peer the server cannot
    /// identify are both refused, with a reason; only a known free peer
    /// passes.
    #[test]
    fn an_unidentified_or_confined_peer_is_refused_and_only_a_free_one_passes() {
        assert_eq!(refusal(Ok(false)), None);
        assert!(refusal(Ok(true)).unwrap().contains("sandboxed command"));
        let unknown = refusal(Err("no process owns the connection".into())).unwrap();
        assert!(unknown.starts_with(UNIDENTIFIED), "{unknown}");
        assert!(unknown.contains("no process owns"), "{unknown}");
    }

    /// A refusal sent before the request was read still reaches a client
    /// that sends its request only after the server answered and closed: the
    /// request then meets a closed socket, the reset it draws can take the
    /// answer with it (curl's exit 56).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_before_the_request_is_read_reaches_the_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            // A slow client: the request goes out late, then the answer is
            // read later still.
            tokio::time::sleep(Duration::from_millis(200)).await;
            c.write_all(b"GET /sessions HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut got = Vec::new();
            c.read_to_end(&mut got).await.map(|_| got)
        });
        let (mut s, _) = listener.accept().await.unwrap();
        refuse_unread(&mut s, SimpleResponse::json(403, json!({"error": "no"}))).await;
        drop(s);
        let got = client.await.unwrap().expect("the answer, not a reset");
        assert!(
            String::from_utf8_lossy(&got).starts_with("HTTP/1.1 403"),
            "{got:?}"
        );
    }

    /// Refuses one accepted connection and returns how long it took.
    async fn refuse_one(listener: &tokio::net::TcpListener) -> Duration {
        let (mut s, _) = listener.accept().await.unwrap();
        let start = std::time::Instant::now();
        refuse_unread(&mut s, SimpleResponse::json(403, json!({"error": "no"}))).await;
        start.elapsed()
    }

    /// A refused peer that declares a huge body and sends none of it gets
    /// its 403 at once, and its connection (and the slot it holds) is let go
    /// within the refusal's bound: the body is never read or buffered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_peer_declaring_a_huge_body_is_answered_and_let_go_within_the_bound() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(
                b"POST /sessions/x/turns HTTP/1.1\r\nHost: x\r\nContent-Length: 75000000\r\n\r\n",
            )
            .await
            .unwrap();
            let mut got = vec![0u8; 4096];
            let n = c.read(&mut got).await.unwrap_or(0);
            got.truncate(n);
            let _ = tx.send(got);
            // Held open, sending none of the body, until the test ends.
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(c);
        });
        let took = refuse_one(&listener).await;
        assert!(took <= REFUSAL_BOUND, "{took:?}");
        let got = tokio::time::timeout(Duration::from_secs(120), rx)
            .await
            .expect("an answer in time")
            .unwrap();
        assert!(
            String::from_utf8_lossy(&got).starts_with("HTTP/1.1 403"),
            "{got:?}"
        );
        client.abort();
    }

    /// Many refused peers that send nothing at all are each let go within
    /// the bound, together, so they never hold the server's slots.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_silent_refused_peers_are_all_let_go_within_the_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut clients = Vec::new();
        for _ in 0..32 {
            clients.push(TcpStream::connect(addr).await.unwrap());
        }
        let start = std::time::Instant::now();
        let mut refusals = Vec::new();
        for _ in 0..32 {
            let (mut s, _) = listener.accept().await.unwrap();
            refusals.push(tokio::spawn(async move {
                refuse_unread(&mut s, SimpleResponse::json(403, json!({"error": "no"}))).await;
            }));
        }
        for r in refusals {
            r.await.unwrap();
        }
        assert!(start.elapsed() <= REFUSAL_BOUND, "{:?}", start.elapsed());
        drop(clients);
    }

    /// Runs one refusal against a client that writes `request` (ignoring a
    /// write the close cut short), half closes when `half_close`, then
    /// reads; answers what the client read, or its read error.
    async fn refused_client(request: Vec<u8>, half_close: bool) -> std::io::Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let _ = c.write_all(&request).await;
            if half_close {
                let _ = c.shutdown().await;
            }
            // The server's close lands before this side reads.
            tokio::time::sleep(Duration::from_millis(800)).await;
            let mut got = Vec::new();
            c.read_to_end(&mut got).await.map(|_| got)
        });
        let took = refuse_one(&listener).await;
        assert!(took <= REFUSAL_BOUND, "{took:?}");
        client.await.unwrap()
    }

    /// A refused peer that sends a 4 MB body at once still reads its 403:
    /// the linger drains what arrives, so the close is not a reset.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_peer_sending_a_4_mb_body_still_reads_its_answer() {
        let body = vec![b'x'; 4_000_000];
        let mut request = format!(
            "POST /sessions/x/turns HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(&body);
        let got = refused_client(request, false)
            .await
            .expect("the answer, not a reset");
        assert!(
            String::from_utf8_lossy(&got).starts_with("HTTP/1.1 403"),
            "{:?}",
            String::from_utf8_lossy(&got[..got.len().min(200)])
        );
    }

    /// A refused peer that half closes after its request reads its 403.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_peer_that_half_closes_reads_its_answer() {
        let request = b"GET /sessions HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        let got = refused_client(request, true)
            .await
            .expect("the answer, not a reset");
        assert!(
            String::from_utf8_lossy(&got).starts_with("HTTP/1.1 403"),
            "{got:?}"
        );
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn a_stored_name_keeps_only_plain_characters_and_its_extension() {
        assert_eq!(safe_name("../../etc/pass wd.txt"), "pass_wd.txt");
        assert_eq!(safe_name("C:\\Users\\x\\.env"), "env");
        assert_eq!(safe_name("..."), "file");
        let long = format!("{}.png", "a".repeat(200));
        assert!(safe_name(&long).ends_with(".png"));
        assert_eq!(safe_name(&long).len(), 80);
        assert!(!ids::is_plain_name(".."));
        assert!(!ids::is_plain_name("a%2F..%2Fb"));
        assert!(ids::is_plain_name("1-2-a.png"));
    }

    #[test]
    fn a_source_file_reads_as_text_and_a_forged_image_is_refused() {
        assert_eq!(
            accepted_mime("main.rs", "", b"fn main() {}").unwrap(),
            "text/plain"
        );
        assert!(accepted_mime("x.png", "image/png", b"not png").is_err());
        assert!(accepted_mime("x.zip", "application/zip", b"PK").is_err());
    }
}

#[cfg(test)]
mod held_tests {
    use super::*;

    /// A notice logged between an `approval.needed` and its park (the env
    /// scrub's, as a Notification hook runs) leaves the call still asked,
    /// as a hook's own line does; a plain `error` settles it.
    #[test]
    fn a_notice_after_an_approval_needed_leaves_the_call_asked() {
        let item = |kind: &str, data: Value| json!({"item": kind, "data": data});
        let mut items = vec![item("approval.needed", json!({"tool_call_id": "tc"}))];
        items.push(item(
            "error",
            json!({"message": "scrubbed", "notice": true}),
        ));
        items.push(item("error", json!({"message": "line", "hook": true})));
        assert!(asks_for(&items, "tc"));
        items.push(item("error", json!({"message": "failed"})));
        assert!(!asks_for(&items, "tc"));
    }

    /// A turn that logged `turn.done` and never ended (its thread died) holds
    /// a post for the next turn no longer than the cap, which then answers
    /// 409 naming the stuck end; an undo's hold is never waited on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_post_after_a_turn_done_whose_end_never_lands_answers_409_within_the_cap() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        state.sessions.mark_ending(&id);
        let start = std::time::Instant::now();
        await_turn_end(&state, &id).await;
        let waited = start.elapsed();
        assert!(waited >= TURN_END_CAP, "{waited:?}");
        assert!(
            waited < TURN_END_CAP + Duration::from_millis(500),
            "{waited:?}"
        );
        let refused = start_turn(
            &state,
            &id,
            "next".into(),
            TurnOptions::default(),
            Vec::new(),
            None,
            &crate::remote::Principal::Loopback,
        );
        assert_eq!(refused, Err((409, Some(STUCK_END.to_string()))));

        state.sessions.finish_turn(&id);
        state.sessions.hold(&id).unwrap();
        let start = std::time::Instant::now();
        await_turn_end(&state, &id).await;
        assert!(start.elapsed() < Duration::from_millis(100));
        let refused = start_turn(
            &state,
            &id,
            "next".into(),
            TurnOptions::default(),
            Vec::new(),
            None,
            &crate::remote::Principal::Loopback,
        );
        assert_eq!(
            refused,
            Err((409, Some("a turn is already running".to_string())))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hold_spans_the_work_when_the_client_hangs_up() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        sessions.hold("s").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let work = held_blocking(&sessions, "s", move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            tx.send(()).unwrap();
        });
        // The route's future dropped mid await, as a hung up client's is.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(50), work).await;
        assert!(
            sessions.hold("s").is_err(),
            "released while the work still runs"
        );
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let start = std::time::Instant::now();
        while sessions.hold("s").is_err() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "never released"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
pub(crate) mod delete_tests {
    use super::*;

    pub(crate) fn state(home: &Path) -> Arc<ServeState> {
        let cfg = Config::default();
        let sessions = Sessions::new(home.to_path_buf());
        Arc::new(ServeState {
            router: Arc::new(Mutex::new(Router::new(
                cfg.routes.clone(),
                cfg.cooldown_secs,
            ))),
            cfg,
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            home: home.to_path_buf(),
            bridge_waiters: sessions.bridge_waiters(),
            sessions,
            server_cwd: home.to_path_buf(),
            terminals: crate::terminal::Terminals::new(),
            mod_frames: tokio::sync::broadcast::Sender::new(16),
            stop: tokio::sync::watch::Sender::new(false),
            remote: Arc::new(crate::remote::Remote::new(
                home,
                crate::config::RemoteConfig::default(),
            )),
            drivers: Arc::default(),
        })
    }

    /// `POST /shutdown` with the token and no `Origin`
    /// stops the accept loop (the path a Ctrl+C takes); without the token
    /// it is a 401 and with an `Origin` a 403, and neither stops anything.
    #[tokio::test(flavor = "multi_thread")]
    async fn post_shutdown_stops_the_server_only_for_a_local_token_holder() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Arc::new("t".repeat(64));
        let origins = Arc::new(vec!["http://ok.test".to_string()]);
        let stop = state.stop.subscribe();
        let server = tokio::spawn(serve_on(listener, state, token.clone(), origins, stop));
        let send = |head: String| async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(head.as_bytes()).await.unwrap();
            let mut out = Vec::new();
            s.read_to_end(&mut out).await.unwrap();
            String::from_utf8_lossy(&out).into_owned()
        };
        let bare = send("POST /shutdown HTTP/1.1\r\nContent-Length: 0\r\n\r\n".into()).await;
        assert!(bare.starts_with("HTTP/1.1 401"), "{bare}");
        let paged = send(format!(
            "POST /shutdown HTTP/1.1\r\nOrigin: http://ok.test\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        assert!(paged.starts_with("HTTP/1.1 403"), "{paged}");
        assert!(!server.is_finished(), "a refused shutdown stops nothing");
        let ok = send(format!(
            "POST /shutdown HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        assert!(ok.starts_with("HTTP/1.1 202"), "{ok}");
        assert!(ok.contains(r#""stopping":true"#), "{ok}");
        tokio::time::timeout(Duration::from_secs(120), server)
            .await
            .expect("the accept loop stops")
            .unwrap();
    }

    /// Twenty open event streams, past the sixteen
    /// request permits, leave both `/health` and an authorised request
    /// answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn open_streams_never_starve_a_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Arc::new("t".repeat(64));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve_on(
            listener,
            state,
            token.clone(),
            Arc::new(Vec::new()),
            stop_rx,
        ));
        let ask =
            |path: &str| format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n");
        let mut streams = Vec::new();
        for _ in 0..20 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(ask("/events").as_bytes()).await.unwrap();
            let mut head = [0u8; 12];
            s.read_exact(&mut head).await.unwrap();
            assert_eq!(&head, b"HTTP/1.1 200");
            streams.push(s);
        }
        for path in ["/health", "/sessions"] {
            let answered = tokio::time::timeout(Duration::from_secs(120), async {
                let mut s = TcpStream::connect(addr).await.unwrap();
                s.write_all(ask(path).as_bytes()).await.unwrap();
                let mut out = Vec::new();
                s.read_to_end(&mut out).await.unwrap();
                out
            })
            .await
            .expect("answered while twenty streams stay open");
            assert!(answered.starts_with(b"HTTP/1.1 200"), "{path}");
        }
        let _ = stop_tx.send(true);
        let _ = server.await;
    }

    /// A `claude_code` turn parked on a bridge approval reads `running:
    /// false` while its CLI still lives: a plain delete is a 409 and leaves
    /// the waiter alone; a forced one answers the waiter with a denial and
    /// removes the folder.
    #[test]
    fn a_bridge_parked_session_is_409_unless_forced_and_the_force_denies_its_waiter() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "tc1", "name": "Bash",
                   "input": {}, "bridge": true, "bridge_kind": "permission"}),
        )
        .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        state.sessions.park(&id, "tc1");
        let mut rx = register_bridge_waiter(&state, "tc1");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let resp = rt.block_on(delete_session(state.clone(), id.clone(), false));
        assert_eq!(resp.status, 409);
        assert!(rx.try_recv().is_err(), "a refused delete answers nobody");
        assert!(dir.join(log::FILE_NAME).is_file());

        let resp = rt.block_on(delete_session(state.clone(), id.clone(), true));
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body, json!({"deleted": [id]}));
        let answer = rx.try_recv().expect("the parked waiter was answered");
        assert_eq!(answer["allow"], false);
        assert_eq!(answer["is_error"], true);
        assert!(!dir.exists());
    }

    /// While an undo holds the session, a delete is 409 with or without
    /// `?force=1`, with the exact body a client matches (`refused: "undo"`)
    /// and the log left in place; once the undo ends a plain delete lands.
    /// A running turn refuses a plain delete as `refused: "busy"`.
    #[test]
    fn a_delete_during_an_undo_is_409_with_its_own_reason_forced_or_not() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body = |resp: &SimpleResponse| serde_json::from_slice::<Value>(&resp.body).unwrap();

        state.sessions.hold(&id).unwrap();
        for force in [false, true] {
            let resp = rt.block_on(delete_session(state.clone(), id.clone(), force));
            assert_eq!(resp.status, 409, "force {force}");
            assert_eq!(
                body(&resp),
                json!({"error": "an undo is running; delete the session once it ends",
                       "refused": "undo"}),
                "force {force}"
            );
            assert!(dir.join(log::FILE_NAME).is_file(), "force {force}");
        }
        state.sessions.release(&id);

        assert!(state.sessions.try_start_turn(&id));
        let resp = rt.block_on(delete_session(state.clone(), id.clone(), false));
        assert_eq!(resp.status, 409);
        assert_eq!(
            body(&resp),
            json!({"error": "the session is running or waiting on a decision",
                   "refused": "busy"})
        );
        state.sessions.finish_turn(&id);

        let resp = rt.block_on(delete_session(state.clone(), id.clone(), false));
        assert_eq!(resp.status, 200);
        assert!(!dir.exists());
    }

    /// A child found on a delete's later pass, its parent already
    /// tombstoned, is never a 409: an undo holding it is waited out, then
    /// the child goes, so the delete stands.
    #[test]
    fn a_child_found_after_its_parent_went_waits_out_its_undo_then_goes() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let child = vec!["child".to_string()];
        state.sessions.hold("child").unwrap();
        let releaser = {
            let sessions = state.sessions.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                sessions.release("child");
            })
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let start = std::time::Instant::now();
        let parked = rt.block_on(tombstone_after_parent(&state.sessions, &child));
        assert!(parked.is_empty());
        assert!(
            start.elapsed() >= Duration::from_millis(150),
            "the child went before its undo ended"
        );
        assert!(start.elapsed() < UNDO_WAIT, "the wait ran to its bound");
        assert!(state.sessions.is_deleted("child"));
        releaser.join().unwrap();
    }

    /// Two late children, one held by an undo: the other goes, its turn
    /// told to stop, while the undo still holds the first.
    #[test]
    fn a_late_childs_undo_never_holds_back_its_sibling() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let busy = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&busy));
        let ids = vec!["held".to_string(), busy.clone()];
        state.sessions.hold("held").unwrap();
        let releaser = {
            let (sessions, busy) = (state.sessions.clone(), busy.clone());
            std::thread::spawn(move || {
                let start = std::time::Instant::now();
                while !sessions.is_deleted(&busy) && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let seen = (sessions.is_deleted(&busy), sessions.is_deleted("held"));
                sessions.release("held");
                seen
            })
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(tombstone_after_parent(&state.sessions, &ids));
        let (sibling_went, held_went) = releaser.join().unwrap();
        assert!(sibling_went, "the sibling waited on the other child's undo");
        assert!(!held_went, "the held child went before its undo ended");
        assert!(state.sessions.is_deleted("held"));
    }

    /// A deleted id listed in `deleted-runs` stays deleted across a restart,
    /// and the boot sweep removes its folder and the listing.
    #[test]
    fn a_folder_left_by_a_failed_removal_stays_deleted_and_the_boot_sweep_removes_it() {
        let home = tempfile::tempdir().unwrap();
        let first = state(home.path());
        let id = first
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        std::fs::write(home.path().join("deleted-runs"), format!("{id}\n")).unwrap();

        let rebooted = state(home.path());
        assert!(rebooted.sessions.is_deleted(&id));
        assert!(!session_exists(&rebooted, &id));
        assert!(rebooted.sessions.list_rows().is_empty());
        assert_eq!(rebooted.sessions.sweep_pending(), (1, 0));
        assert!(!home.path().join("runs").join(&id).exists());
        assert!(!home.path().join("deleted-runs").exists());
    }

    /// A forced delete of a running turn whose step writes the log back
    /// after the folder went, then a restart before the turn's own cleanup:
    /// the id stays deleted, lists no ghost row, and the boot sweep removes
    /// the folder the step recreated.
    #[test]
    fn a_forced_delete_stays_deleted_across_a_restart_before_the_turn_unwinds() {
        let home = tempfile::tempdir().unwrap();
        let first = state(home.path());
        let id = first
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(first.sessions.try_start_turn(&id));
        assert!(
            first
                .sessions
                .tombstone(std::slice::from_ref(&id), Force::Turns)
                .is_ok()
        );
        first.sessions.remove_folder(&id);
        let dir = home.path().join("runs").join(&id);
        assert!(!dir.exists());
        log::append_item(&dir, "text.delta", json!({"text": "late"})).unwrap();

        let rebooted = state(home.path());
        assert!(rebooted.sessions.is_deleted(&id));
        assert!(rebooted.sessions.list_rows().is_empty());
        assert_eq!(rebooted.sessions.sweep_pending(), (1, 0));
        assert!(!dir.exists());
    }

    /// A bridge wait that runs out clears its park, so a decision landing
    /// after the CLI read the timeout is a 409, never a resume.
    #[test]
    fn a_timed_out_bridge_wait_clears_its_park() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "tc1", "name": "hello_echo",
                   "input": {}, "bridge": true, "bridge_kind": "tool"}),
        )
        .unwrap();
        assert!(state.sessions.park_bridge(&id, "tc1"));
        let rx = register_bridge_waiter(&state, "tc1");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let answer = rt.block_on(wait_bridge_for(
            &state,
            &id,
            "tc1",
            rx,
            Duration::from_millis(50),
        ));
        assert_eq!(answer["allow"], false, "{answer}");
        assert!(state.sessions.parked(&id).is_none());
        assert!(state.sessions.take_parked(&id, Some("tc1")).is_none());
        // The tool park's card settles: its call is closed timed_out.
        let items = log::read(&dir).unwrap();
        let closed = items
            .iter()
            .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "tc1")
            .expect("the timed out call is closed");
        assert_eq!(closed["data"]["closed"], "timed_out");
        assert_eq!(closed["data"]["is_error"], true);
        assert_eq!(closed["data"]["name"], "hello_echo");
        // No thread drives the turn here: it had already ended, so the row
        // reads idle again, never running with nobody to end it.
        assert!(!state.sessions.is_running(&id));
    }

    /// With the turn's thread still driving its CLI, a timed out wait
    /// leaves the session running: a new turn is refused beside it.
    #[test]
    fn a_timed_out_bridge_wait_under_a_live_driver_keeps_the_session_running() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let _driver = state.sessions.driving(&id);
        let dir = home.path().join("runs").join(&id);
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "tc1", "name": "hello_echo",
                   "input": {}, "bridge": true, "bridge_kind": "tool"}),
        )
        .unwrap();
        assert!(state.sessions.park_bridge(&id, "tc1"));
        let rx = register_bridge_waiter(&state, "tc1");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(wait_bridge_for(
            &state,
            &id,
            "tc1",
            rx,
            Duration::from_millis(50),
        ));
        assert!(state.sessions.is_running(&id));
        // A late decision for the closed call waits for no park: the call's
        // `tool.result` settles its question, so the route's 409 is at once.
        let started = std::time::Instant::now();
        rt.block_on(await_park(&state, &id, &dir, "tc1", &|| false));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(state.sessions.row(&id).unwrap()["state"], "running");
        match start_turn(
            &state,
            &id,
            "beside it".into(),
            TurnOptions::default(),
            Vec::new(),
            None,
            &crate::remote::Principal::Loopback,
        ) {
            Err((status, _)) => assert_eq!(status, 409),
            Ok(turn) => panic!("a second turn started: {turn}"),
        }
    }

    /// A turn that ends with a bridge park still set (its CLI gone) takes
    /// the park with it and answers the waiter, so the row is idle and a
    /// new turn starts.
    #[test]
    fn a_turn_ending_with_a_bridge_park_answers_its_waiter() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        assert!(state.sessions.park_bridge(&id, "tc1"));
        let mut rx = register_bridge_waiter(&state, "tc1");
        state.sessions.finish_turn(&id);
        let answer = rx.try_recv().expect("the waiter was answered");
        assert_eq!(answer["allow"], false, "{answer}");
        assert!(state.sessions.parked(&id).is_none());
        assert!(state.sessions.try_start_turn(&id), "a new turn starts");
    }

    /// A park racing a delete: once tombstoned, a park lands nothing, so
    /// no parked call is left that the delete never answered.
    #[test]
    fn a_park_after_a_tombstone_parks_nothing() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        assert!(
            state
                .sessions
                .tombstone(std::slice::from_ref(&id), Force::Turns)
                .is_ok()
        );
        assert!(!state.sessions.park(&id, "tc1"));
        assert!(state.sessions.parked(&id).is_none());
    }

    /// The busy check and the tombstone are one step under the sessions
    /// lock: a turn that started after the route's row snapshot still makes
    /// a plain delete refuse, touching nothing, and a turn can never start
    /// on a tombstoned id.
    #[test]
    fn a_plain_tombstone_refuses_a_running_turn_and_a_deleted_id_starts_none() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        assert!(state.sessions.try_start_turn(&id));
        assert!(
            state
                .sessions
                .tombstone(std::slice::from_ref(&id), Force::No)
                .is_err()
        );
        assert!(!state.sessions.is_deleted(&id));
        assert_eq!(
            state
                .sessions
                .tombstone(std::slice::from_ref(&id), Force::Turns),
            Ok(vec![])
        );
        assert!(state.sessions.is_deleted(&id));
        assert!(!state.sessions.try_start_turn(&id));
    }

    /// Two renames at once each write their own temporary file, so both
    /// succeed and the stored title is one of the two whole.
    #[test]
    fn concurrent_renames_both_succeed() {
        let home = tempfile::tempdir().unwrap();
        let state = state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let (sessions, id) = (state.sessions.clone(), id.clone());
                std::thread::spawn(move || sessions.rename(&id, &format!("title {n}")))
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        let title = state.sessions.row(&id).unwrap()["title"].clone();
        assert!(
            title.as_str().is_some_and(|t| t.starts_with("title ")),
            "{title}"
        );
    }
}

/// SessionEnd, the trust routes and the prompt hook's model.
#[cfg(test)]
mod hook_tests {
    use super::*;

    /// Points the conventions layer at an empty user home for this test
    /// binary, so the developer's own hooks, which merge with a project's,
    /// never run here.
    fn isolate_user_home() {
        static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
        // SAFETY: set to one empty folder, never changed after.
        unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    }

    /// A session in `cwd` whose own loop started (its SessionStart ran),
    /// with a SessionEnd hook that copies its input to `out`.
    fn started_session(state: &ServeState, cwd: &Path, out: &Path) -> String {
        isolate_user_home();
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            json!({"hooks": {"SessionEnd": [{"hooks": [
                {"type": "command", "command": format!("cat > \"{}\"", out.display().to_string().replace('\\', "/"))}
            ]}]}})
            .to_string(),
        )
        .unwrap();
        let id = state
            .sessions
            .create_session("default", cwd.to_str(), &[], None, "session", None, None)
            .unwrap();
        log::append_item(
            &state.home.join("runs").join(&id),
            "user",
            json!({"text": "hi", "session_start": "startup"}),
        )
        .unwrap();
        id
    }

    fn wait_for(path: &Path) -> Value {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(v) = serde_json::from_str::<Value>(&text)
            {
                return v;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{} was never written", path.display());
    }

    /// Deleting a session fires its SessionEnd hook with Claude Code's
    /// input, `reason` `other`, before its folder goes.
    #[test]
    fn a_session_end_hook_writes_a_file_on_delete() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let out = cwd.path().join("ended.json");
        let state = delete_tests::state(home.path());
        let id = started_session(&state, cwd.path(), &out);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let resp = rt.block_on(delete_session(state.clone(), id.clone(), false));

        assert_eq!(resp.status, 200);
        let input = wait_for(&out);
        assert_eq!(input["hook_event_name"], "SessionEnd");
        assert_eq!(input["reason"], "other");
        assert_eq!(input["session_id"], id.as_str());
    }

    /// A session whose own loop never started (the `claude` CLI answered
    /// every turn, and fires its own SessionEnd) fires none here.
    #[test]
    fn a_session_the_own_loop_never_started_fires_no_session_end() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let out = cwd.path().join("ended.json");
        let state = delete_tests::state(home.path());
        let id = started_session(&state, cwd.path(), &out);
        let other = state
            .sessions
            .create_session(
                "default",
                cwd.path().to_str(),
                &[],
                None,
                "session",
                None,
                None,
            )
            .unwrap();
        turn::session_end(&state.home, &state.server_cwd, &other, "other");
        assert!(!out.exists());
        turn::session_end(&state.home, &state.server_cwd, &id, "other");
        assert!(out.exists());
    }

    /// A clean shutdown ends every session this server ran SessionStart
    /// for, and no other.
    #[test]
    fn a_clean_shutdown_ends_the_sessions_this_server_started() {
        let home = tempfile::tempdir().unwrap();
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = delete_tests::state(home.path());
        let ran = started_session(&state, one.path(), &one.path().join("ended.json"));
        started_session(&state, two.path(), &two.path().join("ended.json"));
        state.sessions.mark_prompted(&ran);

        end_sessions(&state);

        assert_eq!(wait_for(&one.path().join("ended.json"))["reason"], "other");
        assert!(!two.path().join("ended.json").exists());
    }

    /// `GET /trust?cwd=` lists a folder's project hooks untrusted; `POST
    /// /trust` trusts them at that hash, which `GET /trust` then holds; a
    /// refusal removes the entry; a bad body is a 400.
    #[test]
    fn the_trust_routes_read_and_write_the_store() {
        isolate_user_home();
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude").join("settings.json"),
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "x.sh"}]}]}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            omnix::conventions::hooks::trust_store(home.path()),
            json!({"projects": {}})
        );

        let project = trust_of(home.path(), cwd.path());
        assert_eq!(project["trusted"], false);
        assert_eq!(project["hooks"][0]["command"], "x.sh");
        let (root, hash) = (project["root"].clone(), project["hooks_hash"].clone());

        let body = json!({"root": root, "hooks_hash": hash, "trust": true}).to_string();
        let resp = post_trust(home.path(), body.as_bytes());
        assert_eq!(resp.status, 200);
        assert_eq!(trust_of(home.path(), cwd.path())["trusted"], true);
        let store = omnix::conventions::hooks::trust_store(home.path());
        assert_eq!(
            store["projects"][root.as_str().unwrap()]["hooks_hash"],
            hash
        );
        assert!(store["projects"][root.as_str().unwrap()]["at"].is_u64());

        let body = json!({"root": root, "hooks_hash": hash, "trust": false}).to_string();
        assert_eq!(post_trust(home.path(), body.as_bytes()).status, 200);
        assert_eq!(trust_of(home.path(), cwd.path())["trusted"], false);

        for bad in [
            "not json".to_string(),
            json!({"root": "", "hooks_hash": "h", "trust": true}).to_string(),
            json!({"root": "/r", "hooks_hash": "h", "trust": "yes"}).to_string(),
        ] {
            assert_eq!(post_trust(home.path(), bad.as_bytes()).status, 400, "{bad}");
        }
    }

    /// A trust proposal a restart left in the log is a 409 that says to
    /// start the turn again; any other call keeps its own reason.
    #[test]
    fn a_trust_decision_after_a_restart_says_to_start_the_turn_again() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "trust-1", "name": "trust", "kind": "trust", "input": {}}),
        )
        .unwrap();
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a2", "tool_call_id": "c2", "name": "run_command", "input": {}}),
        )
        .unwrap();
        let error = state.sessions.resume_parked(&id, "trust-1").unwrap_err();

        let trust = decision_conflict(&dir, "trust-1", error);
        let other = decision_conflict(&dir, "c2", "not parked");

        assert_eq!(trust.status, 409);
        let body = |r: &SimpleResponse| String::from_utf8_lossy(&r.body).to_string();
        assert!(
            body(&trust).contains("start the turn again"),
            "{}",
            body(&trust)
        );
        assert!(body(&other).contains("not parked"));
    }

    /// Answers with its own name and records the model it was asked for.
    struct Named {
        name: &'static str,
        asked: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl Provider for Named {
        fn id(&self) -> &str {
            self.name
        }
        fn complete(&self, req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
            let text = match &req.messages[0].content[0] {
                omnix::model::Block::Text { text } => text.clone(),
                _ => String::new(),
            };
            self.asked.lock().unwrap().push((req.model.clone(), text));
            Ok(omnix::model::Response {
                message: omnix::model::Message {
                    role: omnix::model::Role::Assistant,
                    content: vec![omnix::model::Block::Text {
                        text: format!("{{\"ok\": false, \"reason\": \"{}\"}}", self.name),
                    }],
                },
                stop: omnix::model::Stop::EndTurn,
                usage: Default::default(),
                raw: Value::Null,
                rate_limits: None,
            })
        }
    }

    /// A prompt hook on the server asks the route's cheapest candidate,
    /// or the one carrying the hook's own `model`.
    #[test]
    fn a_prompt_hook_asks_the_cheapest_candidate_or_its_named_model() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        for name in ["dear", "cheap"] {
            providers.insert(
                name.to_string(),
                Box::new(Named {
                    name,
                    asked: asked.clone(),
                }),
            );
        }
        let candidate = |provider: &str, model: &str| omnix::router::Candidate {
            provider: provider.into(),
            model: model.into(),
            effort: None,
        };
        let routes = BTreeMap::from([(
            "default".to_string(),
            omnix::router::Route {
                candidates: vec![
                    candidate("dear", "dear-model"),
                    candidate("cheap", "cheap-model"),
                ],
                ..Default::default()
            },
        )]);
        let base = *omnix::prices::default_table().values().next().unwrap();
        let prices = BTreeMap::from([
            (
                "dear-model".to_string(),
                Price {
                    input: 10.0,
                    output: 10.0,
                    ..base
                },
            ),
            (
                "cheap-model".to_string(),
                Price {
                    input: 0.1,
                    output: 0.1,
                    ..base
                },
            ),
        ]);
        let model = prompt_model(
            Arc::new(Mutex::new(Router::new(routes, 60))),
            Arc::new(providers),
            Arc::new(prices),
        );
        let call = |hint: Option<&str>| omnix::conventions::hooks::PromptCall {
            system: "sys".into(),
            prompt: "is it done?".into(),
            model: hint.map(str::to_string),
        };

        assert!(model(&call(None)).unwrap().contains("cheap"));
        assert!(model(&call(Some("dear"))).unwrap().contains("dear"));
        let asked = asked.lock().unwrap();
        assert_eq!(
            asked[0],
            ("cheap-model".to_string(), "is it done?".to_string())
        );
        assert_eq!(asked[1].0, "dear-model");
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::session::LogEvent;

    fn frames(out: &[u8]) -> Vec<(Option<u64>, String, Value)> {
        String::from_utf8_lossy(out)
            .split("\n\n")
            .filter_map(|frame| {
                let (mut id, mut kind, mut data) = (None, None, None);
                for line in frame.lines() {
                    if let Some(v) = line.strip_prefix("id: ") {
                        id = v.parse().ok();
                    } else if let Some(v) = line.strip_prefix("event: ") {
                        kind = Some(v.to_string());
                    } else if let Some(v) = line.strip_prefix("data: ") {
                        data = serde_json::from_str(v).ok();
                    }
                }
                Some((id, kind?, data?))
            })
            .collect()
    }

    /// Writes `n` items to a fresh log and broadcasts each on a channel of
    /// `capacity` before anyone reads it, then closes the channel and runs
    /// the live half of a stream that replayed through `floor`.
    fn follow_after(n: u64, capacity: usize, floor: u64) -> Vec<(Option<u64>, String, Value)> {
        let dir = tempfile::tempdir().unwrap();
        log::write_header(dir.path(), "s", "work", "p", "m", "t0").unwrap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(capacity);
        for n in 0..n {
            let data = json!({"text": format!("d{n}")});
            let seq = log::append_seq(dir.path(), "text.delta", data.clone()).unwrap();
            let kind = "text.delta".to_string();
            let _ = tx.send(LogEvent { kind, data, seq });
        }
        drop(tx);
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(follow(&mut out, &mut rx, dir.path(), None, floor));
        frames(&out)
    }

    /// A subscriber left behind by a burst of 10,000
    /// deltas still gets every item that is not droppable, in order, after
    /// one `stream.lagged` that counts what it left out.
    #[test]
    fn a_lagged_stream_still_delivers_every_must_deliver_item_in_order() {
        let dir = tempfile::tempdir().unwrap();
        log::write_header(dir.path(), "s", "work", "p", "m", "t0").unwrap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(128);
        let mut must = Vec::new();
        for n in 0..10_000u64 {
            let (kind, data) = match n % 1000 {
                500 => ("approval.needed", json!({"tool_call_id": format!("c{n}")})),
                999 => ("turn.done", json!({"stop": {"reason": "end"}, "n": n})),
                0 => ("error", json!({"message": format!("e{n}")})),
                _ => ("text.delta", json!({"text": "x"})),
            };
            let seq = log::append_seq(dir.path(), kind, data.clone()).unwrap();
            if kind != "text.delta" {
                must.push((Some(seq), kind.to_string(), data.clone()));
            }
            let _ = tx.send(LogEvent {
                kind: kind.to_string(),
                data,
                seq,
            });
        }
        drop(tx);
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(follow(&mut out, &mut rx, dir.path(), None, 0));
        let got = frames(&out);
        let (lagged, rest): (Vec<_>, Vec<_>) = got
            .into_iter()
            .partition(|(_, kind, _)| kind == "stream.lagged");
        assert_eq!(lagged.len(), 1);
        let delivered: Vec<_> = rest
            .into_iter()
            .filter(|(_, kind, _)| kind != "text.delta")
            .collect();
        assert_eq!(delivered, must, "every must-deliver item, in order");
        assert_eq!(must.len(), 30);
        assert!(lagged[0].2["dropped"].as_u64().unwrap() > 9_000);
    }

    /// The firehose formats a frame once for every subscriber, and a
    /// subscriber left behind gets `stream.lagged` and a fresh list.
    #[test]
    fn the_firehose_shares_each_frame_and_a_lag_sends_the_list_again() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let (mut a, mut b) = (sessions.subscribe_firehose(), sessions.subscribe_firehose());
        let id = sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let (fa, fb) = (a.try_recv().unwrap(), b.try_recv().unwrap());
        assert!(std::ptr::eq(fa.sse(), fb.sse()), "one text for both");
        for _ in 0..1100 {
            sessions.notify(&id);
        }
        drop(b);
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                firehose_live(&mut out, &mut a, &sessions, None),
            )
            .await;
        });
        let got = frames(&out);
        assert_eq!(got[0].1, "stream.lagged", "{:?}", &got[..2]);
        assert_eq!(got[0].2["dropped"], 76);
        assert_eq!(got[1].1, "session.list");
        assert_eq!(got[1].2[0]["id"], id);
    }

    /// A receiver the broadcast left behind no longer
    /// drops items in silence: it sends `stream.lagged {from, to}` and goes
    /// on above `to`, sending nothing the client is told to read again.
    #[test]
    fn a_lagged_stream_sends_stream_lagged_with_the_gap() {
        let got = follow_after(6, 2, 0);
        assert_eq!(
            got,
            [(
                None,
                "stream.lagged".to_string(),
                json!({"from": 0, "to": 6, "dropped": 6})
            )]
        );
    }

    /// The live half never repeats what the replay sent, and numbers each
    /// frame with its `seq`.
    #[test]
    fn the_live_half_skips_what_the_replay_sent_and_numbers_each_frame() {
        let got = follow_after(5, 16, 3);
        let ids: Vec<Option<u64>> = got.iter().map(|(id, _, _)| *id).collect();
        assert_eq!(ids, [Some(4), Some(5)], "{got:?}");
        assert_eq!(got[0].2["text"], "d3");
    }

    #[test]
    fn last_event_id_wins_over_after_and_a_bad_value_is_refused() {
        assert_eq!(resume_point(None, ""), Some(0));
        assert_eq!(resume_point(None, "after=7"), Some(7));
        assert_eq!(resume_point(Some("9"), "after=7"), Some(9));
        assert_eq!(resume_point(Some(""), ""), Some(0));
        assert_eq!(resume_point(None, "after=x"), None);
        assert_eq!(resume_point(Some("-1"), ""), None);
    }
}

/// When an idle compaction is due, and the release of a
/// hold telling the row's watchers.
#[cfg(test)]
mod idle_tests {
    use super::*;

    fn item(kind: &str, data: Value) -> Value {
        json!({"item": kind, "data": data})
    }

    /// A finished turn: `turns` messages pairs of a short text, the route
    /// answered on `provider`, one `usage` of `input` tokens, a `turn.done`
    /// with `stop`.
    fn log(provider: &str, input: u64, stop: Value) -> Vec<Value> {
        let mut items = Vec::new();
        for n in 0..4 {
            items.push(item("user", json!({"text": format!("m{n}")})));
            items.push(item(
                "assistant",
                json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}),
            ));
        }
        items.push(item(
            "route",
            json!({"provider": provider, "model": "m", "context_window": 100_000}),
        ));
        // Ten steps: the sums are ten times the last request's size.
        items.push(item(
            "usage",
            json!({"input": input * 10, "output": 5, "cache_read": 0, "last_input": input}),
        ));
        items.push(item("turn.done", json!({"stop": stop})));
        items
    }

    fn due(items: &[Value]) -> bool {
        idle_due_in(items, &BTreeMap::new())
    }

    #[test]
    fn only_a_turn_that_ended_on_end_turn_past_the_size_is_due() {
        let end = json!({"type": "end_turn"});
        assert!(due(&log("local", 80_000, end.clone())));
        assert!(!due(&log("local", 1_000, end.clone())), "small");
        for reason in ["aborted", "error", "usage_guard", "blocked"] {
            let stop = json!({"type": "other", "reason": reason});
            assert!(!due(&log("local", 80_000, stop)), "{reason}");
        }
        assert!(
            !due(&log("claude_code", 80_000, end.clone())),
            "a CLI holds its own context"
        );
        assert!(!due(&log("codex", 80_000, end)));
    }

    /// The size is the turn's last request's prompt (`usage`'s `last_input`)
    /// when that is larger than the messages' own estimate, never the sums a
    /// many step turn carries, and a judge's `usage` item (it carries a
    /// `kind`) is not the turn's.
    #[test]
    fn the_size_reads_the_last_request_of_the_turn_not_its_sums() {
        let mut items = log("local", 10_000, json!({"type": "end_turn"}));
        assert!(
            !due(&items),
            "ten steps of 10k sum to 100k and are one request of 10k"
        );
        let at = items.iter().position(|i| i["item"] == "usage").unwrap();
        items[at] = item(
            "usage",
            json!({"input": 20_000, "cache_read": 60_000, "last_input": 80_000}),
        );
        assert!(due(&items), "the last request's size counts");
        items.insert(
            at + 1,
            item(
                "usage",
                json!({"input": 1, "cache_read": 0, "kind": "goal"}),
            ),
        );
        assert!(due(&items), "a judge's later usage is skipped");
    }

    /// A goal, a best of N group or a loop still to run, and a best of N
    /// candidate (its session item names its source), are left alone; a
    /// plain session is not.
    #[test]
    fn the_pass_skips_goals_and_best_of_candidates_and_not_a_plain_session() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let make = |extra: &[(&str, Value)]| {
            let id = sessions
                .create_session_as(
                    crate::ids::new_run_id(),
                    "default",
                    None,
                    &[],
                    None,
                    "session",
                    None,
                    None,
                    extra,
                )
                .unwrap();
            home.path().join("runs").join(id)
        };
        assert!(!idle_skips(&sessions, &make(&[])));
        // A child agent with no parent named is skipped.
        let child = sessions
            .create_session_as(
                crate::ids::new_run_id(),
                "default",
                None,
                &[],
                None,
                "agent",
                None,
                None,
                &[],
            )
            .unwrap();
        assert!(idle_skips(&sessions, &home.path().join("runs").join(child)));
        assert!(idle_skips(
            &sessions,
            &make(&[("best_of", json!({"source": "s", "index": 0}))])
        ));
        let goal = make(&[]);
        crate::goals::flags::update(&goal, |f| {
            f.insert("goal".into(), json!({"state": "active"}));
        })
        .unwrap();
        assert!(idle_skips(&sessions, &goal));
        let group = make(&[]);
        crate::goals::flags::update(&group, |f| {
            f.insert("best_of".into(), json!({"runs": [], "done": false}));
        })
        .unwrap();
        assert!(idle_skips(&sessions, &group));
    }

    /// A child agent whose parent is idle is a
    /// plain session to the pass; while its parent runs a turn or waits on
    /// a decision it is skipped.
    #[test]
    fn a_child_is_idle_compacted_only_while_its_parent_is_idle() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let parent = sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let child = sessions
            .create_session_as(
                crate::ids::new_run_id(),
                "default",
                None,
                &[],
                Some(parent.as_str()),
                "agent",
                None,
                None,
                &[],
            )
            .unwrap();
        let dir = home.path().join("runs").join(child);
        assert!(!idle_skips(&sessions, &dir), "an idle parent's child");
        assert!(sessions.try_start_turn(&parent));
        assert!(idle_skips(&sessions, &dir), "a running parent's child");
        // Parked on a decision: not running, still waiting on its child.
        assert!(sessions.park(&parent, "tc1"));
        assert!(!sessions.is_running(&parent));
        assert!(idle_skips(&sessions, &dir), "a parked parent's child");
        // A child that names no parent is skipped.
        let orphan = sessions
            .create_session_as(
                crate::ids::new_run_id(),
                "default",
                None,
                &[],
                None,
                "agent",
                None,
                None,
                &[],
            )
            .unwrap();
        assert!(idle_skips(
            &sessions,
            &home.path().join("runs").join(orphan)
        ));
    }

    /// A cancel releases the hold at once and raises the pass's flag; the
    /// pass's own end then releases nothing, so a hold taken since is safe.
    #[test]
    fn cancelling_a_pass_releases_its_hold_once_and_its_end_releases_nothing() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        sessions.hold(&id).unwrap();
        let pass = Arc::new(IdlePass {
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            held: std::sync::atomic::AtomicBool::new(true),
        });
        idle_passes().passes.insert(id.clone(), pass.clone());
        let end = PassEnd {
            sessions: sessions.clone(),
            id: id.clone(),
            pass: pass.clone(),
        };
        cancel_idle_pass(&sessions, &id);
        assert!(pass.cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(
            sessions.try_start_turn(&id),
            "the hold was released at once"
        );
        drop(end);
        assert!(
            sessions.hold(&id).is_err(),
            "the pass's end released the running turn's hold"
        );
        // No pass: a cancel is a no-op.
        cancel_idle_pass(&sessions, &id);
        assert!(sessions.hold(&id).is_err());
    }

    /// A cancel that lands while the pass is still deciding (it finds no pass
    /// to remove) must not be followed by the pass's hold: the pass reads the
    /// generation at its turn end and stands down under the registry lock if
    /// it moved. Driven through the test gate between its decision and its
    /// registration; a pass that held would release with a row change, which
    /// this reads from the firehose.
    #[test]
    fn a_cancel_racing_the_passes_registration_is_never_followed_by_its_hold() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        for line in log("local", 90_000, json!({"type": "end_turn"})) {
            omnix::log::append_item(&dir, line["item"].as_str().unwrap(), line["data"].clone())
                .unwrap();
        }
        let mut rows = state.sessions.subscribe_firehose();
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (open, gate) = std::sync::mpsc::channel();
        *IDLE_GATE.lock().unwrap() = Some((id.clone(), (reached_tx, gate)));
        let ctx = IdleCtx::of_state(&state);
        // The turn runs while the generation is read, then ends.
        assert!(state.sessions.try_start_turn(&id));
        let began = idle_generation(&id);
        state.sessions.finish_turn(&id);
        while rows.try_recv().is_ok() {}
        let pass = {
            let id = id.clone();
            std::thread::spawn(move || idle_compact(&ctx, &id, began))
        };
        // The pass has decided and waits at the gate; the cancel finds
        // nothing registered.
        reached.recv_timeout(Duration::from_secs(120)).unwrap();
        cancel_idle_pass(&state.sessions, &id);
        open.send(()).unwrap();
        pass.join().unwrap();
        assert!(
            rows.try_recv().is_err(),
            "the pass held and released after the cancel"
        );
        assert!(state.sessions.try_start_turn(&id), "the send met a hold");
    }

    /// A cancel that lands after the turn ended and before the pass is even
    /// called (the send descheduled before its `try_start_turn`) still beats
    /// it: the generation the pass is handed was read while the turn ran.
    #[test]
    fn a_cancel_before_the_pass_starts_beats_it() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let dir = home.path().join("runs").join(&id);
        for line in log("local", 90_000, json!({"type": "end_turn"})) {
            omnix::log::append_item(&dir, line["item"].as_str().unwrap(), line["data"].clone())
                .unwrap();
        }
        let mut rows = state.sessions.subscribe_firehose();
        assert!(state.sessions.try_start_turn(&id));
        let began = idle_generation(&id);
        // A send's cancel while the turn runs moves nothing.
        cancel_idle_pass(&state.sessions, &id);
        assert_eq!(idle_generation(&id), began);
        state.sessions.finish_turn(&id);
        while rows.try_recv().is_ok() {}
        cancel_idle_pass(&state.sessions, &id);
        idle_compact(&IdleCtx::of_state(&state), &id, began);
        assert!(rows.try_recv().is_err(), "the pass held after the cancel");
        assert!(state.sessions.try_start_turn(&id), "the send met a hold");
    }

    /// The plugin host's delete and the route's share `delete_family_with`,
    /// which cancels a pass first: neither meets its hold as the undo 409.
    #[test]
    fn a_delete_cancels_the_pass_holding_the_session() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        state.sessions.hold(&id).unwrap();
        let pass = Arc::new(IdlePass {
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            held: std::sync::atomic::AtomicBool::new(true),
        });
        idle_passes().passes.insert(id.clone(), pass);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let doomed = rt
            .block_on(delete_family(state.clone(), id.clone(), false))
            .unwrap();
        assert_eq!(doomed, vec![id]);
    }

    /// A child's pass gives way to its parent's
    /// delete, which cancels the pass of every session of the family before
    /// its tombstone, never meeting the child's hold as the undo 409.
    #[test]
    fn a_parents_delete_cancels_its_childs_pass() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let parent = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let child = state
            .sessions
            .create_session_as(
                crate::ids::new_run_id(),
                "default",
                None,
                &[],
                Some(parent.as_str()),
                "agent",
                None,
                None,
                &[],
            )
            .unwrap();
        state.sessions.hold(&child).unwrap();
        let pass = Arc::new(IdlePass {
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            held: std::sync::atomic::AtomicBool::new(true),
        });
        idle_passes().passes.insert(child.clone(), pass.clone());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let doomed = rt
            .block_on(delete_family(state.clone(), parent.clone(), false))
            .unwrap();
        assert_eq!(doomed, vec![parent, child]);
        assert!(pass.cancel.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// A cancel that reaches a
    /// deleted session (a send racing its delete, cancelling before its own
    /// `is_deleted` check) never puts the generation back.
    #[test]
    fn a_cancel_after_a_delete_puts_no_generation_back() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(delete_family(state.clone(), id.clone(), false))
            .unwrap();
        cancel_idle_pass(&state.sessions, &id);
        assert!(
            !idle_passes().gens.contains_key(&id),
            "the cancel put the deleted session's generation back"
        );
    }

    /// A delete drops the session's generation, so
    /// the registry holds no number for an id that is gone.
    #[test]
    fn a_delete_drops_the_sessions_generation() {
        let home = tempfile::tempdir().unwrap();
        let state = delete_tests::state(home.path());
        let id = state
            .sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        cancel_idle_pass(&state.sessions, &id);
        assert!(idle_passes().gens.contains_key(&id));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(delete_family(state.clone(), id.clone(), false))
            .unwrap();
        assert!(
            !idle_passes().gens.contains_key(&id),
            "the deleted session kept its generation"
        );
    }

    /// A log with no `last_input` (before the field, or a request that
    /// reported no usage) is never due, however large its messages.
    #[test]
    fn a_log_with_no_last_input_is_never_due() {
        let mut items = log("local", 90_000, json!({"type": "end_turn"}));
        assert!(due(&items));
        let at = items.iter().position(|i| i["item"] == "usage").unwrap();
        items[at]["data"]
            .as_object_mut()
            .unwrap()
            .remove("last_input");
        assert!(!due(&items));
    }

    /// A monitor wake turn is a system turn: no pass follows it.
    #[test]
    fn a_monitor_wake_turn_never_starts_a_pass() {
        let mut items = log("local", 90_000, json!({"type": "end_turn"}));
        assert!(due(&items));
        let user = items.iter().rposition(|i| i["item"] == "user").unwrap();
        items[user]["data"]["monitor"] = json!(true);
        assert!(!due(&items));
    }

    /// A hold ends with a row change, so a client that was refused a send
    /// during it sends it on the row, not on some unrelated change.
    #[test]
    fn releasing_a_hold_notifies_the_row() {
        let home = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        let id = sessions
            .create_session("default", None, &[], None, "session", None, None)
            .unwrap();
        let mut rx = sessions.subscribe_firehose();
        sessions.hold(&id).unwrap();
        drop(Held(sessions.clone(), id.clone()));
        let fire = rx.try_recv().expect("the release sent no row");
        assert_eq!(fire.row["id"], id.as_str());
        assert_eq!(fire.row["running"], false);
    }
}

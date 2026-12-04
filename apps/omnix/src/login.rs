//! Sign in to the `claude` and `codex` CLIs without a terminal
//! (`docs/omnix.md` 4.10's `POST /login/{provider}` and the rows after it).
//! Each sign in runs on its own thread through the provider's own
//! unmodified CLI, every child hidden (`omnix::process::command`) and in a
//! process tree the sign in holds ([`omnix::process::Tree`], a Job Object on
//! Windows), only while that child runs: a cancel, or the server's
//! shutdown ([`end_all`]), kills the live tree and never a pid already
//! reaped. The server never opens a browser: it reads the URL (and a device
//! code) the CLI offers, on an allowed host only, and the client opens it.
//! `done` is only ever said on a status command's exit 0 (`claude auth
//! status`, `codex login status`), and for claude only when the CLI's
//! stored credential changed or the CLI said so: the status turned 0, or
//! the login exited 0 with the status output or the credentials file's
//! metadata changed since a snapshot taken before it started, or with a
//! line of its own saying it signed in.
//!
//! Codex: `codex app-server` over stdio JSON-RPC (`initialize`,
//! `initialized`, `account/login/start`), the browser login first, a device
//! code when that is refused, and `codex login --device-auth` scraped from
//! stdout when the app server will not answer. Claude: `claude auth login`
//! with piped stdio, kept while it runs even with no URL (it may have opened
//! the browser and wait on its local callback); the same command runs under
//! a pseudo terminal when the person asks for the link ([`terminal`]) or
//! the piped one ends with no URL and no sign in, since what it prints with
//! no terminal is not documented; a code the browser shows can be pasted
//! back to it ([`code`]). Neither shape was run against the real CLIs here, and every
//! check of these flows names its fake CLI by an absolute path, never a
//! bare name `PATH` could resolve to the user's own CLI.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{MAIN_SEPARATOR_STR, Path};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use omnix::process::Tree;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};

use crate::account;
use crate::config::Config;

/// A route's status and body, as `desk.rs`'s routes answer.
pub type Answer = (u16, Value);

/// How long a status or logout command gets.
const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// The variable a pasted `claude setup-token` token is stored as.
const TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// The hosts a sign in URL may be on, the host itself or a subdomain.
const CLAUDE_HOSTS: [&str; 3] = ["claude.ai", "claude.com", "anthropic.com"];
const CODEX_HOSTS: [&str; 3] = ["auth.openai.com", "chatgpt.com", "openai.com"];

/// The waits a sign in runs under; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between two `claude auth status` asks.
    pub poll: Duration,
    /// For a URL on piped stdio, and for the app server to answer.
    pub url_wait: Duration,
    /// For the whole sign in.
    pub timeout: Duration,
}

impl Timing {
    pub const REAL: Timing = Timing {
        poll: Duration::from_secs(2),
        url_wait: Duration::from_secs(15),
        timeout: Duration::from_secs(600),
    };
}

/// The CLI a sign in runs: the binary `omnix setup` stored, else the bare
/// name on `PATH`, and the variables it gets on top of the inherited ones.
#[derive(Clone, Debug)]
pub struct Cli {
    pub binary: String,
    pub env: Vec<(String, String)>,
}

/// `provider`'s CLI under `cfg`, `None` for a provider with none.
pub fn cli_for(cfg: &Config, provider: &str) -> Option<Cli> {
    let (stored, bare) = match provider {
        "claude_code" => (&cfg.providers.claude_code.binary, "claude"),
        "codex" => (&cfg.providers.codex.binary, "codex"),
        _ => return None,
    };
    Some(Cli {
        binary: stored.clone().unwrap_or_else(|| bare.to_string()),
        env: account::env_of(cfg, provider),
    })
}

fn bad_provider() -> Answer {
    (
        400,
        json!({"error": "provider must be claude_code or codex"}),
    )
}

/// Where a pasted code goes: the running child's stdin, and the line end
/// it takes (a newline on a pipe, a carriage return under a terminal).
struct Input {
    writer: Box<dyn Write + Send>,
    newline: &'static [u8],
}

/// One sign in: what a client reads, and what a cancel needs.
struct Login {
    provider: String,
    view: Mutex<Value>,
    cancelled: AtomicBool,
    /// The tree of the one child the sign in runs now, dropped the moment
    /// it is seen to exit or is replaced, so a cancel kills only a live one.
    tree: Mutex<Option<Tree>>,
    input: Mutex<Option<Input>>,
    /// The person asked for the pseudo terminal run (`POST
    /// /login/{id}/terminal`), and whether it runs.
    terminal: AtomicBool,
    pty: AtomicBool,
}

/// What a claude sign in says while its piped login runs with no URL.
const BROWSER_HINT: &str = "the browser should have opened; if it did not, ask for the link";

/// What it says once the link is being asked for under a terminal, so a
/// client stops offering the ask.
const TERMINAL_HINT: &str = "asking the CLI for the link under a terminal";

const FINAL: [&str; 3] = ["done", "failed", "cancelled"];

impl Login {
    fn state(&self) -> String {
        hold(&self.view)["state"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn finished(&self) -> bool {
        FINAL.contains(&self.state().as_str())
    }

    /// `waiting` with `url` and `code`, unless already finished.
    fn waiting(&self, url: &str, code: Option<&str>) {
        let mut view = hold(&self.view);
        if FINAL.contains(&view["state"].as_str().unwrap_or_default()) {
            return;
        }
        *view = json!({"state": "waiting", "url": url});
        if let Some(code) = code {
            view["code"] = json!(code);
        }
    }

    /// `waiting` with no URL yet and `message`, unless finished or a URL
    /// already shows.
    fn hint(&self, message: &str) {
        let mut view = hold(&self.view);
        let state = view["state"].as_str().unwrap_or_default();
        if FINAL.contains(&state) || view.get("url").is_some() {
            return;
        }
        *view = json!({"state": "waiting", "message": message});
    }

    /// The final `state`, once: a later finish (the flow ending after a
    /// cancel) keeps the first. `done` invalidates the account cache.
    fn finish(&self, state: &str, message: Option<&str>) {
        {
            let mut view = hold(&self.view);
            if FINAL.contains(&view["state"].as_str().unwrap_or_default()) {
                return;
            }
            let mut next = json!({"state": state});
            if let Some(message) = message {
                next["message"] = json!(message);
            }
            *view = next;
        }
        if state == "done" {
            account::invalidate();
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Holds `tree` as the live one; false (and the tree killed) when the
    /// sign in was cancelled before it could be held.
    fn hold(&self, tree: Tree) -> bool {
        let mut slot = hold(&self.tree);
        if self.cancelled() {
            kill(&tree);
            return false;
        }
        *slot = Some(tree);
        true
    }

    /// Cancels: the state first, then the live tree, if any.
    fn end(&self, message: Option<&str>) {
        if self.finished() {
            return;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        self.finish("cancelled", message);
        let mut slot = hold(&self.tree);
        if let Some(tree) = slot.take() {
            kill(&tree);
        }
        drop(slot);
        *hold(&self.input) = None;
    }
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Kills a held tree: on Windows its parent chain first (`taskkill /T`,
/// while the leader still lives, since a launcher can start its program
/// outside the Job Object, as the Python install manager's `python` does),
/// then the job; on Unix its process group.
fn kill(tree: &Tree) {
    #[cfg(windows)]
    omnix::process::kill_tree(tree.pid());
    tree.kill();
}

/// Every sign in by id; only the latest per provider is kept.
static LOGINS: Mutex<Option<HashMap<String, Arc<Login>>>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// `POST /login/{provider}`: starts a sign in, one per provider at a time.
pub fn start(provider: &str, cli: Option<Cli>, timing: Timing) -> Answer {
    let Some(cli) = cli.filter(|_| matches!(provider, "claude_code" | "codex")) else {
        return bad_provider();
    };
    let login = Arc::new(Login {
        provider: provider.to_string(),
        view: Mutex::new(json!({"state": "starting"})),
        cancelled: AtomicBool::new(false),
        tree: Mutex::new(None),
        input: Mutex::new(None),
        terminal: AtomicBool::new(false),
        pty: AtomicBool::new(false),
    });
    let id = format!(
        "login-{}-{}",
        crate::ids::new_run_id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
    {
        let mut logins = hold(&LOGINS);
        let logins = logins.get_or_insert_with(HashMap::new);
        if let Some((running, _)) = logins
            .iter()
            .find(|(_, l)| l.provider == provider && !l.finished())
        {
            return (
                409,
                json!({"error": format!("a sign in to {provider} is already running"), "id": running}),
            );
        }
        logins.retain(|_, l| l.provider != provider);
        logins.insert(id.clone(), login.clone());
    }
    let provider = provider.to_string();
    std::thread::spawn(move || {
        let outcome = if provider == "codex" {
            codex(&login, &cli, timing)
        } else {
            claude(&login, &cli, timing)
        };
        match outcome {
            Ok(()) => login.finish("done", None),
            Err(message) => login.finish("failed", Some(&message)),
        }
    });
    (200, json!({"id": id, "state": "starting"}))
}

fn find(id: &str) -> Option<Arc<Login>> {
    hold(&LOGINS).as_ref().and_then(|all| all.get(id).cloned())
}

/// `GET /login/{id}`.
pub fn view(id: &str) -> Answer {
    match find(id) {
        Some(login) => (200, hold(&login.view).clone()),
        None => (404, json!({"error": "no such sign in"})),
    }
}

/// `POST /login/{id}/cancel`.
pub fn cancel(id: &str) -> Answer {
    match find(id) {
        Some(login) => {
            login.end(None);
            (200, json!({"state": login.state()}))
        }
        None => (404, json!({"error": "no such sign in"})),
    }
}

/// The server's shutdown: every sign in still running is cancelled and
/// its tree killed, so no CLI outlives the server.
pub fn end_all() {
    let running: Vec<Arc<Login>> = hold(&LOGINS)
        .as_ref()
        .map(|all| all.values().cloned().collect())
        .unwrap_or_default();
    for login in running {
        login.end(Some("the server stopped"));
    }
}

/// `POST /login/{id}/terminal`: the person asks for the link, so the
/// waiting claude sign in runs `claude auth login` under the pseudo
/// terminal in place of its piped one.
pub fn terminal(id: &str) -> Answer {
    let Some(login) = find(id) else {
        return (404, json!({"error": "no such sign in"}));
    };
    // Under the view's lock, which a shown URL also takes: a URL already
    // shown, or a second ask, is refused at once.
    let mut view = hold(&login.view);
    if login.provider != "claude_code"
        || view["state"] != "waiting"
        || view.get("url").is_some()
        || login.pty.load(Ordering::SeqCst)
        || login.terminal.swap(true, Ordering::SeqCst)
    {
        return (
            409,
            json!({"error": "this sign in cannot switch to a terminal"}),
        );
    }
    *view = json!({"state": "waiting", "message": TERMINAL_HINT});
    (200, json!({"state": "waiting"}))
}

/// `POST /login/{id}/code`: `{code}` and a line end to the waiting claude
/// sign in's stdin. The code is never echoed or logged.
pub fn code(id: &str, body: &[u8]) -> Answer {
    let Some(login) = find(id) else {
        return (404, json!({"error": "no such sign in"}));
    };
    let code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|b| b["code"].as_str().map(|c| c.trim().to_string()))
        .unwrap_or_default();
    if code.is_empty()
        || code.len() > 512
        || code.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return (400, json!({"error": "paste the code the browser showed"}));
    }
    let refused = || {
        (
            409,
            json!({"error": "this sign in is not waiting for a code"}),
        )
    };
    if login.provider != "claude_code" || login.state() != "waiting" {
        return refused();
    }
    let mut input = hold(&login.input);
    let Some(input) = input.as_mut() else {
        return refused();
    };
    let newline = input.newline;
    let sent = input
        .writer
        .write_all(code.as_bytes())
        .and_then(|()| input.writer.write_all(newline))
        .and_then(|()| input.writer.flush());
    match sent {
        Ok(()) => (200, json!({"state": login.state()})),
        Err(_) => (409, json!({"error": "the CLI no longer reads its input"})),
    }
}

/// `POST /logout/{provider}`: for claude a stored token is removed from
/// `config.toml` and the live environment first, then the CLI's own logout
/// runs; the account cache is invalidated whatever it answered.
pub fn logout(home: &Path, cfg: &Config, provider: &str) -> Answer {
    let args = match provider {
        "claude_code" => &["auth", "logout"][..],
        "codex" => &["logout"][..],
        _ => return bad_provider(),
    };
    let mut cleared = Ok(());
    if provider == "claude_code" {
        // One lock with the token store and the reseed: no lost update.
        let _config = account::config_lock();
        cleared = match stored_token(home) {
            Ok(false) => Ok(()),
            Ok(true) => edit_config(home, |table| {
                if let Some(cc) = table
                    .get_mut("providers")
                    .and_then(|p| p.get_mut("claude_code"))
                    .and_then(|c| c.as_table_mut())
                    && let Some(env) = cc.get_mut("env").and_then(|e| e.as_table_mut())
                {
                    env.remove(TOKEN_VAR);
                    if env.is_empty() {
                        cc.remove("env");
                    }
                }
            }),
            Err(e) => Err(e),
        };
        // The live token goes only once the file holds none, so the two
        // never disagree after a failed write.
        if cleared.is_ok() {
            account::claude_env(cfg)
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(k, _)| k != TOKEN_VAR);
        }
    }
    let Some(cli) = cli_for(cfg, provider) else {
        return bad_provider();
    };
    let said = account::run(&cli.binary, args, &cli.env, CLI_TIMEOUT);
    account::invalidate();
    let mut out = json!({"provider": provider, "ok": false});
    match (said, cleared) {
        (Some((true, _)), Ok(())) => out["ok"] = json!(true),
        (_, Err(e)) => out["message"] = json!(e),
        (Some((false, text)), _) => out["message"] = json!(last_line(&text)),
        (None, _) => out["message"] = json!(format!("{} did not answer", cli.binary)),
    }
    (200, out)
}

/// `POST /login/claude_code/token`: writes `{token}` to `<home>/config.toml`
/// as `[providers.claude_code.env] CLAUDE_CODE_OAUTH_TOKEN`, keeping every
/// other key, and into the live environment, so the next `claude` child
/// gets it. The token is never echoed back.
pub fn store_token(home: &Path, cfg: &Config, body: &[u8]) -> Answer {
    let token = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|b| b["token"].as_str().map(|t| t.trim().to_string()))
        .unwrap_or_default();
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return (
            400,
            json!({"error": "paste the token claude setup-token printed"}),
        );
    }
    let _config = account::config_lock();
    let written = edit_config(home, |table| {
        let mut at = table;
        for key in ["providers", "claude_code", "env"] {
            let slot = at
                .entry(key)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if !slot.is_table() {
                *slot = toml::Value::Table(toml::Table::new());
            }
            let Some(next) = slot.as_table_mut() else {
                unreachable!("a table was just put there")
            };
            at = next;
        }
        at.insert(TOKEN_VAR.into(), toml::Value::String(token.clone()));
    });
    if let Err(e) = written {
        return (500, json!({"error": e}));
    }
    {
        let live = account::claude_env(cfg);
        let mut env = live.write().unwrap_or_else(PoisonError::into_inner);
        env.retain(|(k, _)| k != TOKEN_VAR);
        env.push((TOKEN_VAR.into(), token));
    }
    drop(_config);
    account::invalidate();
    (200, json!({"stored": true}))
}

/// Whether `<home>/config.toml` holds a stored token (none is no).
fn stored_token(home: &Path) -> Result<bool, String> {
    let text = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("config.toml could not be read".into()),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|_| "config.toml does not parse".to_string())?;
    Ok(table
        .get("providers")
        .and_then(|p| p.get("claude_code"))
        .and_then(|c| c.get("env"))
        .and_then(|e| e.get(TOKEN_VAR))
        .is_some())
}

/// Reads `<home>/config.toml` (none reads as empty), applies `edit`, and
/// puts the result in place through a temporary file renamed over it,
/// mode 0600 on Unix, so a crash never leaves half a file and the token
/// is the user's alone. Formatting and comments are not kept: `toml_edit`
/// is not a dependency of this app. An error never carries a value.
fn edit_config(home: &Path, edit: impl FnOnce(&mut toml::Table)) -> Result<(), String> {
    let path = home.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err("config.toml could not be read".into()),
    };
    let mut table: toml::Table =
        toml::from_str(&text).map_err(|_| "config.toml does not parse".to_string())?;
    edit(&mut table);
    let text = toml::to_string_pretty(&table)
        .map_err(|_| "config.toml could not be written".to_string())?;
    let failed = |_| "config.toml could not be written".to_string();
    std::fs::create_dir_all(home).map_err(failed)?;
    let tmp = home.join(format!(
        "config.toml.{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let wrote = opts.open(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    let renamed = wrote.and_then(|()| std::fs::rename(&tmp, &path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed.map_err(failed)
}

// --- Reading what a CLI prints ---

/// Every `https://` URL in `text` that something ends (whitespace, a
/// control character such as an escape, a quote or a bracket), so a URL
/// still arriving is never taken cut short; `closed` takes one running to
/// the end of `text`.
pub fn urls(text: &str, closed: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("https://") {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c.is_control() || "\"'<>`".contains(c))
            .or(closed.then_some(tail.len()));
        let Some(end) = end else { break };
        let url = tail[..end].trim_end_matches(['.', ',', ')', ';']);
        if url.len() > "https://".len() {
            found.push(url.to_string());
        }
        rest = &tail[end.max(1)..];
    }
    found
}

/// `url`'s host, lowercase: what follows `https://` up to a path, query
/// or fragment, its port dropped; `None` for one carrying user info.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    Some(host.to_ascii_lowercase())
}

/// Whether `url` is `https://` on one of `hosts` or a subdomain of one.
pub fn allowed(url: &str, hosts: &[&str]) -> bool {
    host_of(url).is_some_and(|host| {
        hosts
            .iter()
            .any(|h| host == *h || host.ends_with(&format!(".{h}")))
    })
}

/// The first allowed URL in `text`, and the first refused one's host.
fn pick(text: &str, closed: bool, hosts: &[&str]) -> (Option<String>, Option<String>) {
    let found = urls(text, closed);
    let ok = found.iter().find(|u| allowed(u, hosts)).cloned();
    let refused = found
        .iter()
        .find(|u| !allowed(u, hosts))
        .map(|u| host_of(u).unwrap_or_else(|| u.clone()));
    (ok, refused)
}

/// Why a sign in offered no allowed URL.
fn refused_host(host: &str) -> String {
    format!("the CLI offered a sign in page on {host}, which is not an allowed host")
}

/// `text` with ANSI escape sequences (CSI and OSC) removed.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `code` reads as a one-time code: 4 to 32 letters, digits and
/// dashes.
fn is_code(code: &str) -> bool {
    (4..=32).contains(&code.len()) && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `codex login --device-auth`'s one-time code: the first non-empty whole
/// line after the one naming it (`login/src/device_code_auth.rs`'s
/// prompt). `Ok(None)` while it has not arrived, `Err(line)` for a line
/// there that does not read as a code.
pub fn device_code(text: &str) -> Result<Option<String>, String> {
    let plain = strip_ansi(text);
    let Some(at) = plain.find("one-time code") else {
        return Ok(None);
    };
    let Some(eol) = plain[at..].find('\n') else {
        return Ok(None);
    };
    for line in plain[at + eol + 1..].split_inclusive('\n') {
        if !line.ends_with('\n') {
            return Ok(None);
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return if is_code(line) {
            Ok(Some(line.to_string()))
        } else {
            Err(line.chars().take(80).collect())
        };
    }
    Ok(None)
}

/// [`Said::says_signed_in`] for one text.
fn says_signed_in(text: &str) -> bool {
    const SIGNS: [&str; 4] = [
        "logged in",
        "login successful",
        "signed in",
        "authentication successful",
    ];
    text.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        SIGNS.iter().any(|sign| {
            line.match_indices(sign)
                .any(|(at, _)| !line[..at].trim_end().ends_with("not"))
        })
    })
}

/// What the claude CLI's stored sign in looks like from outside: `claude
/// auth status`'s exit and full output, and the credentials file's
/// modification time and size (never its content).
#[derive(PartialEq, Debug)]
struct Snapshot {
    status: Option<(bool, String)>,
    credentials: Option<(std::time::SystemTime, u64)>,
}

impl Snapshot {
    fn take(cli: &Cli) -> Snapshot {
        let credentials = credentials_file(cli)
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        Snapshot {
            status: account::run(&cli.binary, &CLAUDE_STATUS, &cli.env, CLI_TIMEOUT),
            credentials,
        }
    }

    fn signed_in(&self) -> bool {
        self.status.as_ref().is_some_and(|(ok, _)| *ok)
    }
}

/// `.credentials.json` under the `CLAUDE_CONFIG_DIR` the CLI gets (its own
/// environment first, then this process's), else under `~/.claude`, the
/// home read from `HOME` or `USERPROFILE` as the CLI would, then the OS.
fn credentials_file(cli: &Cli) -> Option<std::path::PathBuf> {
    let var = |name: &str| {
        cli.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| std::ffi::OsString::from(v))
            .or_else(|| std::env::var_os(name))
            .filter(|v| !v.is_empty())
    };
    let dir = match var("CLAUDE_CONFIG_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => var("HOME")
            .or_else(|| var("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .or_else(dirs::home_dir)?
            .join(".claude"),
    };
    Some(dir.join(".credentials.json"))
}

/// The last non-empty line of `text`, plain and at most 300 characters, as
/// a failure's message.
fn last_line(text: &str) -> String {
    let plain = strip_ansi(text);
    let line = plain
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("the CLI said nothing");
    line.chars().take(300).collect()
}

/// A chunk of one stream (0 stdout or a terminal, 1 stderr), or its end.
enum Chunk {
    Data(usize, String),
    Closed(usize),
}

/// Reads `pipe` on its own thread as stream `idx`.
fn pump(mut pipe: impl Read + Send + 'static, idx: usize, tx: Sender<Chunk>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            if tx.send(Chunk::Data(idx, text)).is_err() {
                return;
            }
        }
        let _ = tx.send(Chunk::Closed(idx));
    });
}

/// What a child printed, each stream kept apart so a URL is never split by
/// the other's text.
struct Said {
    text: Vec<String>,
    open: Vec<bool>,
}

impl Said {
    fn new(streams: usize) -> Said {
        Said {
            text: vec![String::new(); streams],
            open: vec![true; streams],
        }
    }

    /// Takes what arrived within `wait`.
    fn drain(&mut self, rx: &Receiver<Chunk>, wait: Duration) {
        let mut take = |chunk: Chunk| match chunk {
            Chunk::Data(i, text) => self.text[i].push_str(&text),
            Chunk::Closed(i) => self.open[i] = false,
        };
        match rx.recv_timeout(wait) {
            Ok(chunk) => {
                take(chunk);
                while let Ok(chunk) = rx.try_recv() {
                    take(chunk);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => self.open.iter_mut().for_each(|o| *o = false),
        }
    }

    fn closed(&self) -> bool {
        self.open.iter().all(|o| !o)
    }

    /// The first allowed URL on any stream, and a refused one's host.
    fn pick(&self, hosts: &[&str]) -> (Option<String>, Option<String>) {
        let mut refused = None;
        for (text, open) in self.text.iter().zip(&self.open) {
            let (ok, bad) = pick(text, !open, hosts);
            if ok.is_some() {
                return (ok, None);
            }
            refused = refused.or(bad);
        }
        (None, refused)
    }

    /// Whether a line the child printed says it signed in: `logged in`,
    /// `login successful`, `signed in` or `authentication successful`, any
    /// case, anywhere in the line, never right after `not`.
    fn says_signed_in(&self) -> bool {
        self.text.iter().any(|t| says_signed_in(&strip_ansi(t)))
    }

    /// The failure line: stderr's last line, else stdout's.
    fn last_line(&self) -> String {
        self.text
            .iter()
            .rev()
            .find(|t| !t.trim().is_empty())
            .map_or_else(|| last_line(""), |t| last_line(t))
    }
}

/// A child the sign in started: piped, or under a pseudo terminal.
enum Run {
    Piped(Child),
    Pty {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        _master: Box<dyn MasterPty + Send>,
    },
}

impl Run {
    fn try_wait(&mut self) -> Option<bool> {
        match self {
            Run::Piped(child) => child.try_wait().ok().flatten().map(|s| s.success()),
            Run::Pty { child, .. } => child.try_wait().ok().flatten().map(|s| s.success()),
        }
    }
}

/// `Some(exit 0)` once `run` exited, its tree then dropped from `login`
/// under the same lock a cancel takes, so a cancel never kills a pid
/// already reaped.
fn exited(login: &Login, run: &mut Run) -> Option<bool> {
    let mut tree = hold(&login.tree);
    let status = run.try_wait();
    if status.is_some() {
        *tree = None;
        *hold(&login.input) = None;
    }
    status
}

/// Kills `run`'s tree, if still held, and reaps it.
fn stop(login: &Login, run: &mut Run) {
    let mut slot = hold(&login.tree);
    if let Some(tree) = slot.take() {
        kill(&tree);
    }
    drop(slot);
    *hold(&login.input) = None;
    match run {
        Run::Piped(child) => {
            let _ = child.kill();
            let _ = child.wait();
        }
        Run::Pty { child, .. } => {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `cli` with `args` in a tree `login` holds, stdin piped and kept as the
/// sign in's input, stdout and stderr read apart.
fn spawn_piped(login: &Login, cli: &Cli, args: &[&str]) -> Result<(Run, Receiver<Chunk>), String> {
    let mut cmd = omnix::process::command(&cli.binary);
    cmd.args(args)
        .envs(cli.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, tree) =
        Tree::spawn(&mut cmd).map_err(|e| format!("could not start {}: {e}", cli.binary))?;
    if !login.hold(tree) {
        let mut run = Run::Piped(child);
        stop(login, &mut run);
        return Err("cancelled".into());
    }
    let (tx, rx) = channel();
    let (Some(out), Some(err), Some(stdin)) =
        (child.stdout.take(), child.stderr.take(), child.stdin.take())
    else {
        let mut run = Run::Piped(child);
        stop(login, &mut run);
        return Err("could not read the CLI's output".into());
    };
    pump(out, 0, tx.clone());
    pump(err, 1, tx);
    *hold(&login.input) = Some(Input {
        writer: Box::new(stdin),
        newline: b"\n",
    });
    Ok((Run::Piped(child), rx))
}

/// A writer two owners share: the terminal's cursor answers and a pasted
/// code.
struct Shared(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        hold(&self.0).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        hold(&self.0).flush()
    }
}

/// `cli` with `args` under a pseudo terminal (ConPTY on Windows), wide
/// enough that a URL never wraps, its process adopted into a tree `login`
/// holds before the terminal lets it run.
fn spawn_pty(login: &Login, cli: &Cli, args: &[&str]) -> Result<(Run, Receiver<Chunk>), String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 50,
            cols: 400,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("could not open a terminal: {e}"))?;
    // A `.cmd` shim (an npm install) runs through `cmd.exe`, its path with
    // native separators, which ConPTY's `CreateProcessW` will not start
    // itself.
    let batch = cfg!(windows)
        && Path::new(&cli.binary)
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("cmd") || x.eq_ignore_ascii_case("bat"));
    let mut cmd = if batch {
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/d", "/c", &cli.binary.replace('/', MAIN_SEPARATOR_STR)]);
        cmd
    } else {
        CommandBuilder::new(&cli.binary)
    };
    cmd.args(args);
    if let Ok(cwd) = std::env::current_dir() {
        cmd.cwd(cwd);
    }
    for (k, v) in &cli.env {
        cmd.env(k, v);
    }
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("could not start {}: {e}", cli.binary))?;
    drop(pair.slave);
    let mut run = Run::Pty {
        child,
        _master: pair.master,
    };
    let Run::Pty {
        child: spawned,
        _master: master,
    } = &run
    else {
        unreachable!("just built as a terminal run")
    };
    let tree = Tree::adopt(spawned.process_id().unwrap_or(0));
    let reader = master.try_clone_reader();
    let writer = master.take_writer();
    if !login.hold(tree) {
        stop(login, &mut run);
        return Err("cancelled".into());
    }
    let (Ok(reader), Ok(writer)) = (reader, writer) else {
        stop(login, &mut run);
        return Err("could not read the terminal".into());
    };
    let writer = Arc::new(Mutex::new(writer));
    let (tx, rx) = channel();
    let (seen, chunks) = channel::<Chunk>();
    pump(reader, 0, seen);
    // ConPTY opened with `PSEUDOCONSOLE_INHERIT_CURSOR` (as `portable_pty`
    // opens it) asks for the cursor (`ESC [ 6 n`) and holds the child until
    // it hears back, so every ask is answered as a terminal would.
    let answer = writer.clone();
    std::thread::spawn(move || {
        for chunk in chunks {
            if let Chunk::Data(_, text) = &chunk
                && text.contains("\u{1b}[6n")
            {
                let mut w = hold(&answer);
                let _ = w.write_all(b"\x1b[1;1R").and_then(|()| w.flush());
            }
            if tx.send(chunk).is_err() {
                break;
            }
        }
    });
    *hold(&login.input) = Some(Input {
        writer: Box::new(Shared(writer)),
        newline: b"\r",
    });
    Ok((run, rx))
}

/// Whether the provider's status command exits 0.
fn signed_in(cli: &Cli, args: &[&str]) -> bool {
    account::run(&cli.binary, args, &cli.env, CLI_TIMEOUT).is_some_and(|(ok, _)| ok)
}

fn timed_out(t: Timing) -> String {
    format!(
        "no sign in within {} minutes",
        t.timeout.as_secs().div_ceil(60)
    )
}

// --- Claude ---

const CLAUDE_STATUS: [&str; 2] = ["auth", "status"];

/// `claude auth login`, piped first. With no URL within `url_wait` the
/// piped child is kept (it may have opened the browser and wait on its
/// local callback) and the state says so; the pseudo terminal run starts
/// when the person asks (`POST /login/{id}/terminal`) or the piped child
/// exits with no URL and no sign in. A URL on another host fails at once.
/// Done when the stored credential changed or the CLI said so (the module
/// doc), judged from a [`Snapshot`] taken before the start.
fn claude(login: &Login, cli: &Cli, t: Timing) -> Result<(), String> {
    let started = Instant::now();
    let before = Snapshot::take(cli);
    let was_in = before.signed_in();
    if login.cancelled() {
        return Err("cancelled".into());
    }
    let (mut run, mut rx) = spawn_piped(login, cli, &["auth", "login"])?;
    let mut said = Said::new(2);
    let child_started = Instant::now();
    let mut url: Option<String> = None;
    let mut pty = false;
    // When the child exited: a pseudo terminal's output never closes while
    // its master lives, so a second after the exit stands for the close.
    let mut exited_at: Option<Instant> = None;
    let mut next_poll = Instant::now() + t.poll;
    let outcome = loop {
        if login.cancelled() {
            break Err("cancelled".into());
        }
        said.drain(&rx, Duration::from_millis(100));
        if url.is_none() {
            let (ok, bad) = said.pick(&CLAUDE_HOSTS);
            if let Some(host) = bad {
                break Err(refused_host(&host));
            }
            if let Some(found) = ok {
                login.waiting(&found, None);
                url = Some(found);
            }
        }
        // An exit is judged before any terminal ask, so an ask that lands
        // after a finished callback sign in never starts a second CLI.
        let status = exited(login, &mut run);
        if status.is_some() {
            exited_at.get_or_insert_with(Instant::now);
        }
        if let Some(ok) = status {
            let settled =
                said.closed() || exited_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(1));
            if settled {
                let now = Snapshot::take(cli);
                let changed = now != before || said.says_signed_in();
                if now.signed_in() && (!was_in || (ok && changed)) {
                    break Ok(());
                }
                // Nothing new was signed in and no link showed: the
                // terminal run is safe and may show one.
                if url.is_none() && !pty {
                    login.hint(TERMINAL_HINT);
                    (run, rx) = spawn_pty(login, cli, &["auth", "login"])?;
                    pty = true;
                    login.pty.store(true, Ordering::SeqCst);
                    exited_at = None;
                    said = Said::new(1);
                    continue;
                }
                break Err(if ok {
                    "the CLI ended without a new sign in".into()
                } else {
                    said.last_line()
                });
            }
        } else {
            let asked = login.terminal.load(Ordering::SeqCst);
            if url.is_none() && !pty && !asked && child_started.elapsed() >= t.url_wait {
                login.hint(BROWSER_HINT);
            }
            if url.is_none() && !pty && asked {
                stop(login, &mut run);
                (run, rx) = spawn_pty(login, cli, &["auth", "login"])?;
                pty = true;
                login.pty.store(true, Ordering::SeqCst);
                exited_at = None;
                said = Said::new(1);
                continue;
            }
        }
        if Instant::now() >= next_poll {
            if !was_in && signed_in(cli, &CLAUDE_STATUS) {
                break Ok(());
            }
            next_poll = Instant::now() + t.poll;
        }
        if started.elapsed() >= t.timeout {
            break Err(timed_out(t));
        }
    };
    stop(login, &mut run);
    outcome
}

// --- Codex ---

const CODEX_STATUS: [&str; 2] = ["login", "status"];

/// The app server first, `codex login --device-auth` when it will not
/// answer; `Ok` once `codex login status` exits 0.
fn codex(login: &Login, cli: &Cli, t: Timing) -> Result<(), String> {
    match app_server(login, cli, t) {
        Ok(result) => result?,
        Err(Unanswered) if login.cancelled() => return Err("cancelled".into()),
        Err(Unanswered) => device_auth(login, cli, t)?,
    }
    if signed_in(cli, &CODEX_STATUS) {
        Ok(())
    } else {
        Err("the sign in ended but codex login status says signed out".into())
    }
}

/// The app server would not start or answer, or refused both logins.
struct Unanswered;

/// One JSON-RPC line out.
fn send(stdin: &mut impl Write, message: &Value) -> Result<(), Unanswered> {
    writeln!(stdin, "{message}")
        .and_then(|()| stdin.flush())
        .map_err(|_| Unanswered)
}

/// Lines in until `id`'s answer, by `deadline`: its `result`, or `Err(None)`
/// for an `error` answer, `Err(Some(Unanswered))` for none.
fn answer(
    lines: &Receiver<Value>,
    id: u64,
    deadline: Instant,
) -> Result<Value, Option<Unanswered>> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = lines.recv_timeout(left).map_err(|_| Some(Unanswered))?;
        if line["id"] == json!(id) && line.get("method").is_none() {
            return match line.get("result") {
                Some(result) => Ok(result.clone()),
                None => Err(None),
            };
        }
    }
}

/// `codex app-server`: `initialize`, `initialized`, then
/// `account/login/start` as `chatgpt`, else as `chatgptDeviceCode`, then
/// the `account/login/completed` notification.
fn app_server(login: &Login, cli: &Cli, t: Timing) -> Result<Result<(), String>, Unanswered> {
    let mut cmd = omnix::process::command(&cli.binary);
    cmd.arg("app-server")
        .envs(cli.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, tree) = Tree::spawn(&mut cmd).map_err(|_| Unanswered)?;
    let streams = (child.stdin.take(), child.stdout.take());
    let mut run = Run::Piped(child);
    if !login.hold(tree) {
        stop(login, &mut run);
        return Err(Unanswered);
    }
    let (Some(mut stdin), Some(stdout)) = streams else {
        stop(login, &mut run);
        return Err(Unanswered);
    };
    let (tx, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && tx.send(value).is_err()
            {
                break;
            }
        }
    });
    let outcome = (|| {
        let deadline = Instant::now() + t.url_wait;
        let version = env!("CARGO_PKG_VERSION");
        send(
            &mut stdin,
            &json!({"id": 0, "method": "initialize", "params": {
                "clientInfo": {"name": "omnix", "title": "Omnix", "version": version}}}),
        )?;
        answer(&lines, 0, deadline).map_err(|_| Unanswered)?;
        send(&mut stdin, &json!({"method": "initialized"}))?;
        let mut started = None;
        for (id, kind) in [(1, "chatgpt"), (2, "chatgptDeviceCode")] {
            send(
                &mut stdin,
                &json!({"id": id, "method": "account/login/start", "params": {"type": kind}}),
            )?;
            match answer(&lines, id, deadline) {
                Ok(result) => {
                    started = Some(result);
                    break;
                }
                Err(None) => continue,
                Err(Some(none)) => return Err(none),
            }
        }
        let started = started.ok_or(Unanswered)?;
        let url = started["authUrl"]
            .as_str()
            .or(started["verificationUrl"].as_str())
            .ok_or(Unanswered)?;
        if !allowed(url, &CODEX_HOSTS) {
            return Ok(Err(refused_host(
                &host_of(url).unwrap_or_else(|| url.to_string()),
            )));
        }
        let code = started["userCode"].as_str();
        if let Some(code) = code
            && !is_code(code)
        {
            return Ok(Err(
                "codex gave a device code that does not read as one".into()
            ));
        }
        login.waiting(url, code);
        let login_id = started["loginId"].clone();
        let deadline = Instant::now() + t.timeout;
        Ok(loop {
            if login.cancelled() {
                let _ = send(
                    &mut stdin,
                    &json!({"id": 3, "method": "account/login/cancel", "params": {"loginId": login_id}}),
                );
                break Err("cancelled".to_string());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Err(timed_out(t));
            }
            match lines.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(line) if line["method"] == "account/login/completed" => {
                    let params = &line["params"];
                    if params["loginId"] != login_id && !params["loginId"].is_null() {
                        continue;
                    }
                    break if params["success"] == true {
                        Ok(())
                    } else {
                        Err(params["error"]
                            .as_str()
                            .unwrap_or("codex refused the sign in")
                            .to_string())
                    };
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break Err("codex app-server exited before the sign in ended".into());
                }
            }
        })
    })();
    drop(stdin);
    stop(login, &mut run);
    outcome
}

/// `codex login --device-auth` with piped stdio: the URL and the code from
/// its stdout, `Ok` on its exit 0. A code line that does not read as a
/// code, or a URL on another host, fails at once.
fn device_auth(login: &Login, cli: &Cli, t: Timing) -> Result<(), String> {
    let (mut run, rx) = spawn_piped(login, cli, &["login", "--device-auth"])?;
    let started = Instant::now();
    let mut said = Said::new(2);
    let mut shown = false;
    let outcome = loop {
        if login.cancelled() {
            break Err("cancelled".into());
        }
        said.drain(&rx, Duration::from_millis(100));
        if !shown {
            let (url, refused) = pick(&said.text[0], !said.open[0], &CODEX_HOSTS);
            match (url, refused, device_code(&said.text[0])) {
                (_, _, Err(line)) => {
                    break Err(format!(
                        "codex printed a code that does not read as one: {line}"
                    ));
                }
                (None, Some(host), _) => break Err(refused_host(&host)),
                (Some(url), _, Ok(Some(code))) => {
                    login.waiting(&url, Some(&code));
                    shown = true;
                }
                _ => {}
            }
        }
        if let Some(ok) = exited(login, &mut run)
            && said.closed()
        {
            break if ok { Ok(()) } else { Err(said.last_line()) };
        }
        if started.elapsed() >= t.timeout {
            break Err(timed_out(t));
        }
    };
    stop(login, &mut run);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_is_taken_once_something_ends_it() {
        let text =
            "Open \u{1b}[34mhttps://claude.ai/oauth/authorize?code=true&x=1\u{1b}[0m to sign in";
        assert_eq!(
            urls(text, false),
            vec!["https://claude.ai/oauth/authorize?code=true&x=1"]
        );
        assert!(
            urls("go to https://a.b/c", false).is_empty(),
            "still arriving"
        );
        assert_eq!(urls("go to https://a.b/c", true), vec!["https://a.b/c"]);
        assert_eq!(urls("see https://a.b/c.\n", false), vec!["https://a.b/c"]);
        assert!(urls("no link here\n", true).is_empty());
        let osc = "\u{1b}]8;;https://x.y/z\u{1b}\\link\u{1b}]8;;\u{1b}\\";
        assert_eq!(urls(osc, false), vec!["https://x.y/z"]);
        assert_eq!(
            urls("a https://one.io/x b https://two.io/y\n", false),
            vec!["https://one.io/x", "https://two.io/y"]
        );
    }

    #[test]
    fn only_https_on_a_providers_own_hosts_is_shown() {
        for ok in [
            "https://claude.ai/oauth/authorize?x=1",
            "https://console.anthropic.com/oauth",
            "https://claude.com/cai/oauth/authorize?x=1",
            "https://platform.claude.com/oauth",
            "https://www.anthropic.com/x",
            "https://CLAUDE.AI:443/x",
        ] {
            assert!(allowed(ok, &CLAUDE_HOSTS), "{ok}");
        }
        for bad in [
            "https://claude.ai.evil.example/x",
            "https://evilclaude.ai/x",
            "https://claude.ai@evil.example/x",
            "http://claude.ai/x",
            "https://auth.openai.com/x",
        ] {
            assert!(!allowed(bad, &CLAUDE_HOSTS), "{bad}");
        }
        assert!(allowed(
            "https://auth.openai.com/codex/device",
            &CODEX_HOSTS
        ));
        assert!(allowed("https://chatgpt.com/x", &CODEX_HOSTS));
        assert!(!allowed("https://claude.ai/x", &CODEX_HOSTS));
        let (ok, refused) = pick(
            "docs https://evil.example/a then https://claude.ai/oauth\n",
            false,
            &CLAUDE_HOSTS,
        );
        assert_eq!(ok.as_deref(), Some("https://claude.ai/oauth"));
        assert_eq!(refused.as_deref(), Some("evil.example"));
    }

    /// Codex's own prompt (`login/src/device_code_auth.rs`), colours and
    /// all.
    #[test]
    fn the_device_prompt_gives_its_url_and_code() {
        let prompt = "\nWelcome to Codex [v\u{1b}[90m0.1\u{1b}[0m]\n\nFollow these steps to sign in with ChatGPT using device code authorization:\n\n1. Open this link in your browser and sign in to your account\n   \u{1b}[94mhttps://auth.openai.com/codex/device\u{1b}[0m\n\n2. Enter this one-time code \u{1b}[90m(expires in 15 minutes)\u{1b}[0m\n   \u{1b}[94mABCD-1234\u{1b}[0m\n\n";
        assert_eq!(
            urls(prompt, false),
            vec!["https://auth.openai.com/codex/device"]
        );
        assert_eq!(device_code(prompt), Ok(Some("ABCD-1234".into())));
        assert_eq!(device_code("2. Enter this one-time code\n"), Ok(None));
        assert_eq!(device_code("2. Enter this one-time code\n   AB"), Ok(None));
        assert_eq!(
            device_code("2. Enter this one-time code\n   not a code!\n"),
            Err("not a code!".into())
        );
    }

    #[test]
    fn a_printed_sign_in_is_read_in_any_wording_but_never_after_not() {
        for yes in [
            "Login successful. Press Enter",
            "You are now Logged in as someone",
            "Signed in.",
            "Authentication successful!",
        ] {
            assert!(says_signed_in(yes), "{yes}");
        }
        for no in ["Not logged in", "You are not signed in", "Opening browser"] {
            assert!(!says_signed_in(no), "{no}");
        }
    }

    #[test]
    fn a_failure_reads_the_last_plain_line() {
        assert_eq!(
            last_line("a\n\u{1b}[31mError: denied\u{1b}[0m\n\n"),
            "Error: denied"
        );
        assert_eq!(last_line(""), "the CLI said nothing");
    }

    #[test]
    fn only_claude_code_and_codex_sign_in() {
        let cli = Some(Cli {
            binary: "x".into(),
            env: Vec::new(),
        });
        assert_eq!(start("openai", cli, Timing::REAL).0, 400);
        assert_eq!(start("claude_code", None, Timing::REAL).0, 400);
        let home = tempfile::tempdir().unwrap();
        assert_eq!(logout(home.path(), &Config::default(), "local").0, 400);
        assert_eq!(view("login-none").0, 404);
        assert_eq!(cancel("login-none").0, 404);
        assert_eq!(code("login-none", br#"{"code":"abc"}"#).0, 404);
    }

    #[test]
    fn the_cli_is_the_stored_binary_else_the_bare_name() {
        let mut cfg = Config::default();
        assert_eq!(cli_for(&cfg, "codex").unwrap().binary, "codex");
        cfg.providers.claude_code.binary = Some("/opt/claude".into());
        assert_eq!(cli_for(&cfg, "claude_code").unwrap().binary, "/opt/claude");
        assert!(cli_for(&cfg, "openai").is_none());
    }

    /// `[providers.codex.env]` reaches the codex CLI a sign in and sign out
    /// run, as it reaches the status probe: a `CODEX_HOME` naming a second
    /// account's home is the home signed out. The fake is named by its
    /// absolute path, and its own call log proves it alone ran.
    #[test]
    fn a_codex_sign_out_runs_with_the_codex_env_table() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let bin = if cfg!(windows) {
            let bin = dir.path().join("fake_codex.bat");
            std::fs::write(
                &bin,
                format!(
                    "@echo off\r\necho %CODEX_HOME% %*>>\"{}\"\r\nif \"%CODEX_HOME%\"==\"second-home\" exit /b 0\r\necho Not this home\r\nexit /b 1\r\n",
                    log.display()
                ),
            )
            .unwrap();
            bin
        } else {
            let bin = dir.path().join("fake_codex.sh");
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\necho \"$CODEX_HOME $*\" >> '{}'\n[ \"$CODEX_HOME\" = second-home ] && exit 0\necho Not this home\nexit 1\n",
                    log.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::thread::sleep(Duration::from_millis(200));
            bin
        };
        let mut cfg = Config::default();
        cfg.providers.codex.binary = Some(bin.display().to_string());
        cfg.providers
            .codex
            .env
            .insert("CODEX_HOME".into(), "second-home".into());
        assert!(
            cli_for(&cfg, "codex")
                .unwrap()
                .env
                .contains(&("CODEX_HOME".into(), "second-home".into()))
        );
        let home = tempfile::tempdir().unwrap();
        let (status, body) = logout(home.path(), &cfg, "codex");
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(calls.trim(), "second-home logout", "{body}");
        assert_eq!((status, &body["ok"]), (200, &json!(true)), "{body}");
    }

    /// The flows end to end against fake CLIs: one Python script each,
    /// run as itself on Unix and through a `.cmd` shim on Windows, so the
    /// pseudo terminal, its cursor answer, the `cmd.exe /d /c` shim and the
    /// Job Object kill run in `cargo test` on both. The Windows paths run
    /// only on a developer machine: the Windows CI job builds the desktop
    /// crate only, and the Linux gate runs the Unix paths. Every fake is named by
    /// its absolute path; none is ever looked up on `PATH`.
    mod fakes {
        use super::*;

        const FAST: Timing = Timing {
            poll: Duration::from_millis(200),
            url_wait: Duration::from_millis(1500),
            timeout: Duration::from_secs(25),
        };

        /// What every fake starts with: its call log, which records each
        /// call and whether stdout was a terminal, and a few helpers.
        const PRELUDE: &str = r#"import json, os, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
args = sys.argv[1:]
cmd = " ".join(args[:2])
tty = sys.stdout.isatty()
with open(os.path.join(HERE, "calls.log"), "a") as f:
    f.write(" ".join(args) + (" tty" if tty else "") + "\n")
def has(name):
    return os.path.exists(os.path.join(HERE, name))
def touch(name):
    open(os.path.join(HERE, name), "a").close()
def out(text):
    sys.stdout.write(text + "\n")
    sys.stdout.flush()
def err(text):
    sys.stderr.write(text + "\n")
    sys.stderr.flush()
def wait_for(name):
    while not has(name):
        time.sleep(0.05)
def mark_pid():
    with open(os.path.join(HERE, "pid"), "w") as f:
        f.write(str(os.getpid()))
"#;

        /// One serial lane: the registry, the one sign in per provider
        /// rule and the live environment are process wide. A test that
        /// failed may have left a sign in running; it is ended first.
        /// `None`, saying so, when no Python runs the fakes: the test
        /// then skips.
        fn serial() -> Option<std::sync::MutexGuard<'static, ()>> {
            if python().is_none() {
                // CI must run them: a missing Python there is a failure.
                assert!(
                    std::env::var_os("CI").is_none(),
                    "the fake CLIs need python3 or python on PATH, and CI is set"
                );
                eprintln!("skipped: the fake CLIs need python3 or python on PATH");
                return None;
            }
            let lane = hold(&crate::account::CLAUDE_ENV_LANE);
            end_all();
            Some(lane)
        }

        /// The Python the fakes run with: `python3`, else `python`.
        fn python() -> Option<&'static str> {
            static FOUND: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
            *FOUND.get_or_init(|| {
                ["python3", "python"].into_iter().find(|p| {
                    omnix::process::command(p)
                        .arg("--version")
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                })
            })
        }

        /// A fake CLI `name` in `dir` running `body` after the prelude;
        /// answers its absolute path.
        fn fake(dir: &Path, name: &str, body: &str) -> String {
            let script = format!("{PRELUDE}{body}\n");
            // Written by a `sh` child, never through a descriptor of this
            // process: a spawn on another test's thread forks with such a
            // descriptor open, and until that fork execs, running the fake
            // fails with ETXTBSY (read as "did not answer").
            #[cfg(unix)]
            let path = {
                let path = dir.join(name);
                let python = python().unwrap_or("python3");
                let mut sh = omnix::process::command("sh")
                    .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
                    .arg(&path)
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap();
                sh.stdin
                    .take()
                    .unwrap()
                    .write_all(format!("#!/usr/bin/env {python}\n{script}").as_bytes())
                    .unwrap();
                assert!(sh.wait().unwrap().success(), "the fake was not written");
                path
            };
            #[cfg(windows)]
            let path = {
                std::fs::write(dir.join(format!("{name}.py")), script).unwrap();
                let path = dir.join(format!("{name}.cmd"));
                let python = python().unwrap_or("python");
                std::fs::write(&path, format!("@{python} \"%~dp0{name}.py\" %*\r\n")).unwrap();
                path
            };
            assert!(path.is_absolute(), "a fake is named by its absolute path");
            path.display().to_string()
        }

        /// The fake's CLI, its `CLAUDE_CONFIG_DIR` a folder beside it, so
        /// the credentials snapshot never reads the user's own `~/.claude`.
        fn cli(binary: String) -> Option<Cli> {
            let config = Path::new(&binary)
                .parent()
                .unwrap()
                .join("claude-config")
                .display()
                .to_string();
            Some(Cli {
                binary,
                env: vec![("CLAUDE_CONFIG_DIR".into(), config)],
            })
        }

        fn calls(dir: &Path) -> String {
            std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default()
        }

        /// How long `until` and `until_url` poll before the test fails as
        /// hung; each returns the moment its state shows. A loaded machine
        /// took past 30 s to end a sign in at its 25 s deadline, the fake's
        /// status asks slowing each pass of the loop.
        const POLL_BOUND: Duration = Duration::from_secs(120);

        /// Polls `id` until `state`, answering the last view.
        fn until(id: &str, state: &str) -> Value {
            let deadline = Instant::now() + POLL_BOUND;
            loop {
                let (_, v) = view(id);
                if v["state"] == state {
                    return v;
                }
                assert!(Instant::now() < deadline, "never {state}: {v}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Polls `id` until it shows a URL, answering the view.
        fn until_url(id: &str) -> Value {
            let deadline = Instant::now() + POLL_BOUND;
            loop {
                let (_, v) = view(id);
                if v.get("url").is_some() {
                    return v;
                }
                assert!(Instant::now() < deadline, "never a url: {v}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        fn id_of(answer: Answer) -> String {
            assert_eq!(answer.0, 200, "{}", answer.1);
            answer.1["id"].as_str().unwrap().to_string()
        }

        /// Whether the process the fake recorded in `pid` still runs.
        fn alive(dir: &Path) -> bool {
            let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
            let pid = pid.trim();
            if cfg!(windows) {
                omnix::process::command("tasklist")
                    .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                    .output()
                    .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(pid))
            } else {
                omnix::process::command("kill")
                    .args(["-0", pid])
                    .status()
                    .is_ok_and(|s| s.success())
            }
        }

        fn gone(dir: &Path) {
            let deadline = Instant::now() + POLL_BOUND;
            while alive(dir) {
                assert!(Instant::now() < deadline, "the fake outlived its sign in");
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        fn wait_file(dir: &Path, name: &str) {
            let deadline = Instant::now() + POLL_BOUND;
            while !dir.join(name).exists() {
                assert!(Instant::now() < deadline, "no {name}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// A claude whose status reads the `in` marker.
        const CLAUDE_STATUS_BODY: &str = r#"if cmd == "auth status":
    sys.exit(0 if has("in") else 1)
"#;

        /// The URL on piped stdout, done once the "browser" (the test)
        /// leaves the marker; a second sign in while one runs is refused.
        #[test]
        fn claude_piped_url_then_done_and_one_at_a_time() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('Opening browser to sign in')\nout('https://claude.ai/oauth/authorize?state=abc')\ntime.sleep(60)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin.clone()), FAST));
            let v = until(&id, "waiting");
            assert_eq!(v["url"], "https://claude.ai/oauth/authorize?state=abc");
            assert!(v.get("code").is_none());
            let again = start("claude_code", cli(bin), FAST);
            assert_eq!(again.0, 409);
            assert_eq!(again.1["id"], json!(id));
            std::fs::write(dir.path().join("in"), "").unwrap();
            until(&id, "done");
            assert!(
                calls(dir.path()).lines().any(|l| l == "auth login"),
                "{}",
                calls(dir.path())
            );
        }

        /// No URL on a pipe within the wait: the piped login is kept and
        /// the state says the browser should have opened; asked for the
        /// link, the pseudo terminal run supplies it, its cursor ask
        /// answered (on Windows ConPTY holds the child until then, and the
        /// `.cmd` shim runs through `cmd.exe /d /c`).
        #[test]
        fn claude_with_no_url_on_a_pipe_is_run_under_a_terminal_on_request() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}if tty:\n    out('\\x1b[1mBrowser did not open? Use https://claude.ai/oauth/tty\\x1b[0m')\ntime.sleep(60)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            let v = until(&id, "waiting");
            assert_eq!(v, json!({"state": "waiting", "message": BROWSER_HINT}));
            std::thread::sleep(FAST.url_wait);
            assert!(
                !calls(dir.path()).contains("tty"),
                "the piped login is kept"
            );
            assert_eq!(terminal(&id), (200, json!({"state": "waiting"})));
            assert_eq!(terminal(&id).0, 409, "a second ask, at once");
            assert_eq!(until_url(&id)["url"], "https://claude.ai/oauth/tty");
            assert_eq!(terminal(&id).0, 409, "already under the terminal");
            std::fs::write(dir.path().join("in"), "").unwrap();
            until(&id, "done");
            assert!(
                calls(dir.path()).contains("auth login tty"),
                "{}",
                calls(dir.path())
            );
        }

        /// A piped login that opened the browser itself and prints nothing
        /// is never killed: its own callback finishes the sign in.
        #[test]
        fn claude_keeps_a_silent_piped_login_until_its_callback_signs_in() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}wait_for('in')\nout('Login successful')\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            assert_eq!(until(&id, "waiting")["message"], BROWSER_HINT);
            std::thread::sleep(FAST.url_wait);
            std::fs::write(dir.path().join("in"), "").unwrap();
            until(&id, "done");
            assert!(!calls(dir.path()).contains("tty"), "{}", calls(dir.path()));
            assert_eq!(terminal(&id).0, 409, "not waiting");
        }

        /// A piped login that exits 0 with no URL and still signed out
        /// signed nothing in: it goes to the terminal, which shows a URL.
        #[test]
        fn claude_exiting_0_signed_out_on_a_pipe_is_run_under_a_terminal() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}if not tty:\n    sys.exit(0)\nout('https://claude.ai/oauth/exit0')\nwait_for('in')\nout('Login successful')\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            assert_eq!(until_url(&id)["url"], "https://claude.ai/oauth/exit0");
            assert_eq!(terminal(&id).0, 409, "a URL already shows");
            std::fs::write(dir.path().join("in"), "").unwrap();
            until(&id, "done");
            assert!(calls(dir.path()).contains("auth login tty"));
        }

        /// Already signed in (a stored token): a login that merely exits 0
        /// is no new sign in, whatever the status says.
        #[test]
        fn claude_already_signed_in_and_a_bare_exit_0_is_no_new_sign_in() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("in"), "").unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('https://claude.ai/oauth/bare')\ntime.sleep(1)\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            let v = until(&id, "failed");
            assert_eq!(v["message"], "the CLI ended without a new sign in");
        }

        /// Already signed in, a piped login that exits 0 with no URL signed
        /// nothing new in: it goes to the terminal like any other, which
        /// says so first.
        #[test]
        fn claude_already_signed_in_exiting_0_with_no_url_goes_to_the_terminal() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("in"), "").unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}if not tty:\n    sys.exit(0)\nout('https://claude.ai/oauth/again-tty')\nwait_for('go')\nout('Login successful')\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            assert_eq!(until_url(&id)["url"], "https://claude.ai/oauth/again-tty");
            assert!(calls(dir.path()).contains("auth login tty"));
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        /// No success line, but `claude auth status`'s output changed: the
        /// stored credential changed, so it is done.
        #[test]
        fn claude_status_output_changing_with_no_success_line_is_done() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                "if cmd == 'auth status':\n    out(json.dumps({'loggedIn': True, 'account': 'b' if has('new') else 'a'}))\n    sys.exit(0)\nout('https://claude.ai/oauth/switch')\nwait_for('go')\ntouch('new')\nsys.exit(0)",
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            until_url(&id);
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        /// No success line and the same status, but the credentials file
        /// under `CLAUDE_CONFIG_DIR` was rewritten: done.
        #[test]
        fn claude_credentials_file_changing_is_done() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("in"), "").unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('https://claude.ai/oauth/creds')\nwait_for('go')\nd = os.environ['CLAUDE_CONFIG_DIR']\nos.makedirs(d, exist_ok=True)\nopen(os.path.join(d, '.credentials.json'), 'w').write('{{\"fake\": 1}}')\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            until_url(&id);
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        /// A piped run that exits 1 at once goes to the terminal at once.
        #[test]
        fn claude_exiting_1_on_a_pipe_is_run_under_a_terminal() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}if not tty:\n    err('Error: Raw mode is not supported')\n    sys.exit(1)\nout('https://claude.ai/oauth/after-exit')\ntime.sleep(60)"
                ),
            );
            // A URL wait longer than `until_url`'s own bound: the URL can
            // only show in time if the exit, not the wait, started the
            // terminal run. A wall clock bound of the wait plus 8 s was
            // missed on a loaded machine, where three starts of the fake
            // took longer.
            let patient = Timing {
                url_wait: POLL_BOUND * 2,
                ..FAST
            };
            let started = Instant::now();
            let id = id_of(start("claude_code", cli(bin), patient));
            assert_eq!(until_url(&id)["url"], "https://claude.ai/oauth/after-exit");
            assert!(started.elapsed() < patient.url_wait);
            cancel(&id);
        }

        /// A claude that never prints a URL in either mode fails at the
        /// timeout.
        #[test]
        fn claude_with_no_url_anywhere_times_out() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!("{CLAUDE_STATUS_BODY}time.sleep(60)"),
            );
            // FAST's 25 s for the whole sign in: with 5 s, a loaded machine
            // spent the deadline starting the fake's status ask and its
            // `auth login` and failed the run before it ever showed
            // `waiting`. The test waits out the deadline once, after the
            // terminal ask.
            let id = id_of(start("claude_code", cli(bin), FAST));
            until(&id, "waiting");
            terminal(&id);
            let v = until(&id, "failed");
            assert!(
                v["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("no sign in within"),
                "{v}"
            );
            assert!(
                calls(dir.path()).contains("auth login tty"),
                "both modes ran"
            );
        }

        /// A URL on another host is never shown, and the failure names it.
        #[test]
        fn claude_url_on_a_refused_host_is_never_shown() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('https://evil.example/oauth?x=1')\ntime.sleep(60)"
                ),
            );
            let started = Instant::now();
            let id = id_of(start("claude_code", cli(bin), FAST));
            let v = until(&id, "failed");
            // At once: before the sign in's own timeout (the fake sleeps 60 s).
            assert!(started.elapsed() < FAST.timeout, "at once");
            assert!(v.get("url").is_none());
            assert!(
                v["message"].as_str().unwrap().contains("evil.example"),
                "{v}"
            );
        }

        /// A cancel kills the login's tree and stays cancelled.
        #[test]
        fn claude_cancel_kills_the_login() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}mark_pid()\nout('https://claude.ai/oauth/c')\ntime.sleep(60)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            until(&id, "waiting");
            wait_file(dir.path(), "pid");
            assert_eq!(cancel(&id), (200, json!({"state": "cancelled"})));
            gone(dir.path());
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(view(&id).1["state"], "cancelled");
        }

        /// A login that fails names the CLI's own last line, read from
        /// stderr apart from stdout.
        #[test]
        fn claude_failing_names_its_last_line() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('https://claude.ai/oauth/f')\nerr('Error: OAuth denied')\nsys.exit(1)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            let v = until(&id, "failed");
            assert_eq!(v["message"], "Error: OAuth denied");
        }

        /// A status already 0 before the sign in (a stored token, say)
        /// is no transition: still waiting after several polls, done only
        /// once the login itself exits 0.
        #[test]
        fn claude_already_signed_in_is_done_only_on_the_logins_own_exit() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("in"), "").unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}out('https://claude.ai/oauth/again')\nwait_for('go')\nout('Login successful')\nsys.exit(0)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            until(&id, "waiting");
            std::thread::sleep(FAST.poll * 5);
            assert_eq!(view(&id).1["state"], "waiting");
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        /// A code the browser shows, pasted back: on a pipe and under the
        /// terminal, the CLI reads it as its input line.
        #[test]
        fn claude_takes_a_pasted_code_on_a_pipe_and_a_terminal() {
            let Some(_one) = serial() else { return };
            for terminal in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let gate = if terminal {
                    "if tty:\n    "
                } else {
                    "if True:\n    "
                };
                let bin = fake(
                    dir.path(),
                    "claude",
                    &format!(
                        "{CLAUDE_STATUS_BODY}{gate}out('https://claude.ai/oauth/authorize?code=true')\n    sys.stdout.write('Paste code here if prompted > ')\n    sys.stdout.flush()\n    line = sys.stdin.readline().strip()\n    if line == 'abc#123':\n        touch('in')\n        out('Login successful')\n        sys.exit(0)\n    err('bad code ' + line)\n    sys.exit(1)\ntime.sleep(60)"
                    ),
                );
                let id = id_of(start("claude_code", cli(bin), FAST));
                if terminal {
                    until(&id, "waiting");
                    super::terminal(&id);
                }
                until_url(&id);
                assert_eq!(code(&id, br#"{"code":"a b"}"#).0, 400);
                assert_eq!(code(&id, br#"{"code":""}"#).0, 400);
                assert_eq!(
                    code(&id, br#"{"code":"abc#123"}"#).0,
                    200,
                    "terminal {terminal}"
                );
                until(&id, "done");
                assert_eq!(code(&id, br#"{"code":"abc#123"}"#).0, 409, "not waiting");
            }
        }

        /// A codex app server that refuses the browser login offers a
        /// device code, then completes; `codex login status` confirms. No
        /// code is taken from a paste.
        #[test]
        fn codex_app_server_device_code_then_done() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(dir.path(), "codex", APP_SERVER_DEVICE);
            let id = id_of(start("codex", cli(bin), FAST));
            let v = until(&id, "waiting");
            assert_eq!(v["url"], "https://auth.openai.com/codex/device");
            assert_eq!(v["code"], "WXYZ-9876");
            assert_eq!(code(&id, br#"{"code":"abcd"}"#).0, 409);
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        const APP_SERVER_DEVICE: &str = r#"if cmd == "login status":
    sys.exit(0 if has("go") else 1)
if args[:1] != ["app-server"]:
    sys.exit(3)
mark_pid()
def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        send({"id": msg["id"], "result": {}})
    elif msg.get("method") == "account/login/start" and msg["params"]["type"] == "chatgpt":
        send({"id": msg["id"], "error": {"code": -32000, "message": "port 1455 busy"}})
    elif msg.get("method") == "account/login/start":
        send({"id": msg["id"], "result": {"type": "chatgptDeviceCode", "loginId": "L1",
              "verificationUrl": "https://auth.openai.com/codex/device", "userCode": "WXYZ-9876"}})
        wait_for("go")
        send({"method": "account/login/completed", "params": {"loginId": "L1", "success": True, "error": None}})
"#;

        /// The browser login's `authUrl`, and a completed notification
        /// saying it failed.
        #[test]
        fn codex_app_server_auth_url_then_failure() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "codex",
                &app_server_auth("https://auth.openai.com/oauth/authorize?x=1"),
            );
            let id = id_of(start("codex", cli(bin), FAST));
            let v = until(&id, "waiting");
            assert_eq!(v["url"], "https://auth.openai.com/oauth/authorize?x=1");
            assert_eq!(until(&id, "failed")["message"], "state mismatch");
        }

        fn app_server_auth(url: &str) -> String {
            format!(
                r#"if args[:1] != ["app-server"]:
    sys.exit(1)
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        out(json.dumps({{"id": msg["id"], "result": {{}}}}))
    elif msg.get("method") == "account/login/start":
        out(json.dumps({{"id": msg["id"], "result": {{"type": "chatgpt", "loginId": "L2", "authUrl": "{url}"}}}}))
        time.sleep(1)
        out(json.dumps({{"method": "account/login/completed", "params": {{"loginId": "L2", "success": False, "error": "state mismatch"}}}}))
"#
            )
        }

        /// An `authUrl` on another host fails at once, never shown.
        #[test]
        fn codex_auth_url_on_a_refused_host_fails_at_once() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "codex",
                &app_server_auth("https://evil.example/oauth"),
            );
            let id = id_of(start("codex", cli(bin), FAST));
            let v = until(&id, "failed");
            assert!(
                v["message"].as_str().unwrap().contains("evil.example"),
                "{v}"
            );
        }

        /// The device prompt `codex login --device-auth` prints, its code
        /// line given.
        fn device_auth_body(code_line: &str) -> String {
            format!(
                r#"if cmd == "login status":
    sys.exit(0 if has("go") else 1)
if cmd == "login --device-auth":
    out("1. Open this link\n   \x1b[94mhttps://auth.openai.com/codex/device\x1b[0m\n\n2. Enter this one-time code \x1b[90m(expires in 15 minutes)\x1b[0m\n   \x1b[94m{code_line}\x1b[0m\n")
    wait_for("go")
    err("Successfully logged in")
    sys.exit(0)
if args[:1] == ["app-server"]:
    APP_SERVER
sys.exit(2)
"#
            )
        }

        /// A codex with no app server falls back to `login --device-auth`
        /// read from stdout.
        #[test]
        fn codex_without_an_app_server_scrapes_device_auth() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let body = device_auth_body("QQQQ-1111").replace(
                "APP_SERVER",
                "err('unknown command app-server')\n    sys.exit(2)",
            );
            let bin = fake(dir.path(), "codex", &body);
            let id = id_of(start("codex", cli(bin), FAST));
            let v = until(&id, "waiting");
            assert_eq!(v["url"], "https://auth.openai.com/codex/device");
            assert_eq!(v["code"], "QQQQ-1111");
            std::fs::write(dir.path().join("go"), "").unwrap();
            until(&id, "done");
        }

        /// An app server that never answers falls back once the wait runs
        /// out, and its tree is killed.
        #[test]
        fn codex_app_server_that_never_answers_falls_back() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let body = device_auth_body("RRRR-2222")
                .replace("APP_SERVER", "mark_pid()\n    time.sleep(60)");
            let bin = fake(dir.path(), "codex", &body);
            let id = id_of(start("codex", cli(bin), FAST));
            assert_eq!(until(&id, "waiting")["code"], "RRRR-2222");
            gone(dir.path());
            cancel(&id);
        }

        /// A code line that does not read as a code fails at once.
        #[test]
        fn codex_unparsable_device_code_fails_at_once() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let body = device_auth_body("see the website!").replace("APP_SERVER", "sys.exit(2)");
            let bin = fake(dir.path(), "codex", &body);
            let started = Instant::now();
            let id = id_of(start("codex", cli(bin), FAST));
            let v = until(&id, "failed");
            assert!(
                v["message"]
                    .as_str()
                    .unwrap()
                    .contains("does not read as one"),
                "{v}"
            );
            // At once means before the sign in's own timeout, the wait it
            // would otherwise end on; a fixed 10 s failed on a loaded
            // machine that took that long to start the fake.
            assert!(started.elapsed() < FAST.timeout, "{:?}", started.elapsed());
        }

        /// A cancel kills the app server's tree.
        #[test]
        fn codex_cancel_kills_the_app_server() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(dir.path(), "codex", APP_SERVER_DEVICE);
            let id = id_of(start("codex", cli(bin), FAST));
            until(&id, "waiting");
            wait_file(dir.path(), "pid");
            assert_eq!(cancel(&id).1["state"], "cancelled");
            gone(dir.path());
        }

        /// A child seen to exit leaves no tree behind, so a cancel racing
        /// the exit kills nothing (no pid that may be reused) and still
        /// reads cancelled.
        #[test]
        fn a_cancel_after_the_child_exited_kills_nothing() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(dir.path(), "claude", "sys.exit(0)");
            let login = Login {
                provider: "claude_code".into(),
                view: Mutex::new(json!({"state": "waiting", "url": "https://claude.ai/x"})),
                cancelled: AtomicBool::new(false),
                tree: Mutex::new(None),
                input: Mutex::new(None),
                terminal: AtomicBool::new(false),
                pty: AtomicBool::new(false),
            };
            let (mut run, _rx) =
                spawn_piped(&login, &cli(bin).unwrap(), &["auth", "login"]).unwrap();
            assert!(hold(&login.tree).is_some());
            let deadline = Instant::now() + POLL_BOUND;
            while exited(&login, &mut run).is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(hold(&login.tree).is_none(), "the exit dropped the tree");
            assert!(hold(&login.input).is_none());
            login.end(None);
            assert_eq!(login.state(), "cancelled");
        }

        /// The server's shutdown ends every running sign in and its tree.
        #[test]
        fn shutdown_ends_every_running_sign_in() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                &format!(
                    "{CLAUDE_STATUS_BODY}mark_pid()\nout('https://claude.ai/oauth/s')\ntime.sleep(60)"
                ),
            );
            let id = id_of(start("claude_code", cli(bin), FAST));
            until(&id, "waiting");
            wait_file(dir.path(), "pid");
            end_all();
            assert_eq!(
                view(&id).1,
                json!({"state": "cancelled", "message": "the server stopped"})
            );
            gone(dir.path());
        }

        /// A pasted token lands in config.toml (renamed into place, 0600
        /// on Unix) and in the live environment at once; a claude logout
        /// takes it out of both and runs the CLI's own logout.
        #[test]
        fn a_token_is_stored_live_and_a_logout_clears_it() {
            let Some(_one) = serial() else { return };
            let home = tempfile::tempdir().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                "if cmd == 'auth logout':\n    out('Successfully logged out')\n    sys.exit(0)\nsys.exit(1)",
            );
            std::fs::write(
                home.path().join("config.toml"),
                format!(
                    "[providers.claude_code]\nbinary = {}\n",
                    toml::Value::String(bin.clone())
                ),
            )
            .unwrap();
            let cfg = Config::load(home.path()).unwrap();
            for bad in [r#"{}"#, r#"{"token": "  "}"#, r#"{"token": "a b"}"#, "nope"] {
                assert_eq!(
                    store_token(home.path(), &cfg, bad.as_bytes()).0,
                    400,
                    "{bad}"
                );
            }
            let (status, body) =
                store_token(home.path(), &cfg, br#"{"token": " sk-ant-oat01-abc "}"#);
            assert_eq!((status, body.clone()), (200, json!({"stored": true})));
            let on_disk = Config::load(home.path()).unwrap();
            assert_eq!(
                on_disk.providers.claude_code.binary.as_deref(),
                Some(bin.as_str())
            );
            assert_eq!(
                on_disk.providers.claude_code.env[TOKEN_VAR],
                "sk-ant-oat01-abc"
            );
            assert!(
                account::env_of(&cfg, "claude_code")
                    .contains(&(TOKEN_VAR.to_string(), "sk-ant-oat01-abc".to_string())),
                "live without a restart"
            );
            assert_eq!(
                cli_for(&cfg, "claude_code").unwrap().env,
                account::env_of(&cfg, "claude_code")
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(home.path().join("config.toml"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600);
            }
            let leftovers: Vec<_> = std::fs::read_dir(home.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty());
            assert_eq!(
                logout(home.path(), &cfg, "claude_code"),
                (200, json!({"provider": "claude_code", "ok": true}))
            );
            assert!(
                !account::env_of(&cfg, "claude_code")
                    .iter()
                    .any(|(k, _)| k == TOKEN_VAR)
            );
            let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
            assert!(!text.contains("sk-ant-oat01-abc"), "{text}");
            assert!(
                Config::load(home.path())
                    .unwrap()
                    .providers
                    .claude_code
                    .binary
                    .is_some()
            );
            assert!(calls(dir.path()).contains("auth logout"));
        }

        /// A claude logout leaves a config.toml with no token untouched
        /// (its comments too), and one that does not parse keeps the live
        /// token as well, so the file and the environment never disagree.
        #[test]
        fn a_logout_writes_config_only_with_a_token_and_keeps_both_in_step() {
            let Some(_one) = serial() else { return };
            let dir = tempfile::tempdir().unwrap();
            let bin = fake(
                dir.path(),
                "claude",
                "if cmd == 'auth logout':\n    sys.exit(0)\nsys.exit(1)",
            );
            let home = tempfile::tempdir().unwrap();
            let text = format!(
                "# the user's own note\n[providers.claude_code]\nbinary = {}\n",
                toml::Value::String(bin.clone())
            );
            std::fs::write(home.path().join("config.toml"), &text).unwrap();
            let cfg = Config::load(home.path()).unwrap();
            assert_eq!(logout(home.path(), &cfg, "claude_code").1["ok"], true);
            assert_eq!(
                std::fs::read_to_string(home.path().join("config.toml")).unwrap(),
                text,
                "no token, no rewrite"
            );
            let live = account::claude_env(&cfg);
            live.write()
                .unwrap()
                .push((TOKEN_VAR.into(), "still-here".into()));
            std::fs::write(home.path().join("config.toml"), "not = [toml").unwrap();
            let (_, body) = logout(home.path(), &cfg, "claude_code");
            assert_eq!(body["ok"], false, "{body}");
            assert!(
                live.read().unwrap().iter().any(|(k, _)| k == TOKEN_VAR),
                "the live token stays while the file could not be read"
            );
            live.write().unwrap().retain(|(k, _)| k != TOKEN_VAR);
        }

        #[test]
        fn a_codex_logout_reads_its_exit() {
            let Some(_one) = serial() else { return };
            let home = tempfile::tempdir().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let ok = fake(
                dir.path(),
                "codex",
                "if args == ['logout']:\n    err('Successfully logged out')\n    sys.exit(0)\nsys.exit(1)",
            );
            let mut cfg = Config::default();
            cfg.providers.codex.binary = Some(ok);
            assert_eq!(
                logout(home.path(), &cfg, "codex"),
                (200, json!({"provider": "codex", "ok": true}))
            );
            let no = fake(dir.path(), "codex2", "err('Not logged in')\nsys.exit(1)");
            cfg.providers.codex.binary = Some(no);
            assert_eq!(
                logout(home.path(), &cfg, "codex"),
                (
                    200,
                    json!({"provider": "codex", "ok": false, "message": "Not logged in"})
                )
            );
        }
    }
}

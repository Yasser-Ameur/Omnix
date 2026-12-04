//! `GET /account`: what each registered provider says about how
//! it is signed in, `{id, kind: plan|api|local, plan?, logged_in}`. A
//! subscription transport is asked through its own CLI (`claude auth
//! status`, `codex login status`); no credential file is ever read, and
//! nothing personal the CLI prints (an email, an org) is passed on. A plan
//! name appears only when the CLI names one.

use std::collections::HashMap;
use std::io::Read;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::Config;

/// The sign in routes, declared here so `main.rs` keeps its module
/// list: `POST /login/{provider}` and the rows after it.
#[path = "login.rs"]
pub mod login;

/// How long a CLI gets to answer before it reads as logged out.
const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a CLI's answer is served as it stands. An
/// older one is still served at once while one fresh ask runs behind it.
const FRESH: Duration = Duration::from_secs(30);

/// The oldest answer served while a fresh ask runs; past it a caller waits
/// for the ask.
const STALE_MAX: Duration = Duration::from_secs(300);

/// A provider id and the CLI binary asked.
type Key = (String, String);

/// The answer cache `GET /account` and `GET /doctor` share. A test keeps
/// one of its own, which no other test's [`invalidate`] moves.
struct Cache {
    /// Each CLI's last answer, keyed by provider id and binary, with when
    /// it was asked.
    answers: Mutex<Option<HashMap<Key, (Value, Instant)>>>,
    /// The ask running now for a key, which every caller that needs an
    /// answer waits on rather than starting its own.
    flights: Mutex<Option<HashMap<Key, Arc<Flight>>>>,
    /// Moved by [`Cache::invalidate`], so an ask that started before it
    /// never puts its answer back, and no caller after it joins that ask.
    generation: AtomicU64,
}

impl Cache {
    const fn new() -> Cache {
        Cache {
            answers: Mutex::new(None),
            flights: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *hold(&self.answers) = None;
    }

    /// Drops `flight` from the map when it is still the one there.
    fn ground(&self, key: &Key, flight: &Arc<Flight>) {
        if let Some(flights) = hold(&self.flights).as_mut()
            && flights.get(key).is_some_and(|f| Arc::ptr_eq(f, flight))
        {
            flights.remove(key);
        }
    }
}

/// The process's one cache.
static CACHE: Cache = Cache::new();

/// One ask in flight: the cache generation it started under, and its
/// answer once it lands.
struct Flight {
    generation: u64,
    answer: Mutex<Option<Value>>,
    landed: Condvar,
}

/// The longest a caller waits on an ask in flight: the CLI's own time and
/// a second more. Past it (the asking thread died) the flight is dropped
/// and the caller answers silent.
const FLIGHT_WAIT: Duration = Duration::from_secs(CLI_TIMEOUT.as_secs() + 1);

/// Forgets every cached answer (`POST /setup/...`, a turn that failed on a
/// login): the next caller asks the CLI again.
pub fn invalidate() {
    CACHE.invalidate();
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `key`'s answer in `cache`: the cached one while younger than `fresh`;
/// one younger than `stale_max` at once, with one fresh `ask` started
/// behind it; otherwise the answer of the one ask in flight for `key`
/// under the current generation, started here when none is, waited on for
/// at most `wait`. An ask that gets no answer (`None`: the CLI would not start or
/// ran out of time) keeps nothing, and its callers get `silent`, the
/// `docs/omnix.md` 4.10's row for a silent CLI; so does a caller whose wait ran out.
fn cached(
    cache: &'static Cache,
    key: Key,
    fresh: Duration,
    stale_max: Duration,
    wait: Duration,
    silent: Value,
    ask: impl FnOnce() -> Option<Value> + Send + 'static,
) -> Value {
    let found = hold(&cache.answers)
        .as_ref()
        .and_then(|all| all.get(&key).cloned());
    if let Some((value, at)) = &found
        && at.elapsed() < fresh
    {
        return value.clone();
    }
    let generation = cache.generation.load(Ordering::SeqCst);
    let (flight, lead) = {
        let mut flights = hold(&cache.flights);
        let flights = flights.get_or_insert_with(HashMap::new);
        match flights.get(&key) {
            Some(flight) if flight.generation == generation => (flight.clone(), false),
            // None yet, or one an invalidate made stale: a new ask.
            _ => {
                let flight = Arc::new(Flight {
                    generation,
                    answer: Mutex::new(None),
                    landed: Condvar::new(),
                });
                flights.insert(key.clone(), flight.clone());
                (flight, true)
            }
        }
    };
    let run = {
        let (flight, key, silent) = (flight.clone(), key.clone(), silent.clone());
        move || {
            let answer = ask();
            if let Some(value) = &answer
                && cache.generation.load(Ordering::SeqCst) == generation
            {
                hold(&cache.answers)
                    .get_or_insert_with(HashMap::new)
                    .insert(key.clone(), (value.clone(), Instant::now()));
            }
            cache.ground(&key, &flight);
            *hold(&flight.answer) = Some(answer.unwrap_or(silent));
            flight.landed.notify_all();
        }
    };
    match found {
        Some((value, at)) if at.elapsed() < stale_max => {
            if lead {
                std::thread::spawn(run);
            }
            value
        }
        _ => {
            if lead {
                run();
            }
            let deadline = Instant::now() + wait;
            let mut answer = hold(&flight.answer);
            while answer.is_none() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    drop(answer);
                    cache.ground(&key, &flight);
                    return silent;
                }
                answer = flight
                    .landed
                    .wait_timeout(answer, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            answer.clone().unwrap_or(silent)
        }
    }
}

/// One entry per id in `registered`, asked side by side.
pub fn providers(cfg: &Config, registered: &[String]) -> Vec<Value> {
    std::thread::scope(|scope| {
        let asks: Vec<_> = registered
            .iter()
            .map(|id| scope.spawn(move || entry(cfg, id)))
            .collect();
        asks.into_iter()
            .zip(registered)
            .map(|(ask, id)| {
                ask.join().unwrap_or_else(
                    |_| json!({"id": id, "kind": default_kind(id), "logged_in": false}),
                )
            })
            .collect()
    })
}

fn entry(cfg: &Config, id: &str) -> Value {
    let env = env_of(cfg, id);
    let binary = match id {
        "claude_code" => cfg.providers.claude_code.binary.clone(),
        "codex" => cfg.providers.codex.binary.clone(),
        // `anthropic` and `openai` register only once their key resolves
        // (`registry::build`).
        _ => return json!({"id": id, "kind": default_kind(id), "logged_in": true}),
    };
    // Keyed on the environment too (by a hash, never the token itself):
    // a stored or cleared token is a new answer, not a cached one.
    let key = (
        id.to_string(),
        format!(
            "{}#{:x}",
            binary.clone().unwrap_or_default(),
            env_hash(&env)
        ),
    );
    let silent = if id == "codex" {
        codex(id, "")
    } else {
        claude(id, "")
    };
    let id = id.to_string();
    cached(
        &CACHE,
        key,
        FRESH,
        STALE_MAX,
        FLIGHT_WAIT,
        silent,
        move || probe(&id, binary.as_deref(), &env),
    )
}

/// The variables `id`'s CLI runs with on top of the inherited ones: the
/// live claude environment for `claude` ([`claude_env`]),
/// so a pasted `CLAUDE_CODE_OAUTH_TOKEN` reads as signed in;
/// `[providers.codex.env]` for `codex`, where `CODEX_HOME` may name a second
/// account's home, so its status, sign in and sign out all read that home.
/// Its secret-named values are remembered for masking, as
/// `registry::install_masking` does for the codex provider's child.
pub(crate) fn env_of(cfg: &Config, id: &str) -> Vec<(String, String)> {
    match id {
        "claude_code" => claude_env(cfg)
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        "codex" => {
            let env = &cfg.providers.codex.env;
            for (_, value) in env
                .iter()
                .filter(|(name, _)| omnix::process::is_secret_name(name))
            {
                crate::registry::remember_secret(value);
            }
            env.clone().into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// The one live claude environment this process keeps:
/// seeded once from `[providers.claude_code.env]`, shared with the
/// `claude_code` provider (`registry::build`), the status probe and every
/// sign in, and changed in place by `POST /login/claude_code/token` and a
/// claude logout, so a token applies to the next spawn without a restart.
pub(crate) fn claude_env(cfg: &Config) -> omnix::providers::claude_code::SharedEnv {
    static LIVE: OnceLock<omnix::providers::claude_code::SharedEnv> = OnceLock::new();
    LIVE.get_or_init(|| {
        Arc::new(RwLock::new(
            cfg.providers.claude_code.env.clone().into_iter().collect(),
        ))
    })
    .clone()
}

/// Test only: the lane every test that changes the live claude
/// environment holds (the login fakes' `serial()`, the registry's masking
/// test that reseeds it), so one never reseeds it under another's feet.
#[cfg(test)]
pub(crate) static CLAUDE_ENV_LANE: Mutex<()> = Mutex::new(());

/// The one lock under which `config.toml` is written for the claude
/// environment (a token stored, a logout's rewrite) and read back to
/// reseed it, so neither loses the other's update.
pub(crate) fn config_lock() -> std::sync::MutexGuard<'static, ()> {
    static CONFIG: Mutex<()> = Mutex::new(());
    hold(&CONFIG)
}

/// Seeds the live claude environment again from `cfg`'s
/// `[providers.claude_code.env]`: the routes that read
/// `config.toml` from disk call it, so a hand edit applies without a
/// restart, as a stored or cleared token does.
pub(crate) fn reseed_claude_env(cfg: &Config) {
    let fresh: Vec<(String, String)> = cfg.providers.claude_code.env.clone().into_iter().collect();
    *claude_env(cfg)
        .write()
        .unwrap_or_else(PoisonError::into_inner) = fresh;
}

/// A hash of `env` for the cache key.
fn env_hash(env: &[(String, String)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    env.hash(&mut h);
    h.finish()
}

/// What `id`'s CLI at `binary` says now: `claude auth status` or `codex
/// login status`, asked every time; `None` when a CLI was set up but gave
/// no answer (it would not start, or ran out of time), which is not kept.
fn probe(id: &str, binary: Option<&str>, env: &[(String, String)]) -> Option<Value> {
    let Some(binary) = binary else {
        return Some(if id == "codex" {
            codex(id, "")
        } else {
            claude(id, "")
        });
    };
    if id == "codex" {
        let (_, said) = run(binary, &["login", "status"], env, CLI_TIMEOUT)?;
        Some(codex(id, &said))
    } else {
        let (_, said) = run(binary, &["auth", "status"], env, CLI_TIMEOUT)?;
        Some(claude(id, &said))
    }
}

/// `omnix doctor`'s login row for a subscription transport, from the same probe
/// `GET /account` reads: `claude auth status` or `codex login status`.
pub fn login_row(cfg: &Config, id: &str) -> String {
    let cli = if id == "codex" { "codex" } else { "claude" };
    login_line(cli, logged_in(cfg, id))
}

/// Whether a subscription transport's CLI says it is signed in, the probe
/// `GET /doctor` reads.
pub fn logged_in(cfg: &Config, id: &str) -> bool {
    entry(cfg, id)["logged_in"] == true
}

fn login_line(cli: &str, logged_in: bool) -> String {
    if logged_in {
        format!("{cli}: logged in")
    } else {
        format!("{cli}: not logged in (run {cli} login in a terminal)")
    }
}

/// The kind an id reads as before its CLI says otherwise: a subscription
/// transport is a plan, `local` is local, any other provider an API key.
fn default_kind(id: &str) -> &'static str {
    match id {
        "claude_code" | "codex" => "plan",
        "local" => "local",
        _ => "api",
    }
}

/// `claude auth status`'s JSON: `loggedIn`, `authMethod` (`claude.ai` for a
/// plan) and `subscriptionType` (`max`, `pro`, ...). Anything unreadable is
/// logged out.
fn claude(id: &str, said: &str) -> Value {
    let status: Value = serde_json::from_str(said.trim()).unwrap_or(Value::Null);
    let logged_in = status["loggedIn"] == true;
    let api = status["authMethod"]
        .as_str()
        .is_some_and(|m| m.to_ascii_lowercase().contains("api"));
    let mut out =
        json!({"id": id, "kind": if api { "api" } else { "plan" }, "logged_in": logged_in});
    if logged_in
        && !api
        && let Some(plan) = status["subscriptionType"]
            .as_str()
            .filter(|p| !p.is_empty())
    {
        out["plan"] = json!(plan);
    }
    out
}

/// `codex login status` says `Logged in using ChatGPT` or `Logged in using
/// an API key - <masked key>`, or that it is not logged in, and names no
/// plan.
fn codex(id: &str, said: &str) -> Value {
    let logged_in = said.contains("Logged in");
    let api = logged_in && said.contains("API key");
    json!({"id": id, "kind": if api { "api" } else { "plan" }, "logged_in": logged_in})
}

/// The CLI's stdout then stderr, or `None` when it would not start, outran
/// `timeout`, or exited while a process it spawned still held its pipes
/// past `timeout`. Either way its whole tree is killed (`process::own_group`
/// and `kill_tree`), so a shim's grandchild never outlives the ask and
/// leaves the reader threads waiting on its pipes.
#[cfg(test)]
fn ask(binary: &str, args: &[&str], timeout: Duration) -> Option<String> {
    run(binary, args, &[], timeout).map(|(_, said)| said)
}

/// [`ask`] with `env` added to the CLI's environment, answering whether it
/// exited 0 as well (sign in reads `claude auth status`'s and `codex
/// login status`'s exit code, never their text, to say a sign in is done).
pub(crate) fn run(
    binary: &str,
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> Option<(bool, String)> {
    let mut cmd = omnix::process::command(binary);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    omnix::process::own_group(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    // Read on their own threads, so a chatty CLI never blocks on a full
    // pipe while this waits on it, and handed over by channel, so a pipe a
    // grandchild keeps open never holds this past the deadline.
    let reader = |mut pipe: Box<dyn Read + Send>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = pipe.read_to_string(&mut s);
            let _ = tx.send(s);
        });
        rx
    };
    let out = reader(Box::new(child.stdout.take()?));
    let err = reader(Box::new(child.stderr.take()?));
    let deadline = Instant::now() + timeout;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                omnix::process::kill_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let left = || deadline.saturating_duration_since(Instant::now());
    let said = out.recv_timeout(left()).ok().and_then(|mut said| {
        said.push('\n');
        said.push_str(&err.recv_timeout(left()).ok()?);
        Some(said)
    });
    if said.is_none() {
        // The CLI has exited but its group lives on in whatever holds the
        // pipes. The id stays reserved while that group has a member on
        // Unix, and while `child` keeps its handle open on Windows.
        omnix::process::kill_tree(child.id());
    }
    said.map(|said| (ok, said))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache of the test's own: an `invalidate` anywhere else in this
    /// binary (a logout, a setup route, a turn's login failure) moves the
    /// generation of the process's cache, never this one's.
    fn own() -> &'static Cache {
        Box::leak(Box::new(Cache::new()))
    }

    /// An answer is asked once and served from the cache
    /// while fresh; a stale one under the bound is served at once while one
    /// fresh ask runs behind it; `invalidate` makes the next caller ask.
    #[test]
    fn an_answer_is_cached_refreshed_behind_and_invalidated() {
        let cache = own();
        use std::sync::atomic::AtomicUsize;
        let asks = Arc::new(AtomicUsize::new(0));
        let key = || ("cache-test".to_string(), "bin".to_string());
        // The refresh behind (the second ask) waits on `gate`,
        // so a stale read returning while it is shut proves it never waited
        // on the refresh, with no clock in the proof; a timed bound of 1 s
        // failed under a loaded CI machine.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        let ask = |n: &Arc<AtomicUsize>| {
            let (n, gate) = (n.clone(), gate.clone());
            move || {
                let nth = n.fetch_add(1, Ordering::SeqCst) + 1;
                if nth == 2 {
                    let _ = hold(&gate).recv();
                }
                Some(json!(nth))
            }
        };
        let get = |fresh| {
            cached(
                cache,
                key(),
                fresh,
                STALE_MAX,
                FLIGHT_WAIT,
                json!("silent"),
                ask(&asks),
            )
        };
        assert_eq!(get(FRESH), json!(1));
        assert_eq!(get(FRESH), json!(1), "served fresh");
        assert_eq!(asks.load(Ordering::SeqCst), 1);
        // On a thread of its own, so a read that waited on the shut gate
        // fails the bounded receive rather than hanging the test.
        let (said, stale) = std::sync::mpsc::channel();
        let behind = ask(&asks);
        std::thread::spawn(move || {
            let _ = said.send(cached(
                cache,
                key(),
                Duration::ZERO,
                STALE_MAX,
                FLIGHT_WAIT,
                json!("silent"),
                behind,
            ));
        });
        assert_eq!(
            stale.recv_timeout(Duration::from_secs(30)).ok(),
            Some(json!(1)),
            "stale, at once, while the refresh behind is held"
        );
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while get(FRESH) != json!(2) {
            assert!(Instant::now() < deadline, "the refresh behind landed");
            std::thread::sleep(Duration::from_millis(10));
        }
        cache.invalidate();
        assert_eq!(get(FRESH), json!(3), "asked again");
    }

    /// An ask that began before an invalidate is never joined after it: a
    /// caller after the invalidate starts its own ask and gets its answer.
    #[test]
    fn a_caller_after_an_invalidate_never_joins_an_older_ask() {
        let cache = own();
        let key = || ("generation-test".to_string(), "bin".to_string());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let old = std::thread::spawn(move || {
            cached(
                cache,
                key(),
                FRESH,
                STALE_MAX,
                FLIGHT_WAIT,
                json!("silent"),
                move || {
                    let _ = gate.recv();
                    Some(json!("before"))
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hold(&cache.flights)
            .as_ref()
            .is_some_and(|f| f.contains_key(&key()))
        {
            assert!(Instant::now() < deadline, "the first ask is in flight");
            std::thread::sleep(Duration::from_millis(5));
        }
        cache.invalidate();
        let fresh = cached(
            cache,
            key(),
            FRESH,
            STALE_MAX,
            FLIGHT_WAIT,
            json!("silent"),
            || Some(json!("after")),
        );
        assert_eq!(fresh, json!("after"), "a new ask, not the old one");
        release.send(()).unwrap();
        assert_eq!(old.join().unwrap(), json!("before"));
        let kept = cached(
            cache,
            key(),
            FRESH,
            STALE_MAX,
            FLIGHT_WAIT,
            json!("silent"),
            || Some(json!("asked again")),
        );
        assert_eq!(kept, json!("after"), "the old ask kept nothing");
    }

    /// A flight whose asking thread died never lands: a caller waits at
    /// most its bound, answers silent, and drops the flight, so the next
    /// caller asks.
    #[test]
    fn a_flight_that_never_lands_is_dropped_after_the_wait() {
        let cache = own();
        let key = || ("dead-leader-test".to_string(), "bin".to_string());
        let dead = Arc::new(Flight {
            generation: cache.generation.load(Ordering::SeqCst),
            answer: Mutex::new(None),
            landed: Condvar::new(),
        });
        hold(&cache.flights)
            .get_or_insert_with(HashMap::new)
            .insert(key(), dead);
        let start = Instant::now();
        let got = cached(
            cache,
            key(),
            FRESH,
            STALE_MAX,
            Duration::from_millis(200),
            json!("silent"),
            || Some(json!("never asked")),
        );
        assert_eq!(got, json!("silent"));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(
            !hold(&cache.flights)
                .as_ref()
                .is_some_and(|f| f.contains_key(&key()))
        );
        let next = cached(
            cache,
            key(),
            FRESH,
            STALE_MAX,
            FLIGHT_WAIT,
            json!("silent"),
            || Some(json!("asked")),
        );
        assert_eq!(next, json!("asked"));
    }

    /// An answer older than the stale bound is never served: the caller
    /// waits for the fresh ask.
    #[test]
    fn an_answer_past_the_stale_bound_waits_for_the_ask() {
        let cache = own();
        let key = || ("bound-test".to_string(), "bin".to_string());
        let get = |n: u64| {
            cached(
                cache,
                key(),
                Duration::ZERO,
                Duration::ZERO,
                FLIGHT_WAIT,
                json!("silent"),
                move || Some(json!(n)),
            )
        };
        assert_eq!(get(1), json!(1));
        assert_eq!(get(2), json!(2), "the old answer was past the bound");
    }

    /// Two callers with nothing cached share one ask, and an ask with no
    /// answer keeps nothing: both get the silent row, the next asks again.
    #[test]
    fn cold_callers_share_one_ask_and_a_silent_cli_is_not_kept() {
        let cache = own();
        use std::sync::atomic::AtomicUsize;
        let asks = Arc::new(AtomicUsize::new(0));
        let key = || ("cold-test".to_string(), "bin".to_string());
        let slow_silence = |n: &Arc<AtomicUsize>| {
            let n = n.clone();
            move || {
                n.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                None
            }
        };
        let start = Arc::new(std::sync::Barrier::new(2));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (ask, start) = (slow_silence(&asks), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    cached(
                        cache,
                        key(),
                        FRESH,
                        STALE_MAX,
                        FLIGHT_WAIT,
                        json!("silent"),
                        ask,
                    )
                })
            })
            .collect();
        for caller in callers {
            assert_eq!(caller.join().unwrap(), json!("silent"));
        }
        assert_eq!(asks.load(Ordering::SeqCst), 1, "one ask for both");
        let again = cached(
            cache,
            key(),
            FRESH,
            STALE_MAX,
            FLIGHT_WAIT,
            json!("silent"),
            || Some(json!("in")),
        );
        assert_eq!(again, json!("in"), "the silence was not kept");
    }

    #[test]
    fn claude_status_reads_the_plan_and_drops_personal_fields() {
        let v = claude(
            "claude_code",
            r#"{"loggedIn":true,"authMethod":"claude.ai","email":"a@b.c","orgName":"O","subscriptionType":"max"}"#,
        );
        assert_eq!(
            v,
            json!({"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": true})
        );
    }

    #[test]
    fn claude_status_logged_out_unreadable_or_api_has_no_plan() {
        for said in [
            r#"{"loggedIn":false,"subscriptionType":"max"}"#,
            "garbage",
            "",
        ] {
            let v = claude("claude_code", said);
            assert_eq!(
                v,
                json!({"id": "claude_code", "kind": "plan", "logged_in": false}),
                "{said}"
            );
        }
        let v = claude(
            "claude_code",
            r#"{"loggedIn":true,"authMethod":"api_key","subscriptionType":"max"}"#,
        );
        assert_eq!(
            v,
            json!({"id": "claude_code", "kind": "api", "logged_in": true})
        );
    }

    #[test]
    fn codex_status_reads_chatgpt_as_plan_and_a_key_as_api() {
        assert_eq!(
            codex("codex", "\nLogged in using ChatGPT\n")["kind"],
            "plan"
        );
        let api = codex("codex", "Logged in using an API key - sk-***AB");
        assert_eq!(
            api,
            json!({"id": "codex", "kind": "api", "logged_in": true})
        );
        assert_eq!(codex("codex", "Not logged in")["logged_in"], false);
    }

    #[test]
    fn the_doctor_login_row_says_logged_in_or_the_fix() {
        assert_eq!(login_line("claude", true), "claude: logged in");
        assert_eq!(
            login_line("codex", false),
            "codex: not logged in (run codex login in a terminal)"
        );
    }

    /// The row reads the CLI's own status: a logged out `claude auth
    /// status` (exit 1, `loggedIn: false`) says so.
    #[cfg(unix)]
    #[test]
    fn the_doctor_says_claude_is_not_logged_in_when_its_status_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho '{\"loggedIn\": false, \"authMethod\": \"none\"}'\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = Config::default();
        cfg.providers.claude_code.binary = Some(bin.display().to_string());
        assert_eq!(
            login_row(&cfg, "claude_code"),
            "claude: not logged in (run claude login in a terminal)"
        );
    }

    /// `codex login status` runs with
    /// `[providers.codex.env]`, so a `CODEX_HOME` naming a second account's
    /// home reads that home's status, and the cached answer is keyed on the
    /// environment (the same binary with no env is its own answer). The fake
    /// CLI is named by its absolute path, never found through PATH.
    #[test]
    fn the_codex_login_status_is_asked_with_the_codex_env_table() {
        let dir = tempfile::tempdir().unwrap();
        let bin = if cfg!(windows) {
            let bin = dir.path().join("fake_codex.bat");
            std::fs::write(
                &bin,
                "@echo off\r\nif \"%CODEX_HOME%\"==\"second\" (echo Logged in using ChatGPT) else (echo Not logged in)\r\n",
            )
            .unwrap();
            bin
        } else {
            let bin = dir.path().join("fake_codex.sh");
            std::fs::write(
                &bin,
                "#!/bin/sh\nif [ \"$CODEX_HOME\" = second ]; then echo Logged in using ChatGPT; else echo Not logged in; fi\n",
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
        assert_eq!(entry(&cfg, "codex")["logged_in"], false);
        cfg.providers
            .codex
            .env
            .insert("CODEX_HOME".into(), "second".into());
        assert_eq!(entry(&cfg, "codex")["logged_in"], true);
    }

    #[test]
    fn a_binary_that_does_not_start_is_no_answer() {
        assert!(ask("omnix-no-such-binary-s4", &["auth", "status"], CLI_TIMEOUT).is_none());
    }

    /// A CLI that exits while a process it spawned keeps its stdout open is
    /// no answer once the deadline passes, rather than a wait on that
    /// process.
    #[cfg(unix)]
    #[test]
    fn a_pipe_held_past_the_deadline_is_no_answer() {
        let started = Instant::now();
        let said = ask(
            "sh",
            &["-c", "sleep 5 & echo hi"],
            Duration::from_millis(500),
        );
        assert!(said.is_none(), "{said:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// Both deadline paths kill the whole tree: the sleeper a CLI forked is
    /// gone once `ask` returns, whether the CLI itself outran the deadline
    /// or exited leaving the sleeper on its pipes.
    #[cfg(unix)]
    #[test]
    fn a_deadline_kills_what_the_cli_started() {
        let dir = tempfile::tempdir().unwrap();
        for (i, script) in [
            "sleep 30 & echo $! > {pid}; wait",
            "sleep 30 & echo $! > {pid}; echo hi",
        ]
        .iter()
        .enumerate()
        {
            let pid_file = dir.path().join(format!("pid{i}"));
            let script = script.replace("{pid}", &pid_file.display().to_string());
            assert!(ask("sh", &["-c", &script], Duration::from_millis(500)).is_none());
            let pid = std::fs::read_to_string(&pid_file).unwrap();
            let alive = || {
                omnix::process::command("kill")
                    .args(["-0", pid.trim()])
                    .status()
                    .is_ok_and(|s| s.success())
            };
            let gone_by = Instant::now() + Duration::from_secs(120);
            while alive() && Instant::now() < gone_by {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!alive(), "{script}");
        }
    }

    #[test]
    fn a_panicked_lookup_keeps_each_ids_kind() {
        assert_eq!(default_kind("claude_code"), "plan");
        assert_eq!(default_kind("local"), "local");
        assert_eq!(default_kind("anthropic"), "api");
    }
}

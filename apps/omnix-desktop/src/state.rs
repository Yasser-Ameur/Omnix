//! The one piece of shared state every command and the event thread reach
//! through: the connection to `omnix serve` once `ensure_server` has run,
//! the mascot's current state, and whether the main window has focus (the
//! notification decision in `notify.rs`).

use std::collections::HashMap;
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnix::mascot::PetState;
use serde_json::Value;

use crate::browser::BrowserState;
use crate::client::Client;

pub struct AppState {
    /// `None` until `ensure_server` succeeds; every command that needs the
    /// server reads this and returns a clear error instead of panicking when
    /// it is still starting up.
    pub client: Mutex<Option<Client>>,
    /// Why `ensure_server` failed, when it did, so the window can say so
    /// instead of showing an empty list forever (a blocked or missing
    /// sidecar would otherwise reach the user only as one line on stderr).
    pub server_error: Mutex<Option<String>>,
    /// The home `ensure_server` ran against, for a retry from the window.
    pub home: std::path::PathBuf,
    pub mascot: Arc<Mutex<PetState>>,
    pub window_focused: Arc<AtomicBool>,
    /// The browser pane's own tabs (`browser.rs`).
    pub browser: BrowserState,
    /// One spawned process tree per `.claude/launch.json` entry name
    /// (`commands::launch_start`), so `launch_stop`, a later `launch_start`
    /// for the same name and quitting kill the whole tree (a `.cmd` shim's
    /// node included), not just its first process.
    pub launches: Mutex<HashMap<String, (Child, omnix::process::Tree)>>,
    /// The `omnix serve` process this app itself spawned, `None` when it
    /// instead reused a server that was already running
    /// (`client::ensure_server`'s own `Option<Child>`). On exit only this
    /// process is killed and only its own serve.json removed, never a
    /// server the app found running on arrival.
    pub spawned_server: Mutex<Option<crate::client::Spawned>>,
    /// Each session's event follower (`events.rs`), one at a time.
    pub followers: crate::events::Followers,
    /// The desktop's own settings file (`desk.rs`), read once at start and
    /// written by the Settings page.
    pub desktop: Arc<Mutex<crate::desk::DesktopSettings>>,
    /// Whether the `GET /events` follower runs: a reloaded page asks again,
    /// and a second follower would notify twice.
    pub firehose: AtomicBool,
    /// The key and quit nonce that fence the app's own commands from a
    /// plugin bundle (`desk::Gate`).
    pub gate: crate::desk::Gate,
    /// The last good `GET /account` answer (`commands::account`).
    pub account: Mutex<AccountCache>,
    /// Held by `desk::apply_settings` from its read of [`AppState::desktop`]
    /// to its write back, across its awaits, so two saves never interleave.
    pub settings_turn: tokio::sync::Mutex<()>,
    /// Set once a quit begins, so the server's supervisor never restarts
    /// the server the quit is stopping.
    pub quitting: AtomicBool,
    /// Link payloads a launch delivered before the page booted
    /// (`lifecycle::deliver`), sent once it has (`page_ready`).
    pub links: Mutex<crate::lifecycle::LinkQueue>,
    /// The window place saver's queue and thread (`lifecycle::keep_window_place`),
    /// taken by quit to flush the last place.
    pub window_saver: Mutex<
        Option<(
            std::sync::mpsc::Sender<crate::lifecycle::WindowState>,
            std::thread::JoinHandle<()>,
        )>,
    >,
}

/// How long a good `GET /account` answer is returned without asking again.
pub const ACCOUNT_EVERY: Duration = Duration::from_secs(5);

/// One `GET /account` in flight, shared by every asker that arrives while
/// it runs.
type AccountFetch = Arc<tokio::sync::OnceCell<Result<Value, String>>>;

/// `GET /account` takes about 0.7 s (the server asks each subscription
/// CLI) and the page asks on every window focus, so a good answer is kept
/// for [`ACCOUNT_EVERY`]. Past that an ask waits for a fresh answer and
/// gets it, an error included, as an uncached call would. Asks that arrive
/// while one is in flight share it, and the generation keeps an older
/// answer from landing after a newer start or a [`AccountCache::clear`].
#[derive(Default)]
pub struct AccountCache {
    value: Option<(Value, Instant)>,
    inflight: Option<AccountFetch>,
    generation: u64,
}

impl AccountCache {
    /// The last good answer while it is younger than [`ACCOUNT_EVERY`].
    pub fn fresh(&self, now: Instant) -> Option<Value> {
        self.value
            .as_ref()
            .filter(|(_, at)| now.duration_since(*at) < ACCOUNT_EVERY)
            .map(|(value, _)| value.clone())
    }

    /// The fetch in flight, or a new one under a new generation.
    fn join_or_start(&mut self) -> (AccountFetch, u64) {
        if let Some(fetch) = &self.inflight {
            return (fetch.clone(), self.generation);
        }
        self.generation += 1;
        let fetch = AccountFetch::default();
        self.inflight = Some(fetch.clone());
        (fetch, self.generation)
    }

    /// Records the result of generation `generation`'s fetch, once: a good
    /// answer is kept, an error forgets the last one; a result from an
    /// older generation, or one already recorded, changes nothing.
    fn finish(&mut self, generation: u64, result: &Result<Value, String>, now: Instant) {
        if generation != self.generation || self.inflight.take().is_none() {
            return;
        }
        self.value = result.as_ref().ok().map(|value| (value.clone(), now));
    }

    /// Forgets the answer and any fetch in flight: a 401, a server retry.
    pub fn clear(&mut self) {
        self.generation += 1;
        self.value = None;
        self.inflight = None;
    }
}

/// `GET /account` through `cache`: the kept answer while fresh, else the
/// fetch in flight, else `fetch` started now.
pub async fn ask_account<F, Fut>(cache: &Mutex<AccountCache>, fetch: F) -> Result<Value, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let (shared, generation) = {
        let mut cache = cache.lock().unwrap();
        if let Some(value) = cache.fresh(Instant::now()) {
            return Ok(value);
        }
        cache.join_or_start()
    };
    let result = shared.get_or_init(fetch).await.clone();
    cache
        .lock()
        .unwrap()
        .finish(generation, &result, Instant::now());
    result
}

impl AppState {
    /// Kills every launched dev server's tree (`launches`), on quit. On
    /// Windows each tree's Job Object would also end it when the app exits.
    pub fn stop_launches(&self) {
        for (_, (mut child, tree)) in self.launches.lock().unwrap().drain() {
            tree.kill();
            let _ = child.wait();
        }
    }

    pub fn new(home: std::path::PathBuf) -> AppState {
        AppState {
            client: Mutex::new(None),
            server_error: Mutex::new(None),
            home: home.clone(),
            mascot: Arc::new(Mutex::new(PetState::Idle)),
            window_focused: Arc::new(AtomicBool::new(true)),
            browser: BrowserState::default(),
            launches: Mutex::new(HashMap::new()),
            spawned_server: Mutex::new(None),
            followers: Default::default(),
            desktop: Arc::new(Mutex::new(crate::desk::DesktopSettings::load(&home))),
            firehose: AtomicBool::new(false),
            gate: Default::default(),
            account: Default::default(),
            settings_turn: Default::default(),
            quitting: AtomicBool::new(false),
            links: Default::default(),
            window_saver: Mutex::new(None),
        }
    }

    pub fn client(&self) -> Result<Client, String> {
        if let Some(client) = self.client.lock().unwrap().clone() {
            return Ok(client);
        }
        // The reason, once known, travels with every command's error so a
        // caller that never asks `server_status` still learns it.
        match self.server_error.lock().unwrap().clone() {
            Some(err) => Err(format!("omnix serve did not start: {err}")),
            None => Err("omnix serve is not ready yet".to_string()),
        }
    }

    /// Turns a client-call error into the string the UI shows, and, when
    /// the server rejected the token outright rather than just being slow
    /// or unreachable, clears the connected client and records the reason
    /// so `server_status` surfaces it in the banner (a 401 on any
    /// later command reaches the banner path rather than looping
    /// silently) instead of every following command failing the same way
    /// forever with no explanation shown.
    pub fn call_err(&self, err: impl std::fmt::Display) -> String {
        let msg = err.to_string();
        // Every client error names its code as `status <code>`; a bare
        // "401" could be part of a run id a body echoes.
        if msg.contains("status 401") {
            *self.client.lock().unwrap() = None;
            *self.server_error.lock().unwrap() = Some(msg.clone());
            self.account.lock().unwrap().clear();
        }
        msg
    }

    /// Before `retry_server` starts the server again: no reason recorded,
    /// and no account answer from the server that went away.
    pub fn forget_server(&self) {
        *self.server_error.lock().unwrap() = None;
        self.account.lock().unwrap().clear();
    }
}

impl Default for AppState {
    fn default() -> AppState {
        AppState::new(std::env::temp_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_401_status_disconnects_not_an_id_that_contains_401() {
        let state = AppState::new(std::env::temp_dir());
        state.call_err(
            "server returned status 500 Internal Server Error: {\"error\":\"could not remove 1a401b\"}",
        );
        assert!(state.server_error.lock().unwrap().is_none());
        state.call_err("server returned status 401 Unauthorized: ");
        assert!(state.server_error.lock().unwrap().is_some());
    }

    fn plan(name: &str) -> Value {
        serde_json::json!({ "plan": name })
    }

    #[test]
    fn a_good_answer_is_kept_five_seconds_and_no_longer() {
        let mut cache = AccountCache::default();
        let t0 = Instant::now();
        assert_eq!(cache.fresh(t0), None, "nothing before the first answer");
        let (_, generation) = cache.join_or_start();
        cache.finish(generation, &Ok(plan("max")), t0);
        assert_eq!(cache.fresh(t0 + Duration::from_secs(4)), Some(plan("max")));
        assert_eq!(cache.fresh(t0 + ACCOUNT_EVERY), None);
    }

    #[tokio::test]
    async fn a_stale_ask_waits_for_the_fresh_answer_and_an_error_comes_back_and_forgets() {
        let cache = Mutex::new(AccountCache::default());
        let first = ask_account(&cache, || async { Ok(plan("max")) }).await;
        assert_eq!(first, Ok(plan("max")));
        let kept = ask_account(&cache, || async { Ok(plan("api")) }).await;
        assert_eq!(kept, Ok(plan("max")), "within five seconds: no fetch");
        cache.lock().unwrap().value.as_mut().unwrap().1 -= ACCOUNT_EVERY;
        let fresh = ask_account(&cache, || async { Ok(plan("api")) }).await;
        assert_eq!(fresh, Ok(plan("api")), "a login shows on the next ask");
        cache.lock().unwrap().value.as_mut().unwrap().1 -= ACCOUNT_EVERY;
        let failed = ask_account(&cache, || async { Err("probe failed".to_string()) }).await;
        assert_eq!(failed, Err("probe failed".to_string()));
        assert!(cache.lock().unwrap().value.is_none(), "an error forgets");
    }

    #[tokio::test]
    async fn asks_that_arrive_together_share_one_fetch() {
        let cache = Mutex::new(AccountCache::default());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let gate = tokio::sync::Notify::new();
        let fetch = || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            gate.notified().await;
            Ok(plan("max"))
        };
        let (a, b, ()) = tokio::join!(
            ask_account(&cache, fetch),
            ask_account(&cache, fetch),
            async {
                tokio::task::yield_now().await;
                gate.notify_one();
            }
        );
        assert_eq!((a, b), (Ok(plan("max")), Ok(plan("max"))));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_answer_from_before_a_clear_never_lands() {
        let cache = Mutex::new(AccountCache::default());
        let gate = tokio::sync::Notify::new();
        let (old, ()) = tokio::join!(
            ask_account(&cache, || async {
                gate.notified().await;
                Ok(plan("old"))
            }),
            async {
                tokio::task::yield_now().await;
                cache.lock().unwrap().clear();
                gate.notify_one();
            }
        );
        assert_eq!(old, Ok(plan("old")), "the asker still gets its answer");
        assert!(cache.lock().unwrap().value.is_none(), "but it is not kept");
    }

    #[test]
    fn a_401_and_a_server_retry_forget_the_account() {
        let state = AppState::new(std::env::temp_dir());
        let keep = |state: &AppState| {
            let mut cache = state.account.lock().unwrap();
            let (_, generation) = cache.join_or_start();
            cache.finish(generation, &Ok(plan("max")), Instant::now());
        };
        keep(&state);
        state.call_err("server returned status 500 Internal Server Error: ");
        assert!(state.account.lock().unwrap().value.is_some());
        state.call_err("server returned status 401 Unauthorized: ");
        assert!(state.account.lock().unwrap().value.is_none());
        keep(&state);
        state.forget_server();
        assert!(state.account.lock().unwrap().value.is_none());
    }
}

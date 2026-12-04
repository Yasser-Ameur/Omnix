//! The desktop's own settings file and the Settings page's commands:
//! `<home>/desktop.json` holds the notification toggles,
//! the push to talk shortcut and the updater's endpoint and public key;
//! `settings_request` carries the server routes the page reads
//! (`GET /doctor` and the rest, `docs/omnix.md` 4.10), and
//! the session routes the sidebar and header call (search, flags, read
//! state, the wait, usage), and nothing else.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

use crate::state::AppState;

pub const FILE: &str = "desktop.json";

/// The push to talk shortcut before the user picks another.
pub const DEFAULT_SHORTCUT: &str = "Ctrl+Shift+Space";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    pub notifications: Notifications,
    pub shortcut: String,
    pub updater: Updater,
    /// The main window's last size, place and maximised state,
    /// `None` until it first moves.
    pub window: Option<crate::lifecycle::WindowState>,
    /// Settings > General: the close button hides the window to the tray
    /// instead of quitting. Off by default.
    pub close_to_tray: bool,
    /// Settings > General: Windows starts the app at sign in (the Run key,
    /// `lifecycle::set_start_at_login`). Off by default.
    pub start_at_login: bool,
}

/// Which events raise a native notification while the window is unfocused.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    pub park: bool,
    pub turn_end: bool,
    pub child_done: bool,
    pub routine: bool,
}

/// The update feed (`docs/omnix-desktop.md`, "Build from source", its
/// installers and updates paragraph): only the
/// `latest.json` URL. The key that checks what it serves is compiled in
/// ([`UPDATER_PUBKEY`]), never read from this user writable file, so a
/// changed file cannot point the app at a feed it also vouches for. The
/// token a private feed needs is read from `OMNIX_UPDATER_TOKEN`, never
/// written here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Updater {
    pub endpoint: String,
}

/// The minisign public key of the Tauri signing key the release workflow
/// signs with, compiled in: empty until a maintainer generates the key
/// (`cargo tauri signer generate`) and pastes its public half here, and
/// `check_update` refuses while it is.
pub const UPDATER_PUBKEY: &str = "";

impl Default for Notifications {
    fn default() -> Notifications {
        Notifications {
            park: true,
            turn_end: true,
            child_done: true,
            routine: true,
        }
    }
}

impl Default for DesktopSettings {
    fn default() -> DesktopSettings {
        DesktopSettings {
            notifications: Notifications::default(),
            shortcut: DEFAULT_SHORTCUT.to_string(),
            updater: Updater::default(),
            window: None,
            close_to_tray: false,
            start_at_login: false,
        }
    }
}

impl DesktopSettings {
    /// The file under `home`, the defaults when it is missing or unreadable,
    /// so a hand edit gone wrong never stops the app from starting.
    pub fn load(home: &Path) -> DesktopSettings {
        std::fs::read_to_string(home.join(FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(home)?;
        let tmp = home.join(format!("{FILE}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, home.join(FILE))
    }

    /// The feed and the compiled key, or why the app will not check: no
    /// key compiled in, or no `https` endpoint in the file.
    pub fn update_feed(&self, pubkey: &str) -> Result<(String, String), String> {
        if pubkey.trim().is_empty() {
            return Err("Update checks are off in this build: it was built without an update signing key. Build a newer version from source to update.".into());
        }
        let endpoint = self.updater.endpoint.trim();
        if !endpoint.starts_with("https://") {
            return Err(
                "No update feed is set: desktop.json's updater.endpoint names no https URL.".into(),
            );
        }
        Ok((endpoint.to_string(), pubkey.trim().to_string()))
    }
}

/// A shortcut as the settings file spells it, `Ctrl+Shift+Space`.
pub fn parse_shortcut(text: &str) -> Result<Shortcut, String> {
    text.trim()
        .parse::<Shortcut>()
        .map_err(|e| format!("{text} is not a shortcut: {e}"))
}

/// The server routes the Settings page reads, and the worktree, goal and loop
/// session routes, by method and path without its query;
/// `settings_request` refuses every other. A `{}` segment
/// stands for one plain segment (the sign-in provider and login
/// ids, the seven `/login` and `/logout` routes). The allow-list
/// is ahead of the server: until sign-in lands, those seven reach no
/// route and `omnix serve` answers them 404.
const ROUTES: [(&str, &str); 57] = [
    ("GET", "/doctor"),
    ("POST", "/doctor/probe"),
    // The idle compaction switch.
    ("POST", "/settings/compact"),
    ("POST", "/setup/key"),
    ("POST", "/setup/dictation"),
    ("POST", "/dictation/test"),
    ("GET", "/settings"),
    ("GET", "/docs"),
    ("GET", "/trust"),
    ("POST", "/trust"),
    ("POST", "/login/{}"),
    ("GET", "/login/{}"),
    ("POST", "/login/{}/code"),
    ("POST", "/login/{}/terminal"),
    ("POST", "/login/{}/cancel"),
    ("POST", "/logout/{}"),
    ("POST", "/login/claude_code/token"),
    // Settings > Remote.
    ("GET", "/remote"),
    ("POST", "/remote"),
    ("POST", "/remote/pair/start"),
    ("POST", "/remote/pair/{}/confirm"),
    ("DELETE", "/remote/devices"),
    ("DELETE", "/remote/devices/{}"),
    // Settings > MCP servers.
    ("GET", "/mcp"),
    ("POST", "/mcp/{}/reconnect"),
    ("POST", "/mcp/{}/approve"),
    // A worktree session, its apply and its
    // delete with `?discard=1`, the goal, the loops and a best of N, whose
    // fields the plain session commands do not carry.
    ("POST", "/sessions"),
    ("DELETE", "/sessions/{}"),
    ("POST", "/sessions/{}/worktree/apply"),
    ("POST", "/sessions/{}/goal"),
    ("DELETE", "/sessions/{}/goal"),
    ("POST", "/sessions/{}/loops"),
    ("GET", "/sessions/{}/loops"),
    ("DELETE", "/sessions/{}/loops/{}"),
    ("POST", "/sessions/{}/best-of"),
    // Search, the archived list, flags, read state, the
    // usage limit wait and usage attribution.
    ("GET", "/search"),
    ("GET", "/sessions"),
    ("POST", "/sessions/{}/archive"),
    ("POST", "/sessions/{}/unarchive"),
    ("POST", "/sessions/{}/pin"),
    ("POST", "/sessions/{}/unpin"),
    ("POST", "/sessions/{}/read"),
    ("POST", "/sessions/{}/continue"),
    ("GET", "/sessions/{}/usage"),
    // Settings > Mods, a mod's command and its drawings.
    ("GET", "/mods"),
    ("POST", "/mods/{}/enable"),
    ("POST", "/mods/{}/disable"),
    ("POST", "/mods/{}/reload"),
    ("POST", "/mods/{}/ui/press"),
    ("POST", "/mods/{}/ui/input"),
    ("POST", "/mods/{}/ui/select"),
    ("POST", "/mods/{}/ui/close"),
    ("POST", "/sessions/{}/command"),
    // The model picker's presets row.
    ("GET", "/presets"),
    // The composer's `/slot`.
    ("GET", "/slots"),
    ("PUT", "/slots/{}"),
    ("DELETE", "/slots/{}"),
];

/// A segment a `{}` may stand for: letters, digits, `_`, `-` and `.`, but
/// never `.` or `..` alone; nothing percent encoded, no separator.
fn plain_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Whether `method` and `path` name one of [`ROUTES`], matched segment by
/// segment: each literal exactly, each `{}` one [`plain_segment`]. The
/// query, when any, holds no control character, which the URL parser would
/// drop.
pub fn settings_route(method: &str, path: &str) -> bool {
    let (route, _) = path.split_once('?').unwrap_or((path, ""));
    let Some(route) = route.strip_prefix('/') else {
        return false;
    };
    let segments: Vec<&str> = route.split('/').collect();
    let matches = |pattern: &str| {
        let wanted: Vec<&str> = pattern.trim_start_matches('/').split('/').collect();
        wanted.len() == segments.len()
            && wanted.iter().zip(&segments).all(
                |(w, s)| {
                    if *w == "{}" { plain_segment(s) } else { w == s }
                },
            )
    };
    !path.chars().any(char::is_control)
        && ROUTES
            .iter()
            .any(|(m, r)| m.eq_ignore_ascii_case(method) && matches(r))
}

/// A key minted per run and handed once, to `ui/js/api.js` as it loads;
/// the commands that write a key, a trust, the settings file or a
/// terminal's input, or quit, refuse a call without it, and quit also takes
/// a single use nonce minted by the click that asks. It is not a fence
/// against a plugin's bundle, which shares the window (`docs/omnix-desktop.md`,
/// "The plugin host").
pub struct Gate {
    key: String,
    handed: AtomicBool,
    nonce: Mutex<Option<(String, Instant)>>,
}

/// How long a quit nonce stays good after its click minted it.
const NONCE_LIFE: Duration = Duration::from_secs(10);

/// 32 hex digits from the OS seeded `RandomState` (each one keyed from the
/// OS's randomness): nothing a script in the window can read or guess.
pub(crate) fn secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(Instant::now().elapsed().as_nanos());
            format!("{:016x}", h.finish())
        })
        .collect()
}

impl Default for Gate {
    fn default() -> Gate {
        Gate {
            key: secret(),
            handed: AtomicBool::new(false),
            nonce: Mutex::new(None),
        }
    }
}

impl Gate {
    /// The key, to its first asker only.
    pub fn hand_out(&self) -> Option<String> {
        (!self.handed.swap(true, Ordering::SeqCst)).then(|| self.key.clone())
    }

    /// Ok when `given` is the key, compared in constant time.
    pub fn check(&self, given: &str) -> Result<(), String> {
        let (a, b) = (self.key.as_bytes(), given.as_bytes());
        let same = a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0;
        if same {
            Ok(())
        } else {
            Err("refused: this command takes the app's own key, which a plugin never holds".into())
        }
    }

    /// A fresh quit nonce, replacing any earlier one.
    pub fn mint_nonce(&self) -> String {
        let nonce = secret();
        *self.nonce.lock().unwrap() = Some((nonce.clone(), Instant::now()));
        nonce
    }

    /// Ok once for the nonce last minted, within its life; it is spent
    /// whether or not it matched.
    pub fn spend_nonce(&self, given: &str, now: Instant) -> Result<(), String> {
        match self.nonce.lock().unwrap().take() {
            Some((nonce, at)) if nonce == given && now.duration_since(at) <= NONCE_LIFE => Ok(()),
            _ => Err("refused: quit needs the nonce its own click minted".into()),
        }
    }
}

/// `ui/js/api.js` asks once, as it loads; every later ask gets nothing.
#[tauri::command]
pub fn app_key(state: State<AppState>) -> Option<String> {
    state.gate.hand_out()
}

/// One of the Settings page's server routes. A dictation download takes
/// minutes, so these get ten of them instead of the client's thirty seconds.
#[tauri::command]
pub async fn settings_request(
    state: State<'_, AppState>,
    app_key: String,
    method: String,
    path: String,
    body: Option<Value>,
) -> Result<Value, String> {
    state.gate.check(&app_key)?;
    if !settings_route(&method, &path) {
        return Err(format!("{method} {path} is not a settings route"));
    }
    crate::commands::blocking(&state, move |c| {
        c.request(&method, &path, body.as_ref(), Duration::from_secs(600))
    })
    .await
}

#[tauri::command]
pub fn desktop_settings(state: State<AppState>) -> DesktopSettings {
    state.desktop.lock().unwrap().clone()
}

/// Saves the page's notification toggles and shortcut. A new shortcut is
/// registered before the previous one goes, so a key another app holds leaves
/// the previous one working and says why.
///
/// Async, for the reason `commands::blocking` gives: the file is written on
/// a blocking thread, and only the shortcut's registration runs on the main
/// thread, which owns the window the hotkeys are registered against.
#[tauri::command]
pub async fn set_desktop_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    app_key: String,
    notifications: Option<Notifications>,
    shortcut: Option<String>,
) -> Result<DesktopSettings, String> {
    state.gate.check(&app_key)?;
    apply_settings(&state, notifications, shortcut, |wanted, held, named| {
        let app = app.clone();
        async move {
            crate::commands::on_main(&app, move |app| {
                app.global_shortcut()
                    .register(wanted)
                    .map_err(|e| format!("{named} could not be registered: {e}"))?;
                if let Some(old) = held {
                    let _ = app.global_shortcut().unregister(old);
                }
                Ok::<(), String>(())
            })
            .await?
        }
    })
    .await
}

/// `set_desktop_settings` without the window: reads the settings, swaps
/// the hotkey through `swap(wanted, held, as_typed)` when it changes,
/// writes the file on a blocking thread and stores the result, all under
/// [`AppState::settings_turn`], so an overlapping save waits and reads
/// this one's result instead of the settings from before it.
pub async fn apply_settings<F, Fut>(
    state: &AppState,
    notifications: Option<Notifications>,
    shortcut: Option<String>,
    swap: F,
) -> Result<DesktopSettings, String>
where
    F: FnOnce(Shortcut, Option<Shortcut>, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let _turn = state.settings_turn.lock().await;
    let mut next = state.desktop.lock().unwrap().clone();
    if let Some(n) = notifications {
        next.notifications = n;
    }
    if let Some(text) = shortcut {
        let wanted = parse_shortcut(&text)?;
        let held = parse_shortcut(&next.shortcut).ok();
        if held != Some(wanted) {
            swap(wanted, held, text.clone()).await?;
        }
        next.shortcut = text.trim().to_string();
    }
    let (home, saved) = (state.home.clone(), next.clone());
    tokio::task::spawn_blocking(move || saved.save(&home))
        .await
        .map_err(|e| format!("could not write {FILE}: {e}"))?
        .map_err(|e| format!("could not write {FILE}: {e}"))?;
    *state.desktop.lock().unwrap() = next.clone();
    Ok(next)
}

/// The nonce a Quit click mints (`ui/js/api.js`'s `quitApp`, which asks
/// only from a trusted user event).
#[tauri::command]
pub fn quit_nonce(state: State<AppState>, app_key: String) -> Result<String, String> {
    state.gate.check(&app_key)?;
    Ok(state.gate.mint_nonce())
}

/// The page's Quit (the account menu's, and the File menu the page draws):
/// the same shutdown as `main.rs`'s `quit_app`, which the close button and
/// the native File > Quit menu run on the main thread, with the app's key
/// and the nonce its click minted. The server this app spawned is killed
/// and waited on, and its serve.json removed, on a blocking thread; the
/// exit itself runs on the main thread.
#[tauri::command]
pub async fn quit(
    app: AppHandle,
    state: State<'_, AppState>,
    app_key: String,
    nonce: String,
) -> Result<(), String> {
    state.gate.check(&app_key)?;
    state.gate.spend_nonce(&nonce, Instant::now())?;
    state.quitting.store(true, Ordering::SeqCst);
    let home = state.home.clone();
    let mut spawned = state.spawned_server.lock().unwrap().take();
    let launches: Vec<_> = state.launches.lock().unwrap().drain().collect();
    tokio::task::spawn_blocking(move || {
        crate::lifecycle::stop_server(&home, &mut spawned);
        for (_, (mut child, tree)) in launches {
            tree.kill();
            let _ = child.wait();
        }
    })
    .await
    .map_err(|e| format!("server shutdown: {e}"))?;
    let app_for_flush = app.clone();
    tokio::task::spawn_blocking(move || {
        crate::lifecycle::flush_window_place(&app_for_flush.state::<AppState>())
    })
    .await
    .map_err(|e| format!("window place: {e}"))?;
    crate::commands::on_main(&app, |app| app.exit(0)).await
}

/// Help > Check for updates: refused, saying why, while no key is
/// compiled in or the settings file names no feed; else `{version}`, the
/// newer version, null when this one is current.
#[tauri::command]
pub async fn check_update(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    use tauri_plugin_updater::UpdaterExt;
    let feed = state.desktop.lock().unwrap().update_feed(UPDATER_PUBKEY);
    let (endpoint, pubkey) = feed?;
    let url = endpoint.parse().map_err(|e| format!("{endpoint}: {e}"))?;
    let mut builder = app
        .updater_builder()
        .endpoints(vec![url])
        .map_err(|e| e.to_string())?
        .pubkey(pubkey);
    if let Ok(token) = std::env::var("OMNIX_UPDATER_TOKEN")
        && !token.is_empty()
    {
        builder = builder
            .header("Authorization", format!("Bearer {token}"))
            .map_err(|e| e.to_string())?;
    }
    let found = builder
        .build()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"version": found.map(|u| u.version)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_broken_file_reads_as_every_notification_on_and_the_default_shortcut() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            DesktopSettings::load(home.path()),
            DesktopSettings::default()
        );
        std::fs::write(home.path().join(FILE), "{not json").unwrap();
        let s = DesktopSettings::load(home.path());
        assert!(s.notifications.park && s.notifications.routine);
        assert_eq!(s.shortcut, "Ctrl+Shift+Space");
    }

    #[test]
    fn the_settings_file_round_trips_and_a_partial_one_keeps_the_rest_default() {
        let home = tempfile::tempdir().unwrap();
        let mut s = DesktopSettings::default();
        s.notifications.turn_end = false;
        s.shortcut = "Alt+F9".into();
        s.save(home.path()).unwrap();
        assert_eq!(DesktopSettings::load(home.path()), s);
        std::fs::write(
            home.path().join(FILE),
            r#"{"notifications": {"routine": false}}"#,
        )
        .unwrap();
        let s = DesktopSettings::load(home.path());
        assert!(!s.notifications.routine && s.notifications.park);
        assert_eq!(s.shortcut, DEFAULT_SHORTCUT);
    }

    #[test]
    fn the_updater_refuses_without_a_compiled_key_and_reads_only_the_endpoint_from_the_file() {
        let mut s = DesktopSettings::default();
        s.updater.endpoint = "https://example.test/latest.json".into();
        let refused = s.update_feed(UPDATER_PUBKEY).unwrap_err();
        assert!(
            refused.contains("Update checks are off in this build"),
            "{refused}"
        );
        assert_eq!(
            s.update_feed("RWT..."),
            Ok(("https://example.test/latest.json".into(), "RWT...".into()))
        );
        s.updater.endpoint = "http://example.test/latest.json".into();
        assert!(
            s.update_feed("RWT...")
                .unwrap_err()
                .contains("no https URL")
        );
        // A key written into the file is not read: the field is gone.
        let read: DesktopSettings = serde_json::from_str(
            r#"{"updater": {"endpoint": "https://e.test/l.json", "pubkey": "EVIL"}}"#,
        )
        .unwrap();
        assert!(read.update_feed(UPDATER_PUBKEY).is_err());
        assert!(!serde_json::to_string(&read).unwrap().contains("EVIL"));
    }

    #[test]
    fn the_app_key_goes_to_its_first_asker_only_and_a_call_without_it_is_refused() {
        let gate = Gate::default();
        let key = gate.hand_out().expect("the first ask gets the key");
        assert_eq!(gate.hand_out(), None, "a bundle asking later gets nothing");
        assert!(gate.check(&key).is_ok());
        for wrong in ["", "guess", &key[..key.len() - 1]] {
            assert!(
                gate.check(wrong).unwrap_err().starts_with("refused"),
                "{wrong}"
            );
        }
        assert_ne!(Gate::default().key, key, "each run mints its own key");
    }

    #[test]
    fn a_quit_nonce_is_good_once_and_only_while_fresh() {
        let gate = Gate::default();
        let nonce = gate.mint_nonce();
        assert!(gate.spend_nonce("made-up", Instant::now()).is_err());
        assert!(
            gate.spend_nonce(&nonce, Instant::now()).is_err(),
            "a miss spends it"
        );
        let nonce = gate.mint_nonce();
        assert!(gate.spend_nonce(&nonce, Instant::now()).is_ok());
        assert!(
            gate.spend_nonce(&nonce, Instant::now()).is_err(),
            "good once"
        );
        let nonce = gate.mint_nonce();
        let late = Instant::now() + NONCE_LIFE + Duration::from_secs(1);
        assert!(gate.spend_nonce(&nonce, late).is_err(), "stale");
    }

    #[test]
    fn a_shortcut_parses_from_its_settings_spelling_and_a_bad_one_says_so() {
        assert_eq!(
            parse_shortcut("Ctrl+Shift+Space").unwrap(),
            parse_shortcut("ctrl+shift+space").unwrap()
        );
        assert!(
            parse_shortcut("Ctrl+Nonsense")
                .unwrap_err()
                .contains("Ctrl+Nonsense")
        );
    }

    #[test]
    fn only_the_settings_routes_pass_and_a_query_keeps_its_route() {
        assert!(settings_route("GET", "/doctor"));
        assert!(settings_route("get", "/settings?cwd=C%3A%2Fwork"));
        assert!(settings_route("POST", "/setup/key"));
        assert!(settings_route("POST", "/settings/compact"));
        assert!(!settings_route("GET", "/settings/compact"));
        assert!(!settings_route("POST", "/doctor"));
        assert!(!settings_route("POST", "/sessions/0a1b/turns"));
        assert!(!settings_route("DELETE", "/trust"));
        assert!(settings_route("GET", "/remote"));
        assert!(settings_route("POST", "/remote/pair/0a1b/confirm"));
        assert!(settings_route("DELETE", "/remote/devices/0a1b"));
        assert!(settings_route("DELETE", "/remote/devices"));
        assert!(!settings_route("DELETE", "/remote/devices/../x"));
        assert!(!settings_route("GET", "/settings?cwd=a\n"));
    }

    /// The model picker's presets row reads `GET /presets`, and
    /// nothing else under it passes.
    #[test]
    fn the_presets_route_passes_for_a_get_only() {
        assert!(settings_route("GET", "/presets"));
        assert!(!settings_route("POST", "/presets"));
        assert!(!settings_route("GET", "/presets/deep"));
    }

    /// The composer's `/slot` reads the list and writes
    /// or clears one slot, and nothing else under it passes.
    #[test]
    fn the_slots_routes_pass_and_nothing_else_under_them() {
        assert!(settings_route("GET", "/slots"));
        assert!(settings_route("PUT", "/slots/3"));
        assert!(settings_route("DELETE", "/slots/10"));
        assert!(!settings_route("POST", "/slots"));
        assert!(!settings_route("PUT", "/slots"));
        assert!(!settings_route("GET", "/slots/3/x"));
        assert!(!settings_route("PUT", "/slots/.."));
    }

    /// The session routes the settings command
    /// carries, each id one plain segment.
    #[test]
    fn this_tracks_session_routes_pass_and_a_traversal_does_not() {
        for (method, path) in [
            ("POST", "/sessions"),
            ("DELETE", "/sessions/ab12?discard=1"),
            ("POST", "/sessions/ab12/worktree/apply"),
            ("POST", "/sessions/ab12/goal"),
            ("DELETE", "/sessions/ab12/goal"),
            ("GET", "/sessions/ab12/loops"),
            ("POST", "/sessions/ab12/loops"),
            ("DELETE", "/sessions/ab12/loops/cd34"),
            ("POST", "/sessions/ab12/best-of"),
        ] {
            assert!(settings_route(method, path), "{method} {path}");
        }
        assert!(!settings_route("POST", "/sessions/../goal"));
        assert!(!settings_route("POST", "/sessions/ab12/turns"));
    }

    /// Search, the archived list, a session's flags, read
    /// state, wait and usage, its id one plain segment.
    #[test]
    fn the_session_routes_pass_with_one_plain_id() {
        assert!(settings_route("GET", "/search?q=cargo%20test&limit=50"));
        assert!(settings_route("GET", "/sessions?archived=true"));
        for verb in ["archive", "unarchive", "pin", "unpin", "read", "continue"] {
            assert!(
                settings_route("POST", &format!("/sessions/0a1b/{verb}")),
                "{verb}"
            );
            assert!(
                !settings_route("POST", &format!("/sessions/../{verb}")),
                "{verb}"
            );
        }
        assert!(settings_route("GET", "/sessions/0a1b/usage"));
        assert!(!settings_route("POST", "/sessions/0a1b/usage"));
    }

    /// Settings > MCP servers' three routes, a server's
    /// name one plain segment.
    #[test]
    fn the_mcp_routes_pass_with_one_plain_name() {
        assert!(settings_route("GET", "/mcp?cwd=C%3A%2Fwork"));
        assert!(settings_route("GET", "/mcp"));
        assert!(settings_route("POST", "/mcp/fake/reconnect?cwd=C%3A%2Fw"));
        assert!(settings_route("POST", "/mcp/fake/approve"));
        assert!(!settings_route("POST", "/mcp"));
        assert!(!settings_route("GET", "/mcp/fake/approve"));
        assert!(!settings_route("POST", "/mcp/../approve"));
        assert!(!settings_route("POST", "/mcp/a%2Fb/reconnect"));
    }

    /// The sign-in routes take one plain segment where the
    /// contract names a provider or a login id, and nothing that could walk
    /// or smuggle a path.
    #[test]
    fn a_login_route_takes_one_plain_segment_only() {
        for (m, p) in [
            ("POST", "/login/claude_code"),
            ("GET", "/login/a1b2-c3"),
            ("POST", "/login/a1b2/cancel"),
            ("POST", "/login/a1b2/code"),
            ("POST", "/login/a1b2/terminal"),
            ("POST", "/logout/codex"),
            ("POST", "/login/claude_code/token"),
        ] {
            assert!(settings_route(m, p), "{m} {p}");
        }
        for (m, p) in [
            ("POST", "/login/.."),
            ("POST", "/login/."),
            ("GET", "/login/%2e%2e"),
            ("GET", "/login/a%2Fb"),
            ("POST", "/login/"),
            ("POST", "/login//cancel"),
            ("POST", "/login/a/b"),
            ("POST", "/login/a/cancel/x"),
            ("GET", "/login/a/code"),
            ("GET", "/login/a/terminal"),
            ("POST", "/login/%2e%2e/terminal"),
            ("POST", "/login/../code"),
            ("GET", "/logout/codex"),
            ("POST", "login/codex"),
            ("POST", "/logout/a\\b"),
            ("DELETE", "/login/x"),
        ] {
            assert!(!settings_route(m, p), "{m} {p}");
        }
        assert!(settings_route("GET", "/login/x?wait=1"));
    }
}

#[cfg(test)]
mod settings_turn_tests {
    use super::*;
    use crate::state::AppState;
    use std::collections::HashSet;

    /// A fake registrar: the hotkeys held, and a yield between the new
    /// one's registration and the previous one's release so a second save can
    /// overlap the first.
    async fn swap(
        held_keys: &Mutex<HashSet<Shortcut>>,
        wanted: Shortcut,
        held: Option<Shortcut>,
    ) -> Result<(), String> {
        held_keys.lock().unwrap().insert(wanted);
        tokio::task::yield_now().await;
        if let Some(old) = held {
            held_keys.lock().unwrap().remove(&old);
        }
        Ok(())
    }

    fn state() -> (tempfile::TempDir, AppState, Mutex<HashSet<Shortcut>>) {
        let home = tempfile::tempdir().unwrap();
        let state = AppState::new(home.path().to_path_buf());
        let keys = Mutex::new(HashSet::from([parse_shortcut(DEFAULT_SHORTCUT).unwrap()]));
        (home, state, keys)
    }

    #[tokio::test]
    async fn two_overlapping_saves_keep_both_changes() {
        let (home, state, keys) = state();
        let quiet = Notifications {
            turn_end: false,
            ..Notifications::default()
        };
        let (a, b) = tokio::join!(
            apply_settings(&state, None, Some("Alt+F9".into()), |w, h, _| swap(
                &keys, w, h
            )),
            apply_settings(&state, Some(quiet), None, |w, h, _| swap(&keys, w, h)),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.shortcut, "Alt+F9");
        assert_eq!((b.shortcut.as_str(), b.notifications), ("Alt+F9", quiet));
        assert_eq!(*state.desktop.lock().unwrap(), b);
        assert_eq!(DesktopSettings::load(home.path()), b, "the file holds both");
    }

    #[tokio::test]
    async fn two_overlapping_shortcut_changes_leave_one_hotkey_registered() {
        let (_home, state, keys) = state();
        let (a, b) = tokio::join!(
            apply_settings(&state, None, Some("Alt+F9".into()), |w, h, _| swap(
                &keys, w, h
            )),
            apply_settings(&state, None, Some("Alt+F10".into()), |w, h, _| swap(
                &keys, w, h
            )),
        );
        a.unwrap();
        assert_eq!(b.unwrap().shortcut, "Alt+F10");
        assert_eq!(
            *keys.lock().unwrap(),
            HashSet::from([parse_shortcut("Alt+F10").unwrap()])
        );
    }
}

#[cfg(test)]
mod main_thread_tests {
    #[test]
    fn no_sync_settings_command_blocks_the_main_thread() {
        assert_eq!(
            crate::commands::sync_commands_that_block(include_str!("desk.rs")),
            Vec::<String>::new()
        );
    }
}

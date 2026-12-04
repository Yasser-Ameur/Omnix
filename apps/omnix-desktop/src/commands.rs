//! The Tauri commands the UI calls, each a thin call over `client.rs`
//! (4.12: "each a thin call over the HTTP contract with the bearer token").
//! None of these decide anything the server has not already decided; they
//! only translate the JS call into the matching HTTP request and turn a
//! transport error into a string the UI can show.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

use crate::browser::{self, TabInfo};
use crate::client::Client;
use crate::events;
use crate::state::AppState;

/// Runs one call to `omnix serve` on Tokio's blocking pool and turns its
/// error into the UI's string. Every command that reaches the server goes
/// through here from an `async fn`: a sync command runs on the main thread,
/// the event loop of the window and its WebView2, so each blocking HTTP
/// call froze the window for its round trip (12 ms for most routes, 0.7 s
/// for `/account`). The client is cloned out of the state first; the
/// closure owns everything it needs.
pub(crate) async fn blocking<T: Send + 'static>(
    state: &AppState,
    call: impl FnOnce(Client) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    let client = state.client()?;
    tokio::task::spawn_blocking(move || call(client))
        .await
        .map_err(|e| format!("blocking call panicked: {e}"))?
        .map_err(|e| state.call_err(e))
}

/// Runs `call` on the main thread and waits for it without holding a Tokio
/// worker: what must touch a window or the hotkeys the main thread owns,
/// from an async command.
pub(crate) async fn on_main<T: Send + 'static>(
    app: &AppHandle,
    call: impl FnOnce(&AppHandle) -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(call(&handle));
    })
    .map_err(|e| format!("dispatch to main thread: {e}"))?;
    rx.await
        .map_err(|e| format!("main thread never replied: {e}"))
}

// The pickers live in src/dialogs.rs, a module of this one so main.rs
// declares nothing new.
#[path = "dialogs.rs"]
mod dialogs;

/// The folder picker behind File > Open folder and the sidebar's folder
/// row: the shell's own modern picker (`IFileOpenDialog` with
/// `FOS_PICKFOLDERS`, address bar and path box included), called in process
/// and owned by this window (`dialogs`). Returns `None` when the user
/// cancels.
///
/// `async fn`, and the dialog on a blocking thread, for the reason
/// `launch_start` gives: a sync command runs on the main thread, which is
/// the OS event loop for the window and its WebView2, so while the modal
/// dialog stood open the window pumped no messages, went white, and Windows
/// reported it hung (Application Hang 1002) the moment it was clicked.
#[tauri::command]
pub async fn pick_folder(window: tauri::Window) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || dialogs::pick_folder_native(&window))
        .await
        .map_err(|e| format!("folder dialog: {e}"))?
}

/// Whether `omnix serve` is connected, and if not, why. The window reads
/// this on boot instead of retrying a blank list forever when the sidecar
/// could not start (a blocked, missing or crashing binary).
#[tauri::command]
pub fn server_status(state: State<AppState>) -> Value {
    let connected = state.client.lock().unwrap().is_some();
    let error = state.server_error.lock().unwrap().clone();
    if std::env::var_os("OMNIX_DESKTOP_LOG").is_some() {
        eprintln!("server_status: connected {connected}, error {error:?}");
    }
    serde_json::json!({ "connected": connected, "error": error })
}

/// Runs `ensure_server` again on a background thread, after the user fixed
/// what the status named; the window polls `server_status` meanwhile.
#[tauri::command]
pub async fn retry_server(state: State<'_, AppState>) -> Result<(), String> {
    state.forget_server();
    let home = state.home.clone();
    let found = tokio::task::spawn_blocking(move || crate::client::ensure_server(&home))
        .await
        .map_err(|e| format!("server start panicked: {e}"))?;
    match found {
        // A client already handed out (the firehose's) follows the new
        // server too (`lifecycle::adopt`).
        Ok((_, connected, child)) => crate::lifecycle::adopt(&state, connected, child),
        Err(err) => *state.server_error.lock().unwrap() = Some(err.to_string()),
    }
    Ok(())
}

#[tauri::command]
pub async fn sessions(state: State<'_, AppState>) -> Result<Value, String> {
    let result = blocking(&state, |c| c.sessions()).await;
    if std::env::var_os("OMNIX_DESKTOP_LOG").is_some() {
        eprintln!(
            "sessions: {}",
            result
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|e| e.clone())
        );
    }
    result
}

#[tauri::command]
pub async fn session(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    blocking(&state, move |c| c.session(&id)).await
}

#[tauri::command]
pub async fn create_session(
    state: State<'_, AppState>,
    capability: String,
    cwd: Option<String>,
) -> Result<String, String> {
    blocking(&state, move |c| {
        c.create_session(&capability, cwd.as_deref())
    })
    .await
}

/// The page's `send_turn` call, `{id, text, model, provider, effort, mode,
/// attachments}` as flat named keys (`ui/js/api.js`), read whole from the
/// invoke body so the turn travels as one `TurnRequest`.
#[derive(Debug, Deserialize)]
struct TurnArgs {
    id: String,
    #[serde(flatten)]
    turn: crate::client::TurnRequest,
}

fn turn_args(body: &tauri::ipc::InvokeBody) -> Result<TurnArgs, String> {
    match body {
        tauri::ipc::InvokeBody::Json(value) => {
            TurnArgs::deserialize(value).map_err(|e| format!("send_turn: {e}"))
        }
        tauri::ipc::InvokeBody::Raw(_) => Err("send_turn: expected a JSON body".to_string()),
    }
}

#[tauri::command]
pub async fn send_turn(
    state: State<'_, AppState>,
    request: tauri::ipc::Request<'_>,
) -> Result<Value, String> {
    let args = turn_args(request.body())?;
    blocking(&state, move |c| c.send_turn(&args.id, &args.turn)).await
}

/// One stored attachment for the transcript's thumbnail (`GET /sessions/
/// {id}/attachments/{file}`), as `{mime, data}` with `data` base64, since
/// an `<img>` in the webview cannot send the bearer token itself.
#[tauri::command]
pub async fn attachment(
    state: State<'_, AppState>,
    id: String,
    file: String,
) -> Result<Value, String> {
    let (mime, bytes) = blocking(&state, move |c| c.attachment(&id, &file)).await?;
    Ok(serde_json::json!({
        "mime": mime,
        "data": omnix::tools::computer::base64_encode(&bytes),
    }))
}

/// The composer's plus button: the same shell `IFileOpenDialog` the folder
/// picker opens, owned by this window, with `FOS_ALLOWMULTISELECT` in place
/// of `FOS_PICKFOLDERS`, then each picked file read into what the composer
/// strip holds (`dialogs::picked_files`). An empty list when the user
/// cancels. Off the main thread for the reason `pick_folder` gives.
#[tauri::command]
pub async fn pick_files(window: tauri::Window) -> Result<Vec<Value>, String> {
    let paths = tokio::task::spawn_blocking(move || dialogs::pick_files_native(&window))
        .await
        .map_err(|e| format!("file dialog: {e}"))??;
    Ok(dialogs::picked_files(&paths))
}

#[tauri::command]
pub async fn decide(
    state: State<'_, AppState>,
    id: String,
    turn: String,
    tool_call_id: String,
    allow: bool,
    remember: bool,
    note: Option<String>,
) -> Result<(), String> {
    blocking(&state, move |c| {
        c.decide(&id, &turn, &tool_call_id, allow, remember, note.as_deref())
    })
    .await
}

/// `POST /sessions/{id}/rename`: the header's and the sidebar row's Rename.
#[tauri::command]
pub async fn rename_session(
    state: State<'_, AppState>,
    id: String,
    title: String,
) -> Result<Value, String> {
    blocking(&state, move |c| c.rename_session(&id, &title)).await
}

/// `POST /sessions/{id}/fork`: a user message's Fork from here (`at_item`)
/// and the title menu's Fork (none).
#[tauri::command]
pub async fn fork_session(
    state: State<'_, AppState>,
    id: String,
    at_item: Option<u64>,
) -> Result<Value, String> {
    blocking(&state, move |c| c.fork_session(&id, at_item)).await
}

/// Stops a session's event follower: the
/// webview closed its stream for good.
#[tauri::command]
pub fn events_stop(state: State<AppState>, id: String, token: u64) {
    state.followers.stop(&id, token);
}

/// `GET /sessions/{id}/log`: one page of the log, how
/// the webview opens a session and reads a `stream.lagged` gap.
#[tauri::command]
pub async fn session_log(
    state: State<'_, AppState>,
    id: String,
    after: u64,
    limit: u64,
) -> Result<Value, String> {
    blocking(&state, move |c| c.session_log(&id, after, limit)).await
}

/// `POST /sessions/{id}/sandbox`: the composer's
/// `/sandbox <mode>`.
#[tauri::command]
pub async fn set_sandbox(
    state: State<'_, AppState>,
    id: String,
    mode: String,
) -> Result<Value, String> {
    blocking(&state, move |c| c.set_sandbox(&id, &mode)).await
}

/// `POST /sessions/{id}/compact`: the composer's `/compact`.
#[tauri::command]
pub async fn compact_session(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    blocking(&state, move |c| c.compact(&id)).await
}

/// `POST /sessions/{id}/shell`: a `!` line's card, logged as
/// the session's `shell` item.
#[tauri::command]
pub async fn post_shell(
    state: State<'_, AppState>,
    id: String,
    card: Value,
) -> Result<Value, String> {
    blocking(&state, move |c| c.shell(&id, &card)).await
}

/// `POST /sessions/{id}/turns/{turn}/undo` or `/redo`: the
/// changed-files card's Undo, after its dialog, and Redo.
#[tauri::command]
pub async fn undo_turn(
    state: State<'_, AppState>,
    id: String,
    turn: String,
    redo: bool,
) -> Result<Value, String> {
    blocking(&state, move |c| c.undo_turn(&id, &turn, redo)).await
}

/// `DELETE /sessions/{id}`: the sidebar row's Delete, after its dialog. A
/// forced delete waits on the server killing the CLI and terminals.
#[tauri::command]
pub async fn delete_session(
    state: State<'_, AppState>,
    id: String,
    force: bool,
) -> Result<Value, String> {
    blocking(&state, move |c| c.delete_session(&id, force)).await
}

#[tauri::command]
pub async fn abort(state: State<'_, AppState>, id: String) -> Result<(), String> {
    blocking(&state, move |c| c.abort(&id)).await
}

#[tauri::command]
pub async fn steer(
    state: State<'_, AppState>,
    id: String,
    text: String,
    expected_turn: Option<String>,
    effort: Option<String>,
) -> Result<(), String> {
    blocking(&state, move |c| {
        c.steer(&id, &text, expected_turn.as_deref(), effort.as_deref())
    })
    .await
}

#[tauri::command]
pub async fn routes(state: State<'_, AppState>) -> Result<Value, String> {
    blocking(&state, |c| c.routes()).await
}

/// `GET /health` in the built app:
/// the sidebar footer's server version reads this through a Tauri command
/// rather than showing `null`.
#[tauri::command]
pub async fn health(state: State<'_, AppState>) -> Result<Value, String> {
    blocking(&state, |c| c.health_full()).await
}

/// `GET /account`. The server asks each subscription CLI how it
/// is signed in, about 0.7 s, and the page asks at boot and on every window
/// focus, so a good answer is returned again for five seconds; past that
/// the ask waits for a fresh one, errors included (`state::ask_account`).
#[tauri::command]
pub async fn account(state: State<'_, AppState>) -> Result<Value, String> {
    crate::state::ask_account(&state.account, || blocking(&state, |c| c.account())).await
}

/// `GET /sessions/{id}/wait?until=&timeout=`.
#[tauri::command]
pub async fn wait_session(
    state: State<'_, AppState>,
    id: String,
    until: String,
    timeout: Option<u64>,
) -> Result<Value, String> {
    blocking(&state, move |c| c.wait_session(&id, &until, timeout)).await
}

/// Opens the server wide `GET /events` firehose on its own thread; frames
/// arrive at the webview as `omnix://sessions` (`events::spawn_all`), not as
/// this command's return value, since the connection outlives the call the
/// same way the per-session `events` command's does.
#[tauri::command]
pub async fn events_all(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let client = state.client()?;
    // One follower for the app's life: a reloaded page asking again keeps
    // hearing the first one, and two would notify twice.
    if state
        .firehose
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return Ok(());
    }
    events::spawn_all(
        app,
        client,
        state.window_focused.clone(),
        state.desktop.clone(),
    );
    Ok(())
}

/// The thread header (docs/omnix-desktop.md, "The window") shows the
/// branch and worktree when a session's cwd is a git checkout. Read from
/// the Rust side with `git`, never from the webview: the webview has no
/// filesystem access and a hostile page cannot be made to shell out.
#[derive(Serialize)]
pub struct GitInfo {
    pub branch: String,
    pub worktree: String,
}

#[tauri::command]
pub async fn git_info(cwd: String) -> Option<GitInfo> {
    tokio::task::spawn_blocking(move || git_info_at(&cwd))
        .await
        .ok()
        .flatten()
}

/// Pure enough to test without a real checkout: `run` is `git`'s own
/// argv-in, stdout-out shape, swapped for a fake in the test below.
fn git_info_at(cwd: &str) -> Option<GitInfo> {
    let branch = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let worktree = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    if branch.is_empty() || branch == "HEAD" {
        // A detached HEAD or a bare repo names no branch worth showing.
        return None;
    }
    Some(GitInfo { branch, worktree })
}

fn run_git(cwd: &str, args: &[&str]) -> Option<String> {
    let output = omnix::process::command("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim().to_string())
}

/// One entry of `<cwd>/.claude/launch.json`, the dev server list the
/// Servers panel draws (the same file the Claude desktop app reads for its
/// browser panel). Only the fields the panel shows; the command lines stay
/// on disk, since the panel starts nothing.
#[derive(Serialize, Debug, PartialEq)]
pub struct LaunchEntry {
    pub name: String,
    pub port: Option<u16>,
    pub url: Option<String>,
}

#[tauri::command]
pub async fn launch_config(cwd: String) -> Vec<LaunchEntry> {
    tokio::task::spawn_blocking(move || launch_config_at(std::path::Path::new(&cwd)))
        .await
        .unwrap_or_default()
}

fn launch_config_at(cwd: &std::path::Path) -> Vec<LaunchEntry> {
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

#[cfg(test)]
mod launch_config_tests {
    use super::*;

    #[test]
    fn a_missing_or_malformed_file_reads_as_no_entries() {
        let dir = tempfile::tempdir().unwrap();
        assert!(launch_config_at(dir.path()).is_empty());
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(dir.path().join(".claude/launch.json"), "{not json").unwrap();
        assert!(launch_config_at(dir.path()).is_empty());
    }

    #[test]
    fn entries_carry_name_port_and_url_and_skip_nameless_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/launch.json"),
            r#"{"version":"0.0.1","configurations":[
                {"name":"web","runtimeExecutable":"npm","runtimeArgs":["run","dev"],"port":5173},
                {"name":"api","url":"http://localhost:8000"},
                {"port":9000}
            ]}"#,
        )
        .unwrap();
        let entries = launch_config_at(dir.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "web");
        assert_eq!(entries[0].port, Some(5173));
        assert_eq!(entries[1].url.as_deref(), Some("http://localhost:8000"));
        assert_eq!(entries[1].port, None);
    }
}

#[cfg(test)]
mod git_info_tests {
    use super::*;

    #[test]
    fn a_non_git_directory_names_no_branch_or_worktree() {
        // std::env::temp_dir() is never a git checkout in CI or locally.
        let dir = std::env::temp_dir();
        let dir = dir.to_str().expect("temp dir is valid UTF-8");
        assert!(git_info_at(dir).is_none());
    }

    #[test]
    fn this_repository_names_its_own_branch_and_worktree() {
        // The crate's own manifest directory is always inside a checkout
        // when the test suite runs, so this is a real git call, not a
        // fake, and it is the one place that exercises `run_git` itself.
        let dir = env!("CARGO_MANIFEST_DIR");
        let info = git_info_at(dir).expect("the workspace is a git checkout");
        assert!(!info.branch.is_empty());
        assert!(!info.worktree.is_empty());
    }
}

/// The mascot overlay panel's skin: the palette to tint the pet's
/// grey pixels and which accessory strip, if any, to composite on top,
/// straight from `omnix::mascot::load`, the one place `pet.toml` is read.
#[derive(Serialize)]
pub struct PetSkin {
    pub palette: String,
    pub accessory: Option<String>,
}

#[tauri::command]
pub async fn pet_skin() -> Result<PetSkin, String> {
    let (skin, _err) = tokio::task::spawn_blocking(|| omnix::mascot::load(&crate::home_dir()))
        .await
        .map_err(|e| format!("pet skin: {e}"))?;
    Ok(PetSkin {
        palette: skin.palette,
        accessory: skin.accessory.map(accessory_name),
    })
}

fn accessory_name(accessory: omnix::mascot::Accessory) -> String {
    use omnix::mascot::Accessory;
    match accessory {
        Accessory::None => "none",
        Accessory::Hat => "hat",
        Accessory::Scarf => "scarf",
        Accessory::Glasses => "glasses",
    }
    .to_string()
}

/// Opens the SSE stream for `id` on its own thread; the events themselves
/// arrive at the webview as `omnix://event` (`events.rs`), not as this
/// command's return value, since a session's stream outlives the call.
#[tauri::command]
pub async fn events(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    after: Option<u64>,
    token: u64,
) -> Result<Value, String> {
    // `token` numbers this start (`Followers`); the page stops the follower
    // with it once this answers. A start ranked at or below the session's
    // newest spawns nothing and answers `started: false` with that newest
    // token, which the page starts above when the start is still its own
    // newest (a wall clock that stepped back across a reload).
    let client = state.client()?;
    let stop = match state.followers.start(&id, token) {
        Ok(stop) => stop,
        Err(newest) => return Ok(serde_json::json!({"token": newest, "started": false})),
    };
    events::spawn(
        app,
        client,
        id,
        after.unwrap_or(0),
        stop,
        state.mascot.clone(),
        events::Notify {
            window_focused: state.window_focused.clone(),
            desktop: state.desktop.clone(),
        },
    );
    Ok(serde_json::json!({"token": token, "started": true}))
}

// --- Browser pane (docs/omnix.md 4.16) ---
// Each a thin call over `browser.rs`, the module that actually owns the
// child webviews; these commands only translate the JS call and turn a
// `Result::Err(String)` into what `api.js` throws.

#[tauri::command]
pub fn browser_open(
    app: AppHandle,
    state: State<AppState>,
    url: String,
) -> Result<TabInfo, String> {
    browser::open(&app, &state.browser, url)
}

/// Not one of the pane's named commands (see `browser.rs::select`'s own
/// comment): switches which tab's webview is on screen.
#[tauri::command]
pub fn browser_select(state: State<AppState>, tab: String) -> Result<(), String> {
    browser::select(&state.browser, &tab)
}

#[tauri::command]
pub fn browser_navigate(state: State<AppState>, tab: String, url: String) -> Result<(), String> {
    browser::navigate(&state.browser, &tab, url)
}

#[tauri::command]
pub fn browser_back(state: State<AppState>) -> Result<(), String> {
    browser::back(&state.browser)
}

#[tauri::command]
pub fn browser_forward(state: State<AppState>) -> Result<(), String> {
    browser::forward(&state.browser)
}

#[tauri::command]
pub fn browser_reload(state: State<AppState>) -> Result<(), String> {
    browser::reload(&state.browser)
}

#[tauri::command]
pub fn browser_close(state: State<AppState>, tab: String) -> Result<(), String> {
    browser::close(&state.browser, &tab)
}

#[tauri::command]
pub fn browser_tabs(state: State<AppState>) -> Vec<TabInfo> {
    browser::list(&state.browser)
}

#[tauri::command]
pub fn browser_layout(
    state: State<AppState>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<(), String> {
    browser::set_layout(&state.browser, x, y, w, h)
}

// --- The Servers panel's Start control ---

/// The fields `launch_config` above deliberately leaves out ("the command
/// lines stay on disk, since the panel starts nothing"): the panel's start
/// action, `launch_start`, reads the same file a second time
/// for the fields it needs.
#[derive(serde::Deserialize)]
struct FullLaunchEntry {
    name: String,
    #[serde(rename = "runtimeExecutable")]
    runtime_executable: Option<String>,
    #[serde(rename = "runtimeArgs", default)]
    runtime_args: Vec<String>,
    port: Option<u16>,
    url: Option<String>,
}

fn full_launch_entries_at(cwd: &std::path::Path) -> Vec<FullLaunchEntry> {
    let Ok(text) = std::fs::read_to_string(cwd.join(".claude").join("launch.json")) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value["configurations"]
        .as_array()
        .cloned()
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|c| serde_json::from_value::<FullLaunchEntry>(c).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Where a launched entry's output goes:
/// `<home>/logs/launch-<clean>-<hash6>.log`, `<clean>` the name kept to
/// letters, digits, `-` and `_` (anything else becomes `_`, so it can never
/// leave the folder) and `<hash6>` the low 24 bits of the name's 32 bit
/// FNV-1a hash in hex, so two names that clean to the same text keep
/// separate logs.
pub(crate) fn launch_log_path(home: &std::path::Path, name: &str) -> std::path::PathBuf {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    }) & 0x00ff_ffff;
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    home.join("logs")
        .join(format!("launch-{clean}-{hash:06x}.log"))
}

/// Waits up to `timeout` for `port` to answer, and gives up as soon as
/// `exited` says how the command ended (`None` while it runs), so a server
/// that dies at once fails in a moment instead of after the whole wait.
fn wait_for_launch(
    name: &str,
    port: u16,
    timeout: Duration,
    mut exited: impl FnMut() -> Option<String>,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if browser::wait_for_port(port, Duration::from_millis(1)) {
            return Ok(());
        }
        if let Some(how) = exited() {
            return Err(format!("{name} {how} before port {port} answered"));
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "{name} did not answer on port {port} within {}s",
                timeout.as_secs()
            ));
        }
    }
}

/// Starts a launch entry's command as a [`omnix::process::Tree`] (a Job
/// Object on Windows, a process group on Unix), so a stop kills a `.cmd`
/// shim and the server it started together, with stdout and stderr both
/// written to `log` (truncated per start) and no stdin: the app shows no
/// console for it, so its output is read from the log ("Open log").
fn spawn_launch(
    exe: &str,
    args: &[String],
    cwd: &str,
    log: &std::path::Path,
) -> std::io::Result<(std::process::Child, omnix::process::Tree)> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    let mut cmd = omnix::process::command(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    omnix::process::Tree::spawn(&mut cmd)
}

/// What `launch_start` answers: the browser tab it opened and the log its
/// command writes to (`None` for an entry with only a `url`).
#[derive(Serialize)]
pub struct LaunchInfo {
    #[serde(flatten)]
    pub tab: TabInfo,
    pub log: Option<String>,
}

/// How `launch_start` fails: the sentence for the Servers row, and the log
/// the command already wrote to (`None` when nothing was started), so a
/// server that failed can still be read.
#[derive(Serialize, Debug)]
pub struct LaunchError {
    pub message: String,
    pub log: Option<String>,
}

/// Spawns the named `.claude/launch.json` entry's command in `cwd`, waits up
/// to 30s for its port to answer, then opens a browser pane tab at the port
/// (or the entry's own `url`) and returns that tab with the command's log
/// path. A previous tree started under the same name is killed first, so
/// clicking Start twice never leaks a process.
///
/// `async fn` so the invoke system runs this on Tokio, not the main thread
/// (the OS event loop for every window and webview): the port wait would
/// block whichever thread called it for up to 30s, and when that happened
/// to be the main thread the whole app stopped pumping window messages for
/// the wait (WM_CLOSE queued but never handled). The wait itself still runs
/// on a blocking thread (`spawn_blocking`, it is a sleeping poll loop, not
/// async I/O), and the one call that must run on the main thread
/// (`browser::open`'s `Window::add_child`, which builds a WebView2 controller
/// tied to the thread that creates it) is sent there explicitly with
/// `run_on_main_thread` instead of running from this command's own thread.
#[tauri::command]
pub async fn launch_start(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    cwd: String,
) -> Result<LaunchInfo, LaunchError> {
    let mut log = None;
    match start_launch(&app, &state, &name, &cwd, &mut log).await {
        Ok(tab) => Ok(LaunchInfo { tab, log }),
        Err(message) => Err(LaunchError { message, log }),
    }
}

/// `launch_start`'s work; `log` is set the moment the command starts, so a
/// failure after that still names it.
async fn start_launch(
    app: &AppHandle,
    state: &State<'_, AppState>,
    name: &str,
    cwd: &str,
    log: &mut Option<String>,
) -> Result<TabInfo, String> {
    let (name, cwd) = (name.to_string(), cwd.to_string());
    let entry = full_launch_entries_at(std::path::Path::new(&cwd))
        .into_iter()
        .find(|e| e.name == name)
        .ok_or_else(|| format!("no launch.json entry named {name}"))?;

    let old = state.launches.lock().unwrap().remove(&name);
    if let Some((mut child, tree)) = old {
        tree.kill();
        let _ = child.wait();
    }

    if let Some(exe) = &entry.runtime_executable {
        let path = launch_log_path(&state.home, &name);
        *log = Some(path.display().to_string());
        let launched = spawn_launch(exe, &entry.runtime_args, &cwd, &path)
            .map_err(|e| format!("failed to start {name}: {e}"))?;
        state
            .launches
            .lock()
            .unwrap()
            .insert(name.clone(), launched);
    }

    let url = if let Some(port) = entry.port {
        let waiting = app.clone();
        let who = name.clone();
        tokio::task::spawn_blocking(move || {
            wait_for_launch(&who, port, Duration::from_secs(30), || {
                let state = waiting.state::<AppState>();
                let mut launches = state.launches.lock().unwrap();
                let (child, _) = launches.get_mut(&who)?;
                match child.try_wait() {
                    Ok(Some(status)) => Some(format!("exited ({status})")),
                    _ => None,
                }
            })
        })
        .await
        .map_err(|e| format!("port wait panicked: {e}"))??;
        entry
            .url
            .unwrap_or_else(|| format!("http://localhost:{port}"))
    } else if let Some(url) = entry.url {
        url
    } else {
        return Err(format!("{name} has neither a port nor a url"));
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let main_thread_app = app.clone();
    app.run_on_main_thread(move || {
        let state = main_thread_app.state::<AppState>();
        let result = browser::open(&main_thread_app, &state.browser, url);
        let _ = tx.send(result);
    })
    .map_err(|e| format!("dispatch to main thread: {e}"))?;
    rx.recv()
        .map_err(|e| format!("main thread never replied: {e}"))?
}

#[tauri::command]
pub async fn launch_stop(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let Some((mut child, tree)) = state.launches.lock().unwrap().remove(&name) else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || {
        tree.kill();
        child.wait().map(|_| ()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("stop {name}: {e}"))?
}

/// The Servers panel's "Open log": opens `name`'s launch log
/// ([`launch_log_path`]) with the OS's handler for `.log` files. Only that
/// path, built here from the name, is ever opened.
#[tauri::command]
pub async fn launch_open_log(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let path = launch_log_path(&state.home, &name);
    tokio::task::spawn_blocking(move || {
        if !path.is_file() {
            return Err(format!("no log yet for {name}"));
        }
        let opener = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let child = omnix::process::command(opener)
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        // The opener hands the file to the OS's handler and exits. On Unix
        // its exit is reaped on a thread so it leaves no zombie; on Windows
        // dropping the handle is all there is to do.
        #[cfg(unix)]
        {
            let mut child = child;
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        #[cfg(not(unix))]
        drop(child);
        Ok(())
    })
    .await
    .map_err(|e| format!("open log: {e}"))?
}

#[cfg(test)]
mod launch_start_tests {
    use super::*;

    /// A shell running `script`: `cmd /c` on Windows, `sh -c` elsewhere.
    fn shell(script_windows: &str, script_unix: &str) -> (&'static str, Vec<String>) {
        if cfg!(windows) {
            ("cmd", vec!["/c".into(), script_windows.into()])
        } else {
            ("sh", vec!["-c".into(), script_unix.into()])
        }
    }

    #[test]
    fn the_log_holds_the_servers_stdout_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let log = launch_log_path(dir.path(), "web");
        let (exe, args) = shell(
            "echo server-out & echo server-err 1>&2",
            "echo server-out; echo server-err >&2",
        );
        let cwd = dir.path().to_str().unwrap();
        let (mut child, _tree) = spawn_launch(exe, &args, cwd, &log).unwrap();
        child.wait().unwrap();
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(
            text.contains("server-out") && text.contains("server-err"),
            "{text}"
        );
        assert_eq!(log, dir.path().join("logs").join("launch-web-d9bc91.log"));
    }

    /// The shell starts a ticker of its own and waits on it; killing the
    /// tree stops the ticker too, so the log stops growing.
    #[test]
    fn a_tree_kill_ends_the_childs_child() {
        let dir = tempfile::tempdir().unwrap();
        let log = launch_log_path(dir.path(), "ticker");
        let (exe, args) = shell(
            "ping -n 60 127.0.0.1 & echo done",
            "sh -c 'while :; do echo tick; sleep 0.2; done'; true",
        );
        let cwd = dir.path().to_str().unwrap();
        let (mut child, tree) = spawn_launch(exe, &args, cwd, &log).unwrap();
        let size = || std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let start = std::time::Instant::now();
        while size() == 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "no output");
            std::thread::sleep(Duration::from_millis(50));
        }
        tree.kill();
        child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let after_kill = size();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(size(), after_kill, "the grandchild still writes");
    }

    #[test]
    fn a_log_name_never_leaves_the_logs_folder() {
        let home = std::path::Path::new("h");
        let path = launch_log_path(home, "../x y");
        assert_eq!(path.parent(), Some(home.join("logs").as_path()));
        let file = path.file_name().unwrap().to_str().unwrap();
        assert!(
            file.starts_with("launch-___x_y-") && file.ends_with(".log") && file.len() == 24,
            "{file}"
        );
    }

    /// Names that clean to the same text keep their own logs; the hash is
    /// FNV-1a, so `dev/fake_server.py` names the same file.
    #[test]
    fn names_that_clean_alike_keep_separate_logs() {
        let home = std::path::Path::new("h");
        assert_ne!(launch_log_path(home, "a b"), launch_log_path(home, "a.b"));
        assert_eq!(
            launch_log_path(home, "web"),
            home.join("logs").join("launch-web-d9bc91.log")
        );
    }

    /// A command that exits at once fails the start in a moment, naming
    /// how it ended, instead of after the whole port wait; its log stays.
    #[test]
    fn a_command_that_exits_at_once_fails_the_wait_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = launch_log_path(dir.path(), "dies");
        let (exe, args) = shell("echo boom & exit 3", "echo boom; exit 3");
        let cwd = dir.path().to_str().unwrap();
        let (mut child, _tree) = spawn_launch(exe, &args, cwd, &log).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let start = std::time::Instant::now();
        let err = wait_for_launch("dies", port, Duration::from_secs(30), || {
            child
                .try_wait()
                .ok()
                .flatten()
                .map(|s| format!("exited ({s})"))
        })
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5), "{err}");
        assert!(
            err.starts_with("dies exited (") && err.contains("3"),
            "{err}"
        );
        assert!(std::fs::read_to_string(&log).unwrap().contains("boom"));
    }

    #[test]
    fn full_entries_carry_the_command_line_launch_config_leaves_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/launch.json"),
            r#"{"version":"0.0.1","configurations":[
                {"name":"web","runtimeExecutable":"npm","runtimeArgs":["run","dev"],"port":5173}
            ]}"#,
        )
        .unwrap();
        let entries = full_launch_entries_at(dir.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].runtime_executable.as_deref(), Some("npm"));
        assert_eq!(entries[0].runtime_args, vec!["run", "dev"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The exact keys `ui/js/api.js` invokes `send_turn` with still reach
    /// the turn by name, and the body sent on keeps the shape the server
    /// reads.
    #[test]
    fn send_turn_reads_the_pages_named_keys_into_one_turn() {
        let body = tauri::ipc::InvokeBody::Json(json!({
            "id": "s1", "text": "hi", "model": "m", "provider": "p",
            "effort": "high", "mode": "plan", "attachments": [{"name": "a.txt"}],
        }));
        let args = turn_args(&body).unwrap();
        assert_eq!(args.id, "s1");
        assert_eq!(
            serde_json::to_value(&args.turn).unwrap(),
            json!({"text": "hi", "model": "m", "provider": "p", "effort": "high",
                   "mode": "plan", "attachments": [{"name": "a.txt"}]}),
        );
    }

    #[test]
    fn a_plain_turn_sends_only_its_text() {
        let body = tauri::ipc::InvokeBody::Json(json!({
            "id": "s1", "text": "hi", "model": null, "attachments": null,
        }));
        let args = turn_args(&body).unwrap();
        assert_eq!(
            serde_json::to_value(&args.turn).unwrap(),
            json!({"text": "hi"})
        );
    }
}

/// `text` with every whitespace run beside a `.` or a `:` dropped, so
/// rustfmt's `state\n        .client()?` reads as `state.client()?`.
#[cfg(test)]
fn joined(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_whitespace() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let end = (i..chars.len())
            .find(|&j| !chars[j].is_whitespace())
            .unwrap_or(chars.len());
        let before = out.chars().last();
        let after = chars.get(end).copied();
        let glue = |c: Option<char>| matches!(c, Some('.' | ':'));
        if !glue(before) && !glue(after) {
            out.push(' ');
        }
        i = end;
    }
    out
}

/// The signatures of the sync commands in `source` whose bodies block: a
/// call to the server, a process, the filesystem, a thread, or one of the
/// helpers known to do one of those (`run_git`, `DesktopSettings::save`,
/// `quit_app`, `ensure_server`, `shutdown_spawned_server`'s `.kill()` and
/// `.wait()`). Each would run on the main thread and freeze the window for
/// as long as it blocks (`docs/omnix-desktop.md`, beside the pickers'
/// paragraph). A command is the item after its attribute, up to the first
/// line that closes a top level item. It reads text only and cannot see
/// through a call: a new helper that blocks passes until its name is added
/// to the list.
#[cfg(test)]
pub(crate) fn sync_commands_that_block(source: &str) -> Vec<String> {
    let attribute = concat!("#[tauri::", "command");
    let banned = [
        concat!("state.", "client()"),
        concat!("fs", "::"),
        concat!("std::", "fs"),
        concat!("thread::", "spawn"),
        concat!("thread::", "sleep"),
        concat!(".join", "()"),
        concat!("req", "west"),
        concat!("Tcp", "Stream"),
        concat!("Command::", "new"),
        concat!("process::", "command("),
        concat!(".save", "("),
        concat!("quit", "_app"),
        concat!("ensure", "_server"),
        concat!("run", "_git"),
        concat!(".kill", "()"),
        concat!(".wait", "()"),
        concat!("shutdown", "_spawned_server"),
        concat!("stop", "_server"),
        concat!("wait", "_for_port"),
        concat!("pick_folder", "_native"),
        concat!("pick_files", "_native"),
    ];
    let mut found = Vec::new();
    for item in source.split(attribute).skip(1) {
        let body = item.split("\n}").next().unwrap_or(item);
        let Some(signature) = body.lines().find(|l| l.contains("fn ")) else {
            continue;
        };
        let body = joined(body);
        if !signature.contains("async fn") && banned.iter().any(|b| body.contains(b)) {
            found.push(signature.trim().to_string());
        }
    }
    found
}

#[cfg(test)]
mod main_thread_tests {
    use super::sync_commands_that_block;

    #[test]
    fn no_sync_command_blocks_the_main_thread() {
        for (file, source) in [
            ("commands.rs", include_str!("commands.rs")),
            ("terminal.rs", include_str!("terminal.rs")),
            ("plugins.rs", include_str!("plugins.rs")),
        ] {
            assert_eq!(
                sync_commands_that_block(source),
                Vec::<String>::new(),
                "{file}"
            );
        }
    }

    #[test]
    fn a_planted_sync_command_that_calls_the_server_is_caught() {
        let planted = concat!(
            "#[tauri::",
            "command]\npub fn bad(state: State<AppState>) -> Value {\n    state.",
            "client().unwrap().routes()\n}\n\n#[tauri::",
            "command]\npub async fn good(state: State<'_, AppState>) {\n    state.",
            "client();\n}\n"
        );
        assert_eq!(
            sync_commands_that_block(planted),
            vec!["pub fn bad(state: State<AppState>) -> Value {"]
        );
    }

    #[test]
    fn a_planted_call_split_over_lines_as_rustfmt_writes_it_is_caught() {
        let planted = concat!(
            "#[tauri::",
            "command]\npub fn split(state: State<AppState>) -> Result<Value, String> {\n",
            "    state\n        .client()?\n        .routes()\n}\n\n#[tauri::",
            "command]\npub fn settings(state: State<AppState>) {\n    next\n        .save",
            "(&state.home);\n    std\n        ::fs",
            "::remove_file(\"x\");\n}\n\n#[tauri::",
            "command]\npub fn memory(state: State<AppState>) -> bool {\n",
            "    state.firehose.load(Ordering::SeqCst)\n}\n"
        );
        assert_eq!(
            sync_commands_that_block(planted),
            vec![
                "pub fn split(state: State<AppState>) -> Result<Value, String> {",
                "pub fn settings(state: State<AppState>) {",
            ]
        );
    }
}

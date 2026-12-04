//! `omnix-desktop`: a Tauri 2 client over `omnix serve` (`docs/omnix.md`
//! 4.12). On start it makes sure a server is running (`client::ensure_server`),
//! then exposes the session and turn commands (`commands.rs`) the plain
//! HTML/CSS/JS front end under `ui/` calls, a tray icon that mirrors the
//! mascot's state (`tray.rs`), a native notification when a session parks or
//! finishes while the window is unfocused (`events.rs`, `notify.rs`), and a
//! global shortcut that focuses the input for dictation (4.12, 4.13: the
//! desktop does not record speech itself).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod client;
mod commands;
mod deeplink;
mod desk;
mod events;
mod lifecycle;
mod navigation;
mod notify;
mod plugins;
mod state;
mod terminal;
mod tray;

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

use state::AppState;

/// `~/.omnix`, the same home every `omnix` binary and the terminal client
/// use (`apps/omnix/src/home.rs`), overridable with `OMNIX_HOME` for a
/// second profile or a test run.
fn home_dir() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("OMNIX_HOME") {
        return std::path::PathBuf::from(p);
    }
    dirs::home_dir()
        .map(|h| h.join(".omnix"))
        .expect("a home directory; set OMNIX_HOME otherwise")
}

fn main() {
    let home = home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    let launch = lifecycle::launch_from_args(lifecycle::args_lossy(), &cwd);
    // Before the log redirect, so straight to desktop.log.
    for why in &launch.refused {
        lifecycle::log_line(&home, &format!("a launch argument was refused: {why}"));
    }
    // One app per home (`lifecycle.rs`): a second launch hands its folder
    // to the first, which comes forward, and exits.
    let primary = match lifecycle::claim(&home) {
        Ok(lifecycle::Claim::Primary(primary)) => Some(primary),
        Ok(lifecycle::Claim::Secondary) => {
            if let Err(e) = lifecycle::hand_off(&home, &launch, std::time::Duration::from_secs(5)) {
                lifecycle::log_line(
                    &home,
                    &format!("the running Omnix did not take this launch: {e}"),
                );
            }
            return;
        }
        // Running without the lock would let a second app start beside
        // this one, so the app says why in its log and leaves; `claim` has
        // already let go of a lock it took.
        Err(e) => {
            let why =
                format!("Omnix did not start: the instance lock or its handoff failed: {e}\n");
            eprint!("{why}");
            if let Ok(mut log) = lifecycle::LogFile::open(
                lifecycle::logs_dir(&home).join("desktop.log"),
                lifecycle::LOG_MAX,
            ) {
                let _ = log.write(why.as_bytes());
            }
            std::process::exit(1);
        }
    };
    // A release build has no console: its output and any panic go to
    // `<home>/logs/desktop.log` (`lifecycle.rs`).
    lifecycle::install_panic_hook(lifecycle::logs_dir(&home).join("desktop.log"));
    if !cfg!(debug_assertions)
        && let Err(e) = lifecycle::log_to_file(&home)
    {
        eprintln!("the desktop log could not be opened: {e}");
    }
    let app_state = AppState::new(home.clone());
    // The updater's key is compiled in (`desk::UPDATER_PUBKEY`), its feed
    // read from `desktop.json`; with no key the plugin stays registered and
    // `check_update` refuses, saying why.
    let updater_key = (!desk::UPDATER_PUBKEY.is_empty()).then_some(desk::UPDATER_PUBKEY);
    let push_to_talk = app_state.desktop.lock().unwrap().shortcut.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(navigation::guard())
        .plugin(match updater_key {
            Some(pubkey) => tauri_plugin_updater::Builder::new().pubkey(pubkey).build(),
            None => tauri_plugin_updater::Builder::new().build(),
        })
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    // The push to talk key (`desktop.json`'s `shortcut`)
                    // focuses the window and the input; the desktop records
                    // nothing itself; Settings > Voice's test recording
                    // goes through the server (docs/omnix.md 4.13).
                    if event.state() == ShortcutState::Pressed
                        && let Some(window) = app.get_webview_window("main")
                    {
                        let _ = window.show();
                        let _ = window.set_focus();
                        let _ = app.emit_to("main", "omnix://focus-input", ());
                    }
                })
                .build(),
        )
        .manage(app_state)
        // A reload leaves the page without its link listener until it
        // boots and asks `deep_link_take` again (`lifecycle::page_loading`).
        .on_page_load(|webview, payload| {
            if webview.label() == "main"
                && matches!(payload.event(), tauri::webview::PageLoadEvent::Started)
            {
                lifecycle::page_loading(webview.app_handle());
            }
        })
        // The window menu is the page's own (`titlebar.js`: File, Edit,
        // View, Help). A native one on Windows and Linux is drawn as a second
        // bar above it, a lone "File" over the app's own File, so only
        // macOS, where the menu lives in the system bar and
        // Cmd+Q expects an item, gets a native File > Quit; it runs the same
        // shutdown as the close button, and the page's Quit reaches it
        // through the `quit` command (`desk.rs`).
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::Submenu;
                let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
                let file_menu = Submenu::with_id_and_items(app, "file", "File", true, &[&quit])?;
                app.set_menu(Menu::with_items(app, &[&file_menu])?)?;
                app.on_menu_event(|app, event| {
                    if event.id() == "quit" {
                        quit_app(app);
                    }
                });
            }
            let handle = app.handle().clone();
            if let Some(primary) = primary {
                let for_launches = handle.clone();
                // A second launch's argv: an `omnix://` link goes to
                // `deeplink::dispatch`, a plain folder to the same card. The
                // first launch's own is the page's (`deep_link_take`).
                primary.serve(move |launch| lifecycle::on_launch(&for_launches, launch));
            }
            let icon = Image::new_owned(tray::rail_icon_rgba(), 32, 32);
            // "Show mascot" toggles the small overlay panel, toggled from
            // the tray menu, that shows the pet glyph and the bubble text for
            // the newest session.
            let show_mascot =
                MenuItem::with_id(app, "show-mascot", SHOW_MASCOT, true, None::<&str>)?;
            let mascot_item = show_mascot.clone();
            // Open brings the window back (from the
            // tray too, when close hides it there), Quit runs the graceful
            // quit, and a left click on the icon opens; the menu is the
            // right click's.
            let open = MenuItem::with_id(app, "open", "Open Omnix", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let line = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&open, &show_mascot, &line, &quit])?;
            TrayIconBuilder::with_id("omnix-tray")
                .icon(icon)
                .tooltip(tray::tooltip_for(omnix::mascot::PetState::Idle))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "open" => lifecycle::show_main(app),
                    "show-mascot" => toggle_mascot(app, &mascot_item),
                    "quit" => quit_app(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        lifecycle::show_main(tray.app_handle());
                    }
                })
                .build(app)?;

            // The push to talk key `desktop.json` names, the default when
            // its spelling does not parse, so the app always has one.
            let shortcut = desk::parse_shortcut(&push_to_talk).unwrap_or_else(|_| {
                Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space)
            });
            if let Err(e) = app.global_shortcut().register(shortcut) {
                eprintln!("the push to talk shortcut {push_to_talk} could not be registered: {e}");
            }

            if let Some(window) = app.get_webview_window("main") {
                navigation::guard_frames(&window);
                #[cfg(windows)]
                taskbar_icon(&window);
                lifecycle::keep_window_place(&handle, &window);
                let state = handle.state::<AppState>();
                let window_focused = state.window_focused.clone();
                let handle_for_close = handle.clone();
                window.on_window_event(move |event| {
                    match event {
                        WindowEvent::Focused(focused) => {
                            window_focused.store(*focused, Ordering::Relaxed);
                        }
                        // Closing the main window quits the whole
                        // app. Left to Tauri's default, it would not: the
                        // `mascot-overlay` window may still be open, and
                        // an app only exits on its own once every window has
                        // closed. With Settings > General's close to tray
                        // on, the window hides instead and the tray brings
                        // it back. Either way the close itself is held: the
                        // quit exits once the server has stopped.
                        WindowEvent::CloseRequested { api, .. } => {
                            api.prevent_close();
                            let state = handle_for_close.state::<AppState>();
                            if state.desktop.lock().unwrap().close_to_tray {
                                if let Some(main) = handle_for_close.get_webview_window("main") {
                                    let _ = main.hide();
                                }
                            } else {
                                quit_app(&handle_for_close);
                            }
                        }
                        _ => {}
                    }
                });
            }

            // Connecting to `omnix serve` touches the filesystem and may
            // spawn a process, so it runs off the setup callback's thread;
            // the UI's `sessions()` call surfaces "not ready yet" until this
            // finishes (`AppState::client`).
            let home_for_thread = home;
            lifecycle::supervise(handle.clone());
            std::thread::spawn(move || match client::ensure_server(&home_for_thread) {
                Ok((_, connected, child)) => {
                    lifecycle::adopt(&handle.state::<AppState>(), connected, child);
                }
                Err(err) => {
                    eprintln!("omnix serve did not start: {err}");
                    let state = handle.state::<AppState>();
                    *state.server_error.lock().unwrap() = Some(err.to_string());
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::sessions,
            commands::session,
            commands::create_session,
            commands::send_turn,
            commands::decide,
            commands::abort,
            commands::steer,
            commands::rename_session,
            commands::fork_session,
            commands::undo_turn,
            commands::session_log,
            commands::events_stop,
            commands::compact_session,
            commands::post_shell,
            commands::set_sandbox,
            commands::delete_session,
            commands::routes,
            commands::events,
            commands::git_info,
            commands::launch_config,
            commands::pet_skin,
            tray::mascot_state,
            commands::health,
            commands::account,
            commands::pick_folder,
            commands::pick_files,
            commands::attachment,
            commands::server_status,
            commands::retry_server,
            commands::wait_session,
            commands::events_all,
            commands::browser_open,
            commands::browser_select,
            commands::browser_navigate,
            commands::browser_back,
            commands::browser_forward,
            commands::browser_reload,
            commands::browser_close,
            commands::browser_tabs,
            commands::browser_layout,
            commands::launch_start,
            commands::launch_stop,
            commands::launch_open_log,
            terminal::terminal_open,
            terminal::terminal_input,
            terminal::terminal_resize,
            terminal::terminal_close,
            terminal::terminal_events,
            plugins::plugin_request,
            plugins::plugin_asset,
            desk::settings_request,
            desk::desktop_settings,
            desk::set_desktop_settings,
            desk::quit,
            desk::quit_nonce,
            desk::app_key,
            desk::check_update,
            deeplink::deep_link_take,
            lifecycle::open_logs,
            lifecycle::set_app_life,
        ])
        .run(tauri::generate_context!())
        .expect("error while running the omnix-desktop application");
}

/// The main window's WebView2 arguments (`tauri.conf.json`): every webview
/// of one app shares a browser process, so the overlay must ask for the
/// same ones or WebView2 refuses to create it.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --force-webrtc-ip-handling-policy=disable_non_proxied_udp";

/// The tray menu item's two labels.
const SHOW_MASCOT: &str = "Show mascot";
const HIDE_MASCOT: &str = "Hide mascot";

/// "Show mascot": the overlay panel is built when
/// it is asked for and closed when it is asked again, so no second WebView2
/// runs for a panel nobody opened; the menu item names what a click does
/// next. The panel asks for the state already true once it listens
/// (`tray::mascot_state`), so a change made while it loaded is not lost.
/// The window is built on the async runtime, never in this synchronous
/// menu handler, where Tauri warns that building a webview deadlocks on
/// Windows; the handler itself only closes one.
fn toggle_mascot(app: &tauri::AppHandle, item: &MenuItem<tauri::Wry>) {
    let open = app.get_webview_window("mascot-overlay");
    match mascot_click(open.is_some(), &OVERLAY_BUILDING) {
        MascotClick::Ignore => {}
        MascotClick::Close => {
            if let Some(overlay) = open {
                let _ = overlay.destroy();
            }
            let _ = item.set_text(SHOW_MASCOT);
        }
        MascotClick::Build => {
            let _ = item.set_text(HIDE_MASCOT);
            let app = app.clone();
            let item = item.clone();
            tauri::async_runtime::spawn(async move {
                let built = tauri::WebviewWindowBuilder::new(
                    &app,
                    "mascot-overlay",
                    tauri::WebviewUrl::App("overlay.html".into()),
                )
                .title("Omnix")
                .inner_size(220.0, 140.0)
                .resizable(false)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .additional_browser_args(BROWSER_ARGS)
                .build();
                OVERLAY_BUILDING.store(false, Ordering::SeqCst);
                match built {
                    Ok(overlay) => {
                        // Closed some other way (Alt+F4): the item offers to
                        // show it.
                        let item = item.clone();
                        overlay.on_window_event(move |event| {
                            if matches!(event, WindowEvent::Destroyed) {
                                let _ = item.set_text(SHOW_MASCOT);
                            }
                        });
                        let _ = overlay.set_focus();
                    }
                    Err(err) => {
                        let _ = item.set_text(SHOW_MASCOT);
                        eprintln!("the mascot overlay could not open: {err}");
                    }
                }
            });
        }
    }
}

/// Puts the app icon on the main window as its big icon, the one the
/// Windows taskbar, Alt+Tab and the title bar at high DPI draw. Tauri sets
/// only the small one (tauri-runtime-wry 2.12's `with_window_icon`, which
/// tao sends as `ICON_SMALL` alone), so a running Omnix showed the blank
/// document glyph in the taskbar even though the executable carries the
/// rail mark. The icon is the one tauri-build embedded as resource 32512
/// (`tauri_utils::platform::WINDOWS_APP_ICON_RESOURCE_ID`); `LR_SHARED`
/// leaves it to the system, so nothing is freed here. A failure leaves the
/// window as it was.
#[cfg(windows)]
fn taskbar_icon(window: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, SendMessageW, WM_SETICON,
    };
    use windows::core::PCWSTR;

    const APP_ICON: u16 = 32512;
    let Ok(hwnd) = window.hwnd() else { return };
    // SAFETY: plain Win32 calls on handles the system owns; the resource id
    // is passed as MAKEINTRESOURCE does, an integer in the pointer's low
    // word, and the shared icon is never freed by this process.
    unsafe {
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
            return;
        };
        let Ok(icon) = LoadImageW(
            Some(HINSTANCE(module.0)),
            PCWSTR(APP_ICON as usize as *const u16),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) else {
            return;
        };
        SendMessageW(
            HWND(hwnd.0),
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(icon.0 as isize)),
        );
    }
}

/// Set from a click that starts building the overlay until the build
/// lands or fails: Tauri lists the window only once its WebView2 exists,
/// so a second click meanwhile would build a second one.
static OVERLAY_BUILDING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq)]
enum MascotClick {
    Build,
    Close,
    Ignore,
}

/// What a "Show mascot" click does: closes an open overlay, starts a build
/// (claiming `building`) when none runs, and does nothing while one does.
fn mascot_click(open: bool, building: &AtomicBool) -> MascotClick {
    if open {
        MascotClick::Close
    } else if building
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        MascotClick::Build
    } else {
        MascotClick::Ignore
    }
}

/// The one exit path the window's close button, the tray's Quit and File >
/// Quit run: the window goes at once, then, off the main thread,
/// the `omnix serve` this app spawned is asked to stop and given ten
/// seconds before it is killed (`lifecycle::stop_server`), launched servers
/// are killed, and the app exits whatever other windows (the mascot
/// overlay) are still open. A second call while one runs does nothing.
pub(crate) fn quit_app(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let mut spawned = state.spawned_server.lock().unwrap().take();
        lifecycle::stop_server(&state.home, &mut spawned);
        state.stop_launches();
        lifecycle::flush_window_place(&state);
        app.exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spawn in the app (the server it starts, `git`, `cmd`) goes
    /// through `omnix::process::command`, so none shows a console window.
    #[test]
    fn every_spawn_goes_through_the_no_window_constructor() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert_eq!(omnix::process::raw_commands(&src), Vec::<String>::new());
    }

    /// No overlay window is built at start; the
    /// one "Show mascot" builds asks for the main window's browser
    /// arguments, and only the overlay's own capability lets it listen.
    #[test]
    fn the_overlay_is_built_on_demand_with_the_main_windows_arguments() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let windows = conf["app"]["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["additionalBrowserArgs"], BROWSER_ARGS);
        // Hidden until `keep_window_place` has moved it.
        assert_eq!(windows[0]["visible"], false);
        let overlay: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/overlay.json")).unwrap();
        assert_eq!(overlay["windows"], serde_json::json!(["mascot-overlay"]));
        assert_eq!(
            overlay["permissions"],
            serde_json::json!(["core:event:allow-listen", "core:event:allow-unlisten"])
        );
    }

    /// A second click while the overlay
    /// builds does nothing; once the build lands (or fails) a click builds
    /// again, and one on an open overlay closes it.
    #[test]
    fn a_second_show_mascot_click_during_a_build_does_nothing() {
        let building = AtomicBool::new(false);
        assert_eq!(mascot_click(false, &building), MascotClick::Build);
        assert_eq!(mascot_click(false, &building), MascotClick::Ignore);
        building.store(false, Ordering::SeqCst);
        assert_eq!(mascot_click(true, &building), MascotClick::Close);
        assert_eq!(mascot_click(false, &building), MascotClick::Build);
    }
}

//! The app's own windows stay on the app's own
//! page, and a frame inside the main window loads nothing but a plugin
//! frame's own `about:srcdoc` (`docs/omnix.md` 4.17). A plugin frame that
//! navigates itself loses its bridge in `ui/js/plugins.js` either way (it
//! has no secret, and its second `load` drops it); this keeps it from
//! loading another page at all where the platform lets the app see a
//! frame's navigation, which WebView2 does.

use tauri::{Runtime, Url};

/// The windows whose webview shows the app's own page: every other
/// webview (the browser pane's child webviews) goes where its tab goes.
const APP_WINDOWS: [&str; 2] = ["main", "mascot-overlay"];

/// Whether `url` is the app's own page: `tauri://localhost` on macOS and
/// Linux, `http(s)://tauri.localhost` on Windows.
pub fn app_page(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

/// Whether a frame inside the main window may load `uri`: a plugin
/// frame's own srcdoc, and nothing else, `about:blank` included.
pub fn frame_may_load(uri: &str) -> bool {
    uri == "about:srcdoc"
}

/// The plugin that refuses any navigation of an app window off its page.
pub fn guard<R: Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("navigation-guard")
        .on_navigation(|webview, url| !APP_WINDOWS.contains(&webview.label()) || app_page(url))
        .build()
}

/// Cancels every frame navigation in `window` that `frame_may_load`
/// refuses, through WebView2's `FrameNavigationStarting`. Elsewhere the
/// platform tells the app nothing of a frame's navigation, and the host's
/// own checks stand alone.
pub fn guard_frames<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    #[cfg(windows)]
    let _ = window.with_webview(|webview| {
        use webview2_com::NavigationStartingEventHandler;
        // SAFETY: the controller and its core webview live as long as the
        // window, and the handler only reads its arguments and cancels.
        unsafe {
            let Ok(core) = webview.controller().CoreWebView2() else {
                return;
            };
            let handler = NavigationStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut uri = windows_core::PWSTR::null();
                    args.Uri(&mut uri)?;
                    if !frame_may_load(&webview2_com::take_pwstr(uri)) {
                        args.SetCancel(true)?;
                    }
                }
                Ok(())
            }));
            let mut token = 0i64;
            let _ = core.add_FrameNavigationStarting(&handler, &mut token);
        }
    });
    #[cfg(not(windows))]
    let _ = window;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_window_stays_on_the_apps_own_page() {
        for ok in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/x",
        ] {
            assert!(app_page(&Url::parse(ok).unwrap()), "{ok}");
        }
        for no in [
            "https://attacker.example/x",
            "http://127.0.0.1:8080/",
            "http://tauri.localhost.attacker.example/",
            "data:text/html,hi",
            "about:blank",
            "file:///C:/x.html",
        ] {
            assert!(!app_page(&Url::parse(no).unwrap()), "{no}");
        }
    }

    #[test]
    fn a_frame_in_the_main_window_loads_only_its_srcdoc() {
        assert!(frame_may_load("about:srcdoc"));
        for no in [
            "about:blank",
            "https://attacker.example/x",
            "data:text/html,hi",
            "blob:null/1",
            "http://tauri.localhost/",
        ] {
            assert!(!frame_may_load(no), "{no}");
        }
    }
}

//! The right column's browser pane, a web view for the user (`docs/omnix.md`
//! 4.16, 4.12). This module only manages the
//! Tauri child webview each tab is (create, switch, navigate, back,
//! forward, reload, close, reposition). The agent's browser tool
//! (`crates/omnix/src/tools/browser.rs`) drives its own sidecar, not this
//! pane.
//!
//! `Window::add_child`, the one API that creates a webview positioned
//! inside another window, is gated `all(desktop, feature = "unstable")`
//! upstream (tauri 2.12.0's `src/window/mod.rs`), so `Cargo.toml` turns on
//! the `unstable` feature for this crate to reach it.

use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager};

#[derive(Clone, Copy, Default)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

struct Tab {
    id: String,
    webview: tauri::Webview,
    url: String,
}

#[derive(Default)]
pub struct BrowserState {
    tabs: Mutex<Vec<Tab>>,
    active: Mutex<Option<String>>,
    rect: Mutex<Rect>,
    next_id: Mutex<u64>,
}

#[derive(Serialize, Clone)]
pub struct TabInfo {
    pub id: String,
    pub url: String,
}

/// Only http, https and localhost origins ever load in the pane: a
/// preview server or local testing target, the same restriction Claude
/// desktop's own browser pane documents ("for preview servers and local testing").
/// Deliberately hand rolled rather than pulling in the `url` crate as a
/// new dependency: `tauri::Url` (a re-export) is used at the call sites
/// that actually need a parsed URL to hand to `Webview::navigate`.
pub fn allowed_origin(raw: &str) -> bool {
    let rest = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    // An IPv6 host is itself colon-separated (`[::1]:9000`), so the port
    // cannot be split off with a plain `split(':')` the way a v4 host or a
    // name can: the bracketed form is unwrapped by its own `]`, not by
    // colon position, and only the un-bracketed form gets the "before the
    // first colon" treatment at all.
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".localhost")
}

fn hide(tab: &Tab) {
    // Off screen and 1x1 rather than `.hide()`: a hidden wry webview on
    // Windows has kept its own event loop running fine either way, but
    // moving it off screen is the one behaviour every backend agrees on.
    let _ = tab
        .webview
        .set_position(LogicalPosition::new(-10_000.0, -10_000.0));
    let _ = tab.webview.set_size(LogicalSize::new(1.0, 1.0));
}

fn place(tab: &Tab, rect: Rect) {
    let _ = tab
        .webview
        .set_position(LogicalPosition::new(rect.x, rect.y));
    let _ = tab
        .webview
        .set_size(LogicalSize::new(rect.w.max(1.0), rect.h.max(1.0)));
}

pub fn open(app: &AppHandle, state: &BrowserState, url: String) -> Result<TabInfo, String> {
    if !allowed_origin(&url) {
        return Err("only http, https and localhost origins are allowed".into());
    }
    let window = app
        .get_window("main")
        .ok_or_else(|| "no main window".to_string())?;
    let parsed = tauri::Url::parse(&url).map_err(|e| format!("bad url: {e}"))?;
    let id = {
        let mut next_id = state.next_id.lock().unwrap();
        *next_id += 1;
        format!("browser-tab-{}", *next_id)
    };
    let rect = *state.rect.lock().unwrap();
    let webview = window
        .add_child(
            tauri::webview::WebviewBuilder::new(id.clone(), tauri::WebviewUrl::External(parsed)),
            LogicalPosition::new(rect.x, rect.y),
            LogicalSize::new(rect.w.max(1.0), rect.h.max(1.0)),
        )
        .map_err(|e| e.to_string())?;
    let mut tabs = state.tabs.lock().unwrap();
    for other in tabs.iter() {
        hide(other);
    }
    tabs.push(Tab {
        id: id.clone(),
        webview,
        url: url.clone(),
    });
    *state.active.lock().unwrap() = Some(id.clone());
    Ok(TabInfo { id, url })
}

/// Not one of the pane's named commands, but the tab strip needs some way
/// to bring a background tab's webview back to the front; `browser_back`,
/// `_forward` and `_reload` taking no `tab` argument only makes
/// sense against a server side notion of "the active tab", so this fills
/// that gap.
pub fn select(state: &BrowserState, id: &str) -> Result<(), String> {
    let tabs = state.tabs.lock().unwrap();
    let rect = *state.rect.lock().unwrap();
    if !tabs.iter().any(|t| t.id == id) {
        return Err(format!("no such tab: {id}"));
    }
    for tab in tabs.iter() {
        if tab.id == id {
            place(tab, rect);
        } else {
            hide(tab);
        }
    }
    *state.active.lock().unwrap() = Some(id.to_string());
    Ok(())
}

pub fn navigate(state: &BrowserState, id: &str, url: String) -> Result<(), String> {
    if !allowed_origin(&url) {
        return Err("only http, https and localhost origins are allowed".into());
    }
    let parsed = tauri::Url::parse(&url).map_err(|e| format!("bad url: {e}"))?;
    let mut tabs = state.tabs.lock().unwrap();
    let tab = tabs
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or_else(|| format!("no such tab: {id}"))?;
    tab.webview.navigate(parsed).map_err(|e| e.to_string())?;
    tab.url = url;
    Ok(())
}

fn with_active<T>(
    state: &BrowserState,
    f: impl FnOnce(&Tab) -> Result<T, String>,
) -> Result<T, String> {
    let active = state
        .active
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "no active tab".to_string())?;
    let tabs = state.tabs.lock().unwrap();
    let tab = tabs
        .iter()
        .find(|t| t.id == active)
        .ok_or_else(|| "no active tab".to_string())?;
    f(tab)
}

pub fn back(state: &BrowserState) -> Result<(), String> {
    with_active(state, |tab| {
        tab.webview
            .eval("history.back()")
            .map_err(|e| e.to_string())
    })
}

pub fn forward(state: &BrowserState) -> Result<(), String> {
    with_active(state, |tab| {
        tab.webview
            .eval("history.forward()")
            .map_err(|e| e.to_string())
    })
}

pub fn reload(state: &BrowserState) -> Result<(), String> {
    with_active(state, |tab| tab.webview.reload().map_err(|e| e.to_string()))
}

pub fn close(state: &BrowserState, id: &str) -> Result<(), String> {
    let mut tabs = state.tabs.lock().unwrap();
    let index = tabs
        .iter()
        .position(|t| t.id == id)
        .ok_or_else(|| format!("no such tab: {id}"))?;
    let tab = tabs.remove(index);
    let _ = tab.webview.close();
    let mut active = state.active.lock().unwrap();
    if active.as_deref() == Some(id) {
        *active = tabs.first().map(|t| t.id.clone());
        if let Some(next) = tabs.first() {
            place(next, *state.rect.lock().unwrap());
        }
    }
    Ok(())
}

pub fn list(state: &BrowserState) -> Vec<TabInfo> {
    state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .map(|t| TabInfo {
            id: t.id.clone(),
            url: t.url.clone(),
        })
        .collect()
}

/// The right column reports its own pane rectangle on resize (`ui/js/
/// rightcol.js`'s `ResizeObserver`): the webview has no way to size itself
/// against CSS layout it never sees.
pub fn set_layout(state: &BrowserState, x: f64, y: f64, w: f64, h: f64) -> Result<(), String> {
    *state.rect.lock().unwrap() = Rect { x, y, w, h };
    let active = state.active.lock().unwrap().clone();
    if let Some(id) = active {
        let tabs = state.tabs.lock().unwrap();
        if let Some(tab) = tabs.iter().find(|t| t.id == id) {
            place(tab, Rect { x, y, w, h });
        }
    }
    Ok(())
}

/// `launch_start`'s own port wait (`commands.rs`): up to 30s, polled
/// every 200ms since a bound-but-not-yet-accepting
/// port is common in the first second of a dev server's boot.
pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let addr = format!("127.0.0.1:{port}");
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect_timeout(
            &addr.parse().expect("host:port always parses"),
            Duration::from_millis(300),
        )
        .is_ok()
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_https_localhost_origins_are_allowed() {
        assert!(allowed_origin("http://localhost:5173/app"));
        assert!(allowed_origin("https://127.0.0.1:8000"));
        assert!(allowed_origin("http://foo.localhost:3000"));
        assert!(allowed_origin("http://[::1]:9000"));
        assert!(!allowed_origin("http://example.com"));
        assert!(!allowed_origin("file:///etc/passwd"));
        assert!(!allowed_origin("javascript:alert(1)"));
        assert!(!allowed_origin("not a url"));
    }
}

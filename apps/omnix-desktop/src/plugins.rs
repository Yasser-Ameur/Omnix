//! The two commands the plugin host in the UI (`ui/js/plugins.js`) reaches
//! `omnix serve`'s `/plugins` routes through (`docs/omnix.md` "Plugins"):
//! one JSON request, and one bundle file handed back as base64 so a
//! plugin's script, style and images need no copy inside this app. Both
//! refuse any path outside `/plugins`, which keeps them to the plugin
//! routes. That is not a sandbox: a bundle runs in the same webview and
//! can call every other command itself, so it is trusted like its crate.

use serde_json::{Value, json};
use tauri::State;

use crate::commands::blocking;
use crate::state::AppState;

/// Whether `path` stays under `/plugins`: nothing but plain segments, no
/// `..`, no encoded separator, and no control character anywhere: the URL
/// parser behind reqwest drops tabs and newlines before it resolves dot
/// segments, so `.<TAB>.` would reach the server as `..`.
fn plugin_path(path: &str) -> Result<&str, String> {
    if path.chars().any(char::is_control) {
        return Err(format!("{path:?} is not a plugin route"));
    }
    let (route, _query) = path.split_once('?').unwrap_or((path, ""));
    let under = route == "/plugins" || route.starts_with("/plugins/");
    let plain = route
        .split('/')
        .all(|seg| seg != ".." && seg != "." && !seg.contains('%') && !seg.contains('\\'));
    if under && plain {
        Ok(path)
    } else {
        Err(format!("{path} is not a plugin route"))
    }
}

#[tauri::command]
pub async fn plugin_request(
    state: State<'_, AppState>,
    method: String,
    path: String,
    body: Option<Value>,
) -> Result<Value, String> {
    plugin_path(&path)?;
    blocking(&state, move |c| {
        c.plugin_request(&method, &path, body.as_ref())
    })
    .await
}

#[tauri::command]
pub async fn plugin_asset(
    state: State<'_, AppState>,
    id: String,
    file: String,
) -> Result<Value, String> {
    let path = format!("/plugins/{id}/ui/{file}");
    plugin_path(&path)?;
    let (mime, bytes) = blocking(&state, move |c| c.plugin_asset(&path)).await?;
    Ok(json!({
        "mime": mime,
        "data": omnix::tools::computer::base64_encode(&bytes),
    }))
}

#[cfg(test)]
mod tests {
    use super::plugin_path;

    #[test]
    fn only_plain_plugin_paths_pass() {
        for ok in [
            "/plugins",
            "/plugins/hello/greet?name=a/b",
            "/plugins/hello/ui/assets/icon.svg",
        ] {
            assert!(plugin_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "/sessions",
            "/pluginsx",
            "/plugins/../sessions",
            "/plugins/hello/ui/%2e%2e/x",
            "/plugins/hello/ui/..",
            "/plugins/x/.\t./sessions",
            "/plugins/x/.\n./.\r./sessions",
            "/plugins/x/ui/.\t./.\t./.\t./sessions",
            "/plugins/x\u{0}",
        ] {
            assert!(plugin_path(bad).is_err(), "{bad}");
        }
    }
}

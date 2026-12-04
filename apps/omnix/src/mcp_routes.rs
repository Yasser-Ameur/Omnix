//! Omnix as an MCP client, the server's side (`docs/omnix.md` 4.5 and 4.10):
//! the `/mcp` routes, the `mcp.status` frame on `GET /events`, `POST /trust`'s
//! `kind: "mcp"`, and what a turn on the own loop takes from the server's
//! `mcp_client::Manager` (`Sessions::mcp`): its servers attached, their tools
//! under the permission gate, their `instructions` in the system prompt, and a
//! notice for each server that cannot serve it.
//!
//! The `/mcp` routes name `omnix mcp-servers`'s verbs (`omnix mcp` is
//! already the `claude` CLI's bridge, `mcp.rs`). Every route takes
//! `?cwd=<folder>`, the server's own folder without one, since which
//! servers exist depends on the folder (`.mcp.json`, `~/.claude.json`'s
//! project entry).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use omnix::conventions::agents::Agent;
use omnix::conventions::permissions::Rules;
use omnix::mcp_client::{ApproveError, Manager, McpTools, State};
use omnix::model::{ToolHandler, ToolOutcome, ToolSpec};
use serde_json::{Value, json};

use crate::desk::Answer;
use crate::serve::ServeState;
use crate::session::Sessions;

/// Sends every server's state change to `GET /events` as `mcp.status`
/// `{cwd, name, scope, transport, state, reason?, tools}`.
pub fn boot(state: &Arc<ServeState>) {
    let sessions = state.sessions.clone();
    state
        .sessions
        .mcp()
        .on_status(Arc::new(move |cwd: &Path, status| {
            let mut data = status.to_json();
            data["cwd"] = json!(cwd.display().to_string());
            sessions.broadcast("mcp.status", data);
        }));
    // An idle folder's servers close after ten minutes unused.
    state.sessions.mcp().start_reaper();
}

/// Closes every server (the server's shutdown).
pub fn shutdown(state: &ServeState) {
    state.sessions.mcp().shutdown();
}

/// The `/mcp` routes as blocking work, since a first `GET /mcp` may start
/// servers: `GET /mcp`, `POST /mcp/{name}/reconnect`, `POST
/// /mcp/{name}/approve`.
pub fn route(
    state: &Arc<ServeState>,
    method: &str,
    segments: &[&str],
    path: &str,
) -> impl FnOnce() -> Answer + Send + 'static {
    let manager = state.sessions.mcp().clone();
    let (method, segments) = (
        method.to_string(),
        // A server's name arrives percent encoded (`git%20hub`).
        segments
            .iter()
            .map(|s| crate::serve::percent_decode(s))
            .collect::<Vec<_>>(),
    );
    let query = path.split_once('?').map(|(_, q)| q.to_string());
    let cwd = query
        .as_deref()
        .and_then(|q| {
            q.split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "cwd")
                .map(|(_, v)| crate::serve::percent_decode(v))
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| state.server_cwd.clone());
    move || {
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        local_route(
            &manager,
            &method,
            &segments,
            &cwd,
            &crate::turn::user_home(),
        )
    }
}

/// The `/mcp` routes on `manager` for `cwd` (`home` the user's home).
fn local_route(
    manager: &Manager,
    method: &str,
    segments: &[&str],
    cwd: &Path,
    home: &Path,
) -> Answer {
    if !cwd.is_dir() {
        return (400, json!({"error": "cwd is not a folder"}));
    }
    let unknown = |name: &str| {
        (
            404,
            json!({"error": format!("no MCP server `{name}` in {}", cwd.display())}),
        )
    };
    match (method, segments) {
        ("GET", ["mcp"]) => {
            let (statuses, errors) = manager.statuses(cwd, home);
            (
                200,
                json!({
                    "cwd": cwd.display().to_string(),
                    "servers": statuses.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
                    "errors": errors,
                }),
            )
        }
        ("POST", ["mcp", name, "reconnect"]) => match manager.reconnect(cwd, home, name) {
            Some(status) => (200, status.to_json()),
            None => unknown(name),
        },
        ("POST", ["mcp", name, "approve"]) => match manager.approve(cwd, home, name) {
            Ok(status) => (200, status.to_json()),
            Err(ApproveError::Unknown) => unknown(name),
            Err(ApproveError::NotProject) => (
                409,
                json!({"error": format!("`{name}` is not a project server; only a project's .mcp.json servers wait for approval")}),
            ),
            Err(ApproveError::Store(why)) => (
                500,
                json!({"error": format!("could not write the trust store: {why}")}),
            ),
        },
        _ => (404, json!({"error": "no such route"})),
    }
}

/// `POST /trust` with `kind: "mcp"`: `{root, kind, mcp_hash, trust}` trusts
/// (or stops trusting) a project's MCP servers at that hash, as
/// `POST /mcp/{name}/approve` does.
pub fn post_trust(omnix_home: &Path, body: &Value) -> Answer {
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let (Some(root), Some(hash)) = (text("root"), text("mcp_hash")) else {
        return (400, json!({"error": "root and mcp_hash are required"}));
    };
    let Some(trusted) = body.get("trust").and_then(Value::as_bool) else {
        return (400, json!({"error": "trust must be true or false"}));
    };
    match omnix::conventions::hooks::set_mcp_trust(omnix_home, root, hash, trusted) {
        Ok(at) => {
            let mut answer =
                json!({"root": root, "kind": "mcp", "mcp_hash": hash, "trusted": trusted});
            if let Some(at) = at {
                answer["at"] = json!(at);
            }
            (200, answer)
        }
        Err(e) => (
            500,
            json!({"error": format!("could not write the trust store: {e}")}),
        ),
    }
}

/// Attaches `id`'s MCP servers for a turn on the own loop: a top level
/// session gets every server of its folder; a child (`parent` set) only
/// those its agent's `tools` names as `mcp__<server>` and its parent was
/// offered (`mcp_client::child_servers`). Logs, once per session, a notice
/// for a file that did not parse (`kind: "settings"`) and for each server
/// that offers no tools (`kind: "mcp"`), then returns the system prompt's
/// MCP instructions (empty when none).
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_for_turn(
    sessions: &Sessions,
    omnix_home: &Path,
    cwd: &Path,
    home: &Path,
    id: &str,
    parent: Option<&str>,
    agent: Option<&Agent>,
    prior: &[Value],
) -> String {
    let manager = sessions.mcp();
    let allowed = parent.map(|parent| {
        omnix::mcp_client::child_servers(
            agent.and_then(|a| a.tools.as_deref()),
            &manager.offered(parent),
        )
    });
    // A turn waits at most `READY_WAIT` for the folder's servers, and its
    // Stop ends the wait; a server still starting joins a later turn.
    let stop = sessions.stop_flag(id);
    let pool = manager.attach(id, cwd, home, allowed.clone(), &|| {
        stop.load(std::sync::atomic::Ordering::Relaxed)
    });
    let dir = omnix_home.join("runs").join(id);
    let mut notices = Vec::new();
    if !pool.errors.is_empty() {
        notices.push(json!({
            "message": format!(
                "MCP config refused, so none of its servers start until the file is fixed: {}",
                pool.errors.join("; ")
            ),
            "kind": "settings",
            "notice": true,
        }));
    }
    for status in pool.statuses() {
        if allowed.as_ref().is_some_and(|a| !a.contains(&status.name)) {
            continue;
        }
        let why = status.reason.clone().unwrap_or_default();
        let message = match status.state {
            State::Connected | State::Disabled | State::Idle => continue,
            State::Connecting => format!(
                "The MCP server {} is still starting, so its tools join a later turn",
                status.name
            ),
            State::Failed => format!(
                "The MCP server {} failed, so its tools are not offered: {why}",
                status.name
            ),
            State::NeedsAuth => format!(
                "The MCP server {} needs authentication, so its tools are not offered: {why}",
                status.name
            ),
            State::PendingApproval => format!(
                "The project's MCP server {} is not started until you approve it (Settings, MCP servers, or omnix mcp-servers approve {})",
                status.name, status.name
            ),
            State::Unsupported => format!("The MCP server {} is not started: {why}", status.name),
        };
        notices.push(json!({"message": message, "kind": "mcp", "notice": true}));
    }
    for data in notices {
        let logged = prior.iter().any(|i| {
            i["item"] == "error"
                && i["data"]["kind"] == data["kind"]
                && i["data"]["message"] == data["message"]
        });
        if !logged {
            crate::turn::record(&dir, sessions, id, "error", data);
        }
    }
    manager.instructions(id)
}

/// `id`'s MCP tools for its stack, under the same gate as every other tool
/// (`turn.rs`'s `assemble_tools`): the session's Stop cancels a call, a
/// result past the token cap is kept under `runs/<id>/mcp-output`, and a
/// notice lands on the session's log. No tools when it never attached.
pub(crate) fn session_tools(sessions: &Sessions, id: &str, omnix_home: &Path) -> SessionMcp {
    let Some(tools) = sessions.mcp().tools(id) else {
        return SessionMcp(None);
    };
    let dir = omnix_home.join("runs").join(id);
    let (to, sessions_to, id_to) = (dir.clone(), sessions.clone(), id.to_string());
    SessionMcp(Some(
        tools
            .with_stop(sessions.stop_flag(id))
            .with_spill(dir.join("mcp-output"))
            .with_notice(Arc::new(move |data| {
                crate::turn::record(&to, &sessions_to, &id_to, "error", data)
            })),
    ))
}

/// `rules` told what `id`'s MCP tools need: the readers and destructive
/// tools their servers annotate (`Rules::with_mcp_hints`) and the plain
/// names of sha1 suffixed ones (`Rules::with_mcp_aliases`).
pub(crate) fn govern(rules: Rules, sessions: &Sessions, id: &str) -> Rules {
    match sessions.mcp().tools(id) {
        Some(tools) => with_tools(rules, &tools),
        None => rules,
    }
}

fn with_tools(rules: Rules, tools: &McpTools) -> Rules {
    let (readers, destructive) = tools.hints();
    rules
        .with_mcp_hints(readers, destructive)
        .with_mcp_aliases(tools.aliases())
}

/// A manager for one `omnix run`: its servers start for the run and close
/// with it; a project server the user has not trusted never starts, and
/// each says so in one line on stderr.
pub(crate) fn for_run(
    omnix_home: &Path,
    cwd: &Path,
    home: &Path,
    run_dir: &Path,
) -> (Manager, SessionMcp) {
    let manager = Manager::new(omnix_home);
    let pool = manager.attach("run", cwd, home, None, &|| false);
    for status in pool.statuses() {
        if status.state == State::PendingApproval {
            eprintln!(
                "omnix run: the project's MCP server {} is not started: approve it first (omnix mcp-servers approve {})",
                status.name, status.name
            );
        }
    }
    let tools = manager
        .tools("run")
        .map(|t| t.with_spill(run_dir.join("mcp-output")));
    (manager, SessionMcp(tools))
}

/// `/mcp<suffix>`, with `?cwd=` when one is given, percent encoded.
pub(crate) fn path(suffix: &str, cwd: Option<&str>) -> String {
    let encoded = cwd.map(|cwd| {
        cwd.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    });
    match encoded {
        Some(cwd) => format!("/mcp{suffix}?cwd={cwd}"),
        None => format!("/mcp{suffix}"),
    }
}

/// `GET /mcp`'s answer as the table `/mcp` and `omnix mcp-servers list`
/// print: name, scope, transport, state, tool count, then the reason.
pub(crate) fn table(body: &Value) -> String {
    let servers = body["servers"].as_array().cloned().unwrap_or_default();
    let mut lines = Vec::new();
    for error in body["errors"].as_array().into_iter().flatten() {
        lines.push(format!("refused: {}", error.as_str().unwrap_or_default()));
    }
    if servers.is_empty() {
        lines.push("No MCP servers are configured for this folder.".to_string());
        return lines.join("\n");
    }
    let rows: Vec<[String; 5]> = servers
        .iter()
        .map(|s| {
            let text = |k: &str| s[k].as_str().unwrap_or_default().to_string();
            [
                text("name"),
                text("scope"),
                text("transport"),
                text("state").replace('_', " "),
                s["tools"].as_u64().unwrap_or(0).to_string(),
            ]
        })
        .collect();
    let head = ["name", "scope", "transport", "state", "tools"];
    let widths: Vec<usize> = (0..5)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([head[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: [&str; 5]| {
        cells
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    lines.push(line(head));
    for (row, server) in rows.iter().zip(&servers) {
        lines.push(line([&row[0], &row[1], &row[2], &row[3], &row[4]]));
        if let Some(reason) = server["reason"].as_str() {
            lines.push(format!("  {reason}"));
        }
    }
    lines.push(
        "MCP servers run as you, outside the session's sandbox. OAuth is not supported yet."
            .to_string(),
    );
    lines.join("\n")
}

/// `omnix mcp-servers list|reconnect <name>|approve <name>` for the
/// current folder: a running `omnix serve` answers when one does, so its
/// own servers are the ones listed, reconnected or started; else this
/// process asks the servers itself (a reconnect then only reports whether
/// the server starts). Exit 0, or 1 on a refusal.
pub(crate) fn cli(omnix_home: &Path, verb: &str, name: Option<&str>) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let cwd_text = cwd.display().to_string();
    if let Ok(cfg) = crate::config::Config::load(omnix_home) {
        omnix::conventions::mcp::set_remote_env_allow(cfg.tools.mcp_env_allow);
    }
    let suffix = match (verb, name) {
        ("list", _) => String::new(),
        (verb, Some(name)) => format!("/{name}/{verb}"),
        _ => anyhow::bail!("{verb} needs a server name"),
    };
    let method = if verb == "list" { "GET" } else { "POST" };
    let served = crate::tui::client::read_serve_info(omnix_home)
        .ok()
        .flatten()
        .map(|info| crate::tui::client::Client::new(&info))
        .and_then(|client| client.mcp(method, &path(&suffix, Some(&cwd_text))).ok());
    let (status, body) = match served {
        Some(answer) => answer,
        None => {
            let manager = Manager::new(omnix_home);
            let home = crate::turn::user_home();
            let segments: Vec<&str> = std::iter::once("mcp")
                .chain(suffix.split('/').filter(|s| !s.is_empty()))
                .collect();
            let answer = local_route(&manager, method, &segments, &cwd, &home);
            manager.shutdown();
            answer
        }
    };
    match (status, verb) {
        (200, "list") => println!("{}", table(&body)),
        (200, _) => println!("{}", table(&json!({"servers": [body]}))),
        _ => {
            eprintln!(
                "omnix mcp-servers {verb}: {}",
                body["error"].as_str().unwrap_or("the request failed")
            );
            return Ok(1);
        }
    }
    Ok(0)
}

/// A session's MCP tools, or none when it never attached.
pub(crate) struct SessionMcp(Option<McpTools>);

impl SessionMcp {
    /// `tool` of the session's MCP server `server` (an `mcp_tool`
    /// hook): its text and whether it is an error, or why it
    /// could not be called; a session whose servers never attached has
    /// none.
    pub(crate) fn call_server_tool(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        limit: std::time::Duration,
    ) -> Result<(String, bool), String> {
        match &self.0 {
            Some(tools) => tools.call_server_tool(server, tool, args, Some(limit)),
            None => Err(format!(
                "the session has no MCP server `{server}` connected (its servers attach on an own loop turn)"
            )),
        }
    }

    /// [`govern`] for these tools.
    pub(crate) fn govern(&self, rules: Rules) -> Rules {
        match &self.0 {
            Some(tools) => with_tools(rules, tools),
            None => rules,
        }
    }
}

impl ToolHandler for SessionMcp {
    fn specs(&self) -> Vec<ToolSpec> {
        self.0.as_ref().map(McpTools::specs).unwrap_or_default()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        match &self.0 {
            Some(tools) => tools.call(name, args),
            None => ToolOutcome::Denied(format!("unknown tool `{name}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_each_server_its_state_and_reason_and_the_sandbox_line() {
        let body = json!({"servers": [
            {"name": "fake", "scope": "project", "transport": "stdio", "state": "pending_approval", "tools": 0, "reason": "Approve it"},
            {"name": "github", "scope": "user", "transport": "http", "state": "connected", "tools": 12},
        ], "errors": []});
        let text = table(&body);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "name    scope    transport  state             tools"
        );
        assert_eq!(lines[1], "fake    project  stdio      pending approval  0");
        assert_eq!(lines[2], "  Approve it");
        assert_eq!(lines[3], "github  user     http       connected         12");
        assert!(lines[4].contains("outside the session's sandbox") && lines[4].contains("OAuth"));
        assert_eq!(
            table(&json!({"servers": []})),
            "No MCP servers are configured for this folder."
        );
    }

    /// A route's segment is percent decoded, and a `%`
    /// before a multibyte character is kept as written, never a panic.
    #[test]
    fn percent_decoding_takes_a_name_and_keeps_a_stray_percent() {
        assert_eq!(crate::serve::percent_decode("git%20hub"), "git hub");
        assert_eq!(crate::serve::percent_decode("%a\u{e9}"), "%a\u{e9}");
        assert_eq!(crate::serve::percent_decode("50%"), "50%");
        // Two hex digits only: `from_str_radix` alone reads `+1` as 1.
        // (the `+` then reads as a space, as a query's does).
        assert_eq!(crate::serve::percent_decode("%+1"), "% 1");
    }

    #[test]
    fn a_cwd_is_percent_encoded_into_the_path() {
        assert_eq!(path("", None), "/mcp");
        assert_eq!(
            path("/fake/approve", Some("C:/a b")),
            "/mcp/fake/approve?cwd=C%3A%2Fa%20b"
        );
    }
}

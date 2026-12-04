//! Mods (`docs/omnix.md` 4.18): the server's mods routes and the
//! calls on `$` only a server can answer.
//!
//! - `GET /mods`: every mod, loaded or not, as `ModInfo` rows.
//! - `POST /mods/{name}/enable|disable|reload`.
//! - `POST /sessions/{id}/command {name, args}`: a mod's slash command,
//!   answered `{text}`, which the client draws as a local notice line and
//!   which is never logged.
//!
//! `ServeOps` answers `events::HOST_OPS` with the server's sessions, on the
//! worker thread the mods engine runs each one on.

#![cfg_attr(not(feature = "mods"), allow(dead_code))]

use std::sync::{Arc, OnceLock, Weak};

use serde_json::{Value, json};

use crate::serve::ServeState;

/// A route of this module, `None` for every other.
#[cfg(feature = "mods")]
pub(crate) async fn route(
    state: &Arc<ServeState>,
    method: &str,
    segments: &[&str],
    body: &[u8],
) -> Option<(u16, Value)> {
    let mods = matches!(
        segments,
        ["mods"]
            | ["mods", _, "enable" | "disable" | "reload"]
            | ["mods", _, "ui", "press" | "input" | "select" | "close"]
            | ["mods", "clients", _, "columns"]
    );
    let command = method == "POST" && matches!(segments, ["sessions", _, "command"]);
    if !mods && !command {
        return None;
    }
    let Some(host) = omnix::mods::for_home(&state.home) else {
        return Some((404, json!({"error": "this server loads no mods"})));
    };
    let (state, body) = (state.clone(), body.to_vec());
    let (method, segments): (String, Vec<String>) = (
        method.to_string(),
        segments.iter().map(|s| s.to_string()).collect(),
    );
    // Each waits on the mods thread, never on the async runtime.
    let answer = tokio::task::spawn_blocking(move || {
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        match (method.as_str(), segments.as_slice()) {
            ("GET", ["mods"]) => (200, json!({"mods": host.mods()})),
            ("POST", ["mods", name, verb @ ("enable" | "disable")]) => {
                match host.set_enabled(name, *verb == "enable") {
                    Some(info) => (200, json!(info)),
                    None => (404, json!({"error": format!("no mod named {name}")})),
                }
            }
            ("POST", ["mods", name, "reload"]) => match host.reload(name) {
                Ok(()) => (
                    200,
                    json!(host.mods().into_iter().find(|m| m.name == *name)),
                ),
                Err(reason) => (404, json!({"error": reason})),
            },
            ("POST", ["sessions", id, "command"]) => command_route(&state, &host, id, &body),
            ("POST", ["mods", "clients", id, "columns"]) => {
                let columns = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|b| b["columns"].as_u64())
                    .filter(|c| (1..=10_000).contains(c));
                match (id.parse::<u64>(), columns) {
                    (Ok(id), Some(columns)) if host.ui_resize(id, columns) => (200, json!({})),
                    (Ok(_), Some(_)) => (404, json!({"error": "no such client"})),
                    _ => (400, json!({"error": "columns is required (1 to 10000)"})),
                }
            }
            ("POST", ["mods", name, "ui", kind]) => {
                let Ok(body) = serde_json::from_slice::<Value>(&body) else {
                    return (400, json!({"error": "bad json"}));
                };
                match host.ui_event(name, kind, body) {
                    Ok(_) => (200, json!({})),
                    Err((status, reason)) => (status, json!({"error": reason})),
                }
            }
            _ => (405, json!({"error": "method not allowed"})),
        }
    })
    .await
    .unwrap_or((500, json!({"error": "the mods route failed"})));
    Some(answer)
}

/// Without the `mods` feature there are no mods routes.
#[cfg(not(feature = "mods"))]
pub(crate) async fn route(
    _state: &Arc<ServeState>,
    _method: &str,
    _segments: &[&str],
    _body: &[u8],
) -> Option<(u16, Value)> {
    None
}

/// `POST /sessions/{id}/command {name, args}` through every mod's
/// `command.run` hook.
#[cfg(feature = "mods")]
fn command_route(
    state: &ServeState,
    host: &omnix::mods::Host,
    id: &str,
    body: &[u8],
) -> (u16, Value) {
    if !session_exists(state, id) {
        return (404, json!({"error": "no such session"}));
    }
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return (400, json!({"error": "bad json"}));
    };
    let Some(name) = body["name"].as_str().map(|n| n.trim_start_matches('/')) else {
        return (400, json!({"error": "name is required"}));
    };
    let args = body["args"].as_str().unwrap_or_default();
    let cwd = session_cwd(state, id);
    // The client says what it is: a terminal its width.
    let surface = match body["surface"].as_str() {
        Some("terminal") => "terminal",
        _ => "desktop",
    };
    let columns = body["columns"]
        .as_u64()
        .filter(|c| (1..=10_000).contains(c));
    match host.command_run_from(
        &omnix::mods::Scope::session(id, cwd),
        name,
        args,
        surface,
        columns,
    ) {
        Ok(text) => (200, json!({"text": text})),
        Err(reason) => (400, json!({"error": reason})),
    }
}

/// Whether `id` is a live session of this server.
fn session_exists(state: &ServeState, id: &str) -> bool {
    crate::ids::is_run_id(id)
        && !state.sessions.is_deleted(id)
        && state
            .home
            .join("runs")
            .join(id)
            .join(omnix::log::FILE_NAME)
            .is_file()
}

/// The folder session `id` runs in.
fn session_cwd(state: &ServeState, id: &str) -> std::path::PathBuf {
    let items = omnix::log::read(&state.home.join("runs").join(id)).unwrap_or_default();
    crate::turn::session_settings(&items, &state.server_cwd).0
}

/// The server's answers to the calls on `$` only it can make, set up
/// before the server's state exists and bound to it once it does.
#[derive(Default)]
pub(crate) struct ServeOps {
    state: OnceLock<Weak<ServeState>>,
}

impl ServeOps {
    /// Binds the server's state; the first call takes.
    pub(crate) fn bind(&self, state: &Arc<ServeState>) {
        let _ = self.state.set(Arc::downgrade(state));
    }
}

/// How long `$.prompt.submit` waits for the session to go idle.
const SUBMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

#[cfg(feature = "mods")]
impl omnix::mods::Ops for ServeOps {
    fn call(&self, op: &str, e: &Value, scope: &omnix::mods::Scope) -> Result<Value, String> {
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or("the server is not up yet")?;
        // Only `model.complete`, `settings.read` and `process.run` reach
        // here without a session; the engine refused the `session` noun.
        let id = scope.session.clone();
        let cwd = scope
            .cwd
            .clone()
            .unwrap_or_else(|| state.server_cwd.clone());
        let session = || {
            id.clone()
                .filter(|id| session_exists(&state, id))
                .ok_or_else(|| {
                    format!("$.{op}: a server wide dispatch (a timer) belongs to no session")
                })
        };
        let ctx = |id: String| crate::turn::BridgeToolContext {
            home: state.home.clone(),
            id,
            router: state.router.clone(),
            providers: state.providers.clone(),
            prices: state.prices.clone(),
            sessions: state.sessions.clone(),
            server_cwd: state.server_cwd.clone(),
            brain_workspace: state.cfg.brain.workspace.clone(),
        };
        match op {
            "session.root" => Ok(json!(repo_root(&cwd).to_string_lossy())),
            "session.model" | "session.turns" | "session.messages" | "session.usage" => {
                let items = omnix::log::read(&state.home.join("runs").join(session()?))
                    .map_err(|e| format!("$.{op}: the session's log could not be read: {e}"))?;
                Ok(read_session(op, &items))
            }
            "tool.list" => crate::turn::mod_tool_list(&ctx(session()?)),
            "tool.call" => crate::turn::mod_tool_call(&ctx(session()?), e),
            "tool.check" => tool_check(&state, scope, &cwd, e),
            "agent.spawn" => crate::turn::mod_agent_spawn(&ctx(session()?), e),
            "agent.list" => Ok(crate::turn::mod_agent_list(&ctx(session()?))),
            "turn.abort" => {
                let id = session()?;
                let asked = e["turnId"].as_str().unwrap_or_default();
                match state.sessions.turn_id(&id) {
                    Some(running) if running == asked && state.sessions.is_running(&id) => {
                        crate::serve::abort_turn(&state, &id);
                        Ok(Value::Null)
                    }
                    running => Err(format!(
                        "$.turn.abort: {asked} is not the running turn ({})",
                        running.unwrap_or_else(|| "none".into())
                    )),
                }
            }
            "prompt.submit" => prompt_submit(&state, &session()?, e),
            "model.complete" => model_complete(&state, id.as_deref(), e),
            "settings.read" => settings_read(&cwd, e),
            "process.run" => {
                // The session's sandbox; a dispatch with no session (a
                // timer's) runs read only.
                let policy = match id.as_deref() {
                    Some(id) => state.sessions.sandbox_policy(id, &cwd),
                    None => read_only(&state, &cwd),
                };
                omnix::mods::process_run(
                    e,
                    &omnix::mods::ProcessRun {
                        cwd: &cwd,
                        session: id.as_deref(),
                        policy: &policy,
                        home: &crate::turn::user_home(),
                        stop: id.as_deref().map(|id| state.sessions.stop_flag(id)),
                    },
                )
            }
            other => Err(format!("$.{other} is not answered by this server")),
        }
    }
}

/// The read only sandbox a timer's `$.process.run` runs under, with the
/// server's token files hidden as a session's are.
fn read_only(state: &ServeState, cwd: &std::path::Path) -> omnix::tools::sandbox::Policy {
    omnix::tools::sandbox::Policy {
        mode: omnix::tools::sandbox::Mode::ReadOnly,
        root: cwd.to_path_buf(),
        temp: state.home.join("mods").join("tmp"),
        deny_read: Vec::new(),
        hidden: vec![
            state.home.join(crate::serve::BOOT_FILE),
            state.home.join(omnix::tools::sandbox::DESKTOP_HANDOFF_FILE),
            std::env::temp_dir().join("omnix-mcp"),
        ],
        omnix_home: Some(state.home.clone()),
    }
}

/// `$.model.complete`'s calls per mod in the last minute.
static COMPLETIONS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
    >,
> = std::sync::LazyLock::new(Default::default);

/// How many `$.model.complete` calls a mod makes a minute.
const COMPLETIONS_A_MINUTE: usize = 10;

/// `maxTokens` when a call names none, and the most it may name.
const COMPLETION_TOKENS: u64 = 1024;
const COMPLETION_TOKENS_MAX: u64 = 8192;

/// Whether mod `name` may make another `$.model.complete` call now; one
/// that may is counted.
fn completion_allowed(name: &str) -> bool {
    let now = std::time::Instant::now();
    let mut calls = COMPLETIONS.lock().unwrap_or_else(|p| p.into_inner());
    let mine = calls.entry(name.to_string()).or_default();
    while mine
        .front()
        .is_some_and(|t| now.duration_since(*t) >= std::time::Duration::from_secs(60))
    {
        mine.pop_front();
    }
    if mine.len() >= COMPLETIONS_A_MINUTE {
        return false;
    }
    mine.push_back(now);
    true
}

/// The repository `cwd` is in (the nearest folder above it holding
/// `.git`), else `cwd`.
fn repo_root(cwd: &std::path::Path) -> std::path::PathBuf {
    cwd.ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// `session.model`, `session.turns`, `session.messages` and
/// `session.usage` off the session's log.
fn read_session(op: &str, items: &[Value]) -> Value {
    match op {
        "session.model" => items
            .iter()
            .rev()
            .find_map(|i| i["data"]["model"].as_str())
            .map_or(Value::Null, |m| json!(m)),
        "session.turns" => json!(
            items
                .iter()
                .filter(|i| i["item"] == "user" && i["data"]["steer"] != json!(true))
                .count()
        ),
        "session.messages" => {
            let rows: Vec<Value> = crate::turn::rebuild_messages(items)
                .into_iter()
                .map(|m| {
                    let mut text = String::new();
                    let mut uses = Vec::new();
                    for block in &m.content {
                        match block {
                            omnix::model::Block::Text { text: t } => text.push_str(t),
                            omnix::model::Block::ToolUse { name, input, .. } => uses.push(json!({
                                "tool": omnix::conventions::permissions::claude_name(name),
                                "input": input,
                            })),
                            _ => {}
                        }
                    }
                    let role = match m.role {
                        omnix::model::Role::Assistant => "assistant",
                        _ => "user",
                    };
                    json!({"role": role, "text": text, "toolUses": uses})
                })
                .collect();
            let skip = rows.len().saturating_sub(4096);
            json!(rows[skip..])
        }
        _ => {
            let mut usage = json!({"input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "reasoning": 0, "cost_usd": null});
            let mut cost: Option<f64> = None;
            for item in items.iter().filter(|i| i["item"] == "usage") {
                for key in ["input", "output", "cache_read", "cache_write", "reasoning"] {
                    let add = item["data"][key].as_u64().unwrap_or(0);
                    usage[key] = json!(usage[key].as_u64().unwrap_or(0) + add);
                }
                if let Some(c) = item["data"]["cost_usd"].as_f64() {
                    cost = Some(cost.unwrap_or(0.0) + c);
                }
            }
            if let Some(c) = cost {
                usage["cost_usd"] = json!(c);
            }
            usage
        }
    }
}

/// `$.tool.check({tool, input})`: the settings' rules, then every mod's
/// `tool.check` hook but the caller's; `{decision, reason?}`.
#[cfg(feature = "mods")]
fn tool_check(
    state: &ServeState,
    scope: &omnix::mods::Scope,
    cwd: &std::path::Path,
    e: &Value,
) -> Result<Value, String> {
    use omnix::conventions::permissions::{Decision, Rules};
    let tool = e["tool"].as_str().ok_or("$.tool.check needs a tool")?;
    let mut call = e["input"].as_object().cloned().unwrap_or_default();
    call.insert("tool".into(), json!(tool));
    let (name, args) = omnix::mods::tools::omnix_call(&Value::Object(call))?;
    let settings = omnix::conventions::settings::load(cwd, &crate::turn::user_home());
    let rules = Rules::from_settings(&settings.permissions);
    let core = rules.decide(&name, &args, cwd);
    let reads = rules.reads(&name, &args);
    let judged = match omnix::mods::for_home(&state.home) {
        Some(host) => omnix::mods::tools::judge(
            &omnix::mods::Link {
                host,
                scope: scope.clone(),
            },
            cwd,
            &name,
            &args,
            core,
            reads,
        ),
        None => omnix::mods::tools::Judged {
            decision: core,
            person: false,
            reason: None,
        },
    };
    Ok(match judged.decision {
        Decision::Allow => json!({"decision": "allow"}),
        // A person ask as the hook gave it: its `decider` and
        // the mod's own reason, never the internal approval id.
        Decision::Ask(_) if judged.person => {
            json!({"decision": "ask", "decider": "person", "reason": judged.reason})
        }
        Decision::Ask(reason) => json!({"decision": "ask", "reason": reason}),
        Decision::Deny(reason) => json!({"decision": "deny", "reason": reason}),
    })
}

/// `$.prompt.submit({text})`: a turn of its own once the session is idle,
/// answered `{turnId}` when it starts.
fn prompt_submit(state: &Arc<ServeState>, id: &str, e: &Value) -> Result<Value, String> {
    let text = e["text"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .ok_or("$.prompt.submit needs a text")?;
    let until = std::time::Instant::now() + SUBMIT_WAIT;
    loop {
        // Its `user` item says a mod started it, so it
        // never reads as a person's turn (`loops.rs`'s wake bound).
        match crate::serve::start_turn_marked(
            state,
            id,
            text.to_string(),
            omnix::plugin::TurnOptions::default(),
            Vec::new(),
            None,
            &crate::remote::Principal::Loopback,
            json!({"origin": "mod"}),
        ) {
            Ok(turn) => return Ok(json!({"turnId": turn})),
            Err((409, _)) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err((_, reason)) => {
                return Err(format!(
                    "$.prompt.submit: {}",
                    reason.unwrap_or_else(|| "the turn did not start".into())
                ));
            }
        }
    }
}

/// `$.model.complete({prompt, system?, maxTokens?, model?})` on the
/// `classify` route's cheapest API candidate (`conventions::auto`), no
/// tools, no history: `{isAnswered, text?, usage?, reason?}`. `maxTokens`
/// is 1,024 unless named and 8,192 at most; a mod makes ten calls a
/// minute; a call whose worst case (the prompt's bytes over four in, every
/// token out) would pass the session route's `budget_usd` is refused, as is
/// a model with no price; each answered call is logged to the session as a
/// `usage` item `{..., cost_usd, kind: "mod", mod, model}`, so it counts in
/// the session's spend.
fn model_complete(state: &ServeState, session: Option<&str>, e: &Value) -> Result<Value, String> {
    use omnix::model::{Block, Message, Request, Role};
    let name = e["__mod"].as_str().unwrap_or("a mod").to_string();
    let prompt = e["prompt"]
        .as_str()
        .ok_or("$.model.complete needs a prompt")?;
    let system = e["system"].as_str().unwrap_or_default();
    let max_tokens = e["maxTokens"]
        .as_u64()
        .unwrap_or(COMPLETION_TOKENS)
        .clamp(1, COMPLETION_TOKENS_MAX);
    let candidates = {
        let router = state.router.lock().unwrap_or_else(|p| p.into_inner());
        omnix::conventions::auto::candidates(&router, &state.prices, "default")
    };
    let hint = e["model"].as_str();
    let available: Vec<_> = candidates
        .into_iter()
        .filter(|c| state.providers.contains_key(&c.provider))
        .collect();
    let picked = hint
        .and_then(|h| available.iter().find(|c| c.model == h))
        .or_else(|| available.first());
    let Some(candidate) = picked else {
        return Ok(
            json!({"isAnswered": false, "reason": "api-error", "error": "no candidate answers model.complete"}),
        );
    };
    let price = state.prices.get(&candidate.model);
    let Some(price) = price else {
        return Err(format!(
            "$.model.complete: {} has no price, so its spend could not be counted",
            candidate.model
        ));
    };
    // A model call belongs to a session's dispatch, whose spend it joins; a
    // timer's has none to count against.
    let Some(session) = session else {
        return Err(
            "$.model.complete: a server wide dispatch (a timer) has no session to count the spend against; call it from a session's hook"
                .into(),
        );
    };
    let items = omnix::log::read(&state.home.join("runs").join(session)).unwrap_or_default();
    let spent: f64 = items
        .iter()
        .filter(|i| i["item"] == "usage")
        .filter_map(|i| i["data"]["cost_usd"].as_f64())
        .sum();
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default");
    let budget = state
        .cfg
        .routes
        .get(capability)
        .or_else(|| state.cfg.routes.get("default"))
        .map_or(0.0, |r| r.budget_usd);
    let worst = (((prompt.len() + system.len()) / 4) as f64 * price.input
        + max_tokens as f64 * price.output)
        / 1_000_000.0;
    if budget > 0.0 && spent + worst > budget {
        return Err(format!(
            "$.model.complete: this call could cost ${worst:.4}, and with the session's ${spent:.4} so far that passes its ${budget:.2} budget"
        ));
    }
    if !completion_allowed(&name) {
        return Err(format!(
            "$.model.complete: {name} made {COMPLETIONS_A_MINUTE} calls in the last minute"
        ));
    }
    let request = Request {
        model: candidate.model.clone(),
        system: system.to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![Block::Text {
                text: prompt.to_string(),
            }],
        }],
        max_output_tokens: Some(max_tokens as u32),
        max_budget_usd: budget,
        ..Default::default()
    };
    match state.providers[&candidate.provider].complete(&request) {
        Ok(response) => {
            let cost = omnix::prices::cost(&response.usage, Some(price));
            {
                let id = session;
                let mut item = serde_json::to_value(response.usage).unwrap_or(json!({}));
                item["cost_usd"] = json!(cost);
                item["kind"] = json!("mod");
                item["mod"] = json!(name);
                item["model"] = json!(candidate.model);
                crate::turn::record(
                    &state.home.join("runs").join(id),
                    &state.sessions,
                    id,
                    "usage",
                    item,
                );
            }
            let text: String = response
                .message
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            Ok(if text.is_empty() {
                json!({"isAnswered": false, "reason": "empty-reply"})
            } else {
                json!({"isAnswered": true, "text": text, "usage": response.usage, "model": candidate.model})
            })
        }
        Err(err) => {
            Ok(json!({"isAnswered": false, "reason": "api-error", "error": format!("{err:#}")}))
        }
    }
}

/// `$.settings.read({source?})`: one settings file as held (`user`,
/// `project` or `local`), or the three merged, later keys winning. Never
/// `~/.claude.json` and never a credential file.
fn settings_read(cwd: &std::path::Path, e: &Value) -> Result<Value, String> {
    let source = e["source"].as_str();
    if let Some(s) = source
        && !["user", "project", "local"].contains(&s)
    {
        return Err(format!(
            "$.settings.read: {s} is not a source (user, project or local)"
        ));
    }
    let home = crate::turn::user_home();
    let mut merged = serde_json::Map::new();
    for (path, scope) in omnix::conventions::settings::files(cwd, &home, std::path::Path::new("")) {
        if scope == "managed" || source.is_some_and(|s| s != scope) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&text) {
            merged.extend(fields);
        }
    }
    Ok(Value::Object(merged))
}

/// A `GET /events` client of the mods: connected with its
/// surface and width, its snapshot of `mod.*` frames taken, and gone from
/// the engine's clients when dropped.
pub(crate) struct Client {
    #[cfg(feature = "mods")]
    host: Option<Arc<omnix::mods::Host>>,
    #[cfg(feature = "mods")]
    id: u64,
    /// The frames the client starts from.
    pub(crate) snapshot: Vec<Value>,
}

impl Client {
    /// A client that takes no mod frames (a paired phone).
    pub(crate) fn none() -> Client {
        Client {
            #[cfg(feature = "mods")]
            host: None,
            #[cfg(feature = "mods")]
            id: 0,
            snapshot: Vec::new(),
        }
    }

    #[cfg(feature = "mods")]
    pub(crate) async fn connect(
        state: &Arc<ServeState>,
        surface: &str,
        columns: Option<u64>,
    ) -> Client {
        let Some(host) = omnix::mods::for_home(&state.home) else {
            return Client {
                host: None,
                id: 0,
                snapshot: Vec::new(),
            };
        };
        let (h, surface) = (host.clone(), surface.to_string());
        let (id, snapshot) = tokio::task::spawn_blocking(move || h.ui_connect(&surface, columns))
            .await
            .unwrap_or_default();
        Client {
            host: Some(host),
            id,
            snapshot,
        }
    }

    #[cfg(not(feature = "mods"))]
    pub(crate) async fn connect(
        _state: &Arc<ServeState>,
        _surface: &str,
        _columns: Option<u64>,
    ) -> Client {
        Client {
            snapshot: Vec::new(),
        }
    }
}

impl Client {
    /// Whether `frame` goes to this client (its surface, its width, or it
    /// alone).
    #[cfg(feature = "mods")]
    pub(crate) fn wants(&self, frame: &Value) -> bool {
        self.host
            .as_ref()
            .is_some_and(|h| h.frame_is_for(self.id, frame))
    }

    #[cfg(not(feature = "mods"))]
    pub(crate) fn wants(&self, _frame: &Value) -> bool {
        false
    }

    /// The frames this client starts again from, after its stream lagged.
    #[cfg(feature = "mods")]
    pub(crate) async fn again(&self) -> Vec<Value> {
        let Some(host) = self.host.clone() else {
            return Vec::new();
        };
        let id = self.id;
        tokio::task::spawn_blocking(move || host.ui_snapshot(id))
            .await
            .unwrap_or_default()
    }

    #[cfg(not(feature = "mods"))]
    pub(crate) async fn again(&self) -> Vec<Value> {
        Vec::new()
    }
}

#[cfg(feature = "mods")]
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(host) = &self.host {
            host.ui_disconnect(self.id);
        }
    }
}

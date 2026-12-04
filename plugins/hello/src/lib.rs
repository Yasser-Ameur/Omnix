//! `hello`, the example Omnix plugin (`docs/omnix.md` "Plugins"). It uses
//! every capability the host offers once (of `Host`, all but `sessions`),
//! so it doubles as the host's test fixture (`apps/omnix/tests/plugins.rs`)
//! and as the template for a plugin in its own repository. Omnix leaves it
//! out of the product build (its `hello` feature is off by default):
//!
//! - route `GET /plugins/hello/greet?name=<n>`: `{greeting: "<greeting>, <n>"}`;
//! - route `POST /plugins/hello/start {text, cwd?}`: makes a session and
//!   starts a turn in it with `text`, without waiting, answering
//!   `{session}` or a 400 with the host's refusal;
//! - route `POST /plugins/hello/answer {session, turn?, tool_call_id,
//!   allow, remember?, note?}`: the `Host`'s `decide`,
//!   answering 204, or a 403 with the host's refusal;
//! - setting `greeting` (a string, `Hello` by default);
//! - tool `hello_echo {text}`: returns `{echo: text}` and writes one
//!   `hello.echoed {text, id}` item into the calling session's log, `id`
//!   unique to that echo, so the desktop bundle counts it once however
//!   often a session replays it;
//! - tool `hello_ask {text, session?, title?, tools?, cwd?, agent?,
//!   tool_scope?, model?, mode?}`, the `Host` as a bot messaging another agent
//!   uses it: makes a session with `tools`, `cwd`, `agent` and
//!   `tool_scope` (or takes `session`), renames it to `title`, starts a
//!   turn with `text` (on `model` and `mode` when given), blocks until the session is
//!   idle and answers `{session, idle, items}`;
//! - tools `hello_delete {session}` and `hello_abort {session}`, the
//!   `Host`'s `delete_session` and `abort_turn`, each answering `{}` or
//!   the host's refusal;
//! - tool `hello_set_tools {session, tools, tool_scope?}`, the `Host`'s
//!   `set_session_tools` (no `tool_scope` keeps the cap, `null` clears
//!   it), answering `{}` or the host's refusal;
//! - tool `hello_set_agent {session, agent?}`, the `Host`'s
//!   `set_session_agent` (no `agent`, or `null`, for none), answering `{}`
//!   or the host's refusal;
//! - tool `hello_wait {session, after?, kinds?, timeout_ms?}`, the `Host`'s
//!   `wait_item`: `{wait: "found", index, item}`, or `{wait}` reading
//!   `gone`, `timed_out` or `stopped`;
//! - a background task writing `heartbeat` into its folder every second,
//!   and `stopped` once the host stops it;
//! - a desktop bundle under `ui/`, embedded with `plugin_ui!`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use omnix::model::{ToolOutcome, ToolSpec};
use omnix::plugin::{
    Asset, Ctx, Manifest, NewSession, Plugin, Request, Response, ScopeChange, Stop, Task, ToolCall,
    TurnOptions, Wait,
};
use serde_json::{Value, json};

pub struct Hello;

const ECHOED: &str = "hello.echoed";

impl Plugin for Hello {
    fn manifest(&self) -> Manifest {
        Manifest::new(
            "hello",
            "Hello",
            env!("CARGO_PKG_VERSION"),
            "The example plugin: a greeting route, an echo tool and a heartbeat.",
        )
    }

    fn log_kinds(&self) -> Vec<String> {
        vec![ECHOED.into()]
    }

    fn handle(&self, ctx: &Ctx, req: &Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "greet") => {
                let greeting = ctx.settings()["greeting"]
                    .as_str()
                    .unwrap_or("Hello")
                    .to_string();
                let name = req.query.get("name").map_or("world", String::as_str);
                Response::json(200, json!({"greeting": format!("{greeting}, {name}")}))
            }
            ("POST", "start") => match req.json() {
                Ok(body) => start(ctx, &body),
                Err(e) => Response::error(400, e),
            },
            ("POST", "answer") => match req.json() {
                Ok(body) => answer(ctx, &body),
                Err(e) => Response::error(400, e),
            },
            _ => Response::not_found(),
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "hello_echo".into(),
                description: "Echoes the text back and notes it in the session's log.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false,
                }),
                strict: false,
                parallel_safe: true,
            },
            ToolSpec {
                name: "hello_ask".into(),
                description: "Asks another session and waits for its turn to finish.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "text": {"type": "string"},
                        "session": {"type": "string"},
                        "title": {"type": "string"},
                        "tools": {"type": "array", "items": {"type": "string"}},
                        "cwd": {"type": "string"},
                        "agent": {"type": "string"},
                        "tool_scope": {"type": "array", "items": {"type": "string"}},
                        "model": {"type": "string"},
                        "mode": {"type": "string"},
                    },
                    "required": ["text"],
                    "additionalProperties": false,
                }),
                strict: false,
                parallel_safe: true,
            },
            session_tool("hello_delete", "Deletes a session and its child agents."),
            session_tool("hello_abort", "Stops a session's running turn."),
            ToolSpec {
                name: "hello_set_tools".into(),
                description: "Sets a session's opt-in tools and the cap on its agent's tools."
                    .into(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "session": {"type": "string"},
                        "tools": {"type": "array", "items": {"type": "string"}},
                        "tool_scope": {"type": ["array", "null"], "items": {"type": "string"}},
                    },
                    "required": ["session", "tools"],
                    "additionalProperties": false,
                }),
                strict: false,
                parallel_safe: true,
            },
            ToolSpec {
                name: "hello_set_agent".into(),
                description: "Points a session at another agent file from its next turn.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "session": {"type": "string"},
                        "agent": {"type": ["string", "null"]},
                    },
                    "required": ["session"],
                    "additionalProperties": false,
                }),
                strict: false,
                parallel_safe: true,
            },
            ToolSpec {
                name: "hello_wait".into(),
                description: "Waits for an item of the given kinds in a session's log.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "session": {"type": "string"},
                        "after": {"type": "integer"},
                        "kinds": {"type": "array", "items": {"type": "string"}},
                        "timeout_ms": {"type": "integer"},
                    },
                    "required": ["session"],
                    "additionalProperties": false,
                }),
                strict: false,
                parallel_safe: true,
            },
        ]
    }

    fn call_tool(&self, ctx: &Ctx, call: &ToolCall, name: &str, args: &Value) -> ToolOutcome {
        match name {
            "hello_echo" => echo(ctx, call, args),
            "hello_ask" => ask(ctx, args).unwrap_or_else(ToolOutcome::Denied),
            "hello_wait" => wait(ctx, args),
            "hello_set_tools" => {
                let Some(id) = args["session"].as_str() else {
                    return ToolOutcome::Denied("`session` must be a string".into());
                };
                let tools = strings(&args["tools"]).unwrap_or_default();
                ctx.host()
                    .set_session_tools(id, tools, scope_change(args.get("tool_scope")))
                    .map_or_else(ToolOutcome::Denied, |()| ToolOutcome::Ok(json!({})))
            }
            "hello_set_agent" => {
                let Some(id) = args["session"].as_str() else {
                    return ToolOutcome::Denied("`session` must be a string".into());
                };
                let agent = args["agent"].as_str().map(String::from);
                ctx.host()
                    .set_session_agent(id, agent)
                    .map_or_else(ToolOutcome::Denied, |()| ToolOutcome::Ok(json!({})))
            }
            "hello_delete" | "hello_abort" => {
                let Some(id) = args["session"].as_str() else {
                    return ToolOutcome::Denied("`session` must be a string".into());
                };
                let done = match name {
                    "hello_delete" => ctx.host().delete_session(id),
                    _ => ctx.host().abort_turn(id),
                };
                done.map_or_else(ToolOutcome::Denied, |()| ToolOutcome::Ok(json!({})))
            }
            _ => ToolOutcome::Denied(format!("unknown tool `{name}`")),
        }
    }

    fn default_settings(&self) -> Value {
        json!({"greeting": "Hello"})
    }

    fn check_settings(&self, settings: &Value) -> Result<(), String> {
        match settings.get("greeting") {
            Some(Value::String(g)) if !g.trim().is_empty() => Ok(()),
            _ => Err("greeting must be a non-empty string".into()),
        }
    }

    fn tasks(&self) -> Vec<Task> {
        vec![Box::new(heartbeat)]
    }

    fn ui(&self) -> &'static [Asset] {
        omnix::plugin_ui!(
            "ui",
            [
                "manifest.json",
                "plugin.js",
                "plugin.css",
                "assets/icon.svg",
                "assets/smile.svg",
                "assets/spark.svg"
            ]
        )
    }
}

/// A tool taking one `session` id.
fn session_tool(name: &str, description: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        schema: json!({
            "type": "object",
            "properties": {"session": {"type": "string"}},
            "required": ["session"],
            "additionalProperties": false,
        }),
        strict: false,
        parallel_safe: true,
    }
}

fn echo(ctx: &Ctx, call: &ToolCall, args: &Value) -> ToolOutcome {
    let Some(text) = args.get("text").and_then(Value::as_str) else {
        return ToolOutcome::Denied("`text` must be a string".into());
    };
    let item = json!({"text": text, "id": echo_id()});
    if let Err(e) = ctx.log(&call.session, ECHOED, item) {
        return ToolOutcome::Denied(e);
    }
    ToolOutcome::Ok(json!({"echo": text}))
}

/// An echo's `id`: the clock in nanoseconds, so a restart never repeats
/// one, and a counter, so two echoes on the same tick differ.
fn echo_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// `hello_ask`, what a bot's `message_agent {wait: true}` does, through the
/// `Host` alone; a refusal is the host's sentence, the route's own.
fn ask(ctx: &Ctx, args: &Value) -> Result<ToolOutcome, String> {
    let host = ctx.host();
    let text = args["text"].as_str().ok_or("`text` must be a string")?;
    let session = match args["session"].as_str() {
        Some(id) => id.to_string(),
        None => host.create_session(&NewSession {
            capability: "default".into(),
            cwd: args["cwd"].as_str().map(String::from),
            tools: strings(&args["tools"]).unwrap_or_default(),
            agent: args["agent"].as_str().map(String::from),
            tool_scope: strings(&args["tool_scope"]),
        })?,
    };
    if let Some(title) = args["title"].as_str() {
        host.rename_session(&session, title)?;
    }
    let opts = TurnOptions {
        model: args["model"].as_str().map(String::from),
        mode: args["mode"].as_str().map(String::from),
        ..TurnOptions::default()
    };
    host.start_turn(&session, text, &opts)?;
    let idle = host.wait_idle(&session, Duration::from_secs(30));
    let items = host.session_log(&session).map_or(0, |log| log.len());
    Ok(ToolOutcome::Ok(
        json!({"session": session, "idle": idle, "items": items}),
    ))
}

/// `POST start`: a session made and a turn started in it, not waited on,
/// so the turn may park on an approval `answer` then decides.
fn start(ctx: &Ctx, body: &Value) -> Response {
    let host = ctx.host();
    let Some(text) = body["text"].as_str() else {
        return Response::error(400, "`text` must be a string");
    };
    // A `session` given starts the turn there (a session the user made, say)
    // rather than in a new one.
    let made = match body["session"].as_str() {
        Some(id) => Ok(id.to_string()),
        None => host.create_session(&NewSession {
            capability: "default".into(),
            cwd: body["cwd"].as_str().map(String::from),
            ..NewSession::default()
        }),
    };
    match made.and_then(|id| {
        host.start_turn(&id, text, &TurnOptions::default())
            .map(|()| id)
    }) {
        Ok(id) => Response::json(200, json!({"session": id})),
        Err(e) => Response::error(400, e),
    }
}

/// `POST answer`: the `Host`'s `decide` on a parked call.
fn answer(ctx: &Ctx, body: &Value) -> Response {
    let (Some(id), Some(call)) = (body["session"].as_str(), body["tool_call_id"].as_str()) else {
        return Response::error(400, "`session` and `tool_call_id` must be strings");
    };
    let decided = ctx.host().decide(
        id,
        body["turn"].as_str().unwrap_or_default(),
        call,
        body["allow"].as_bool().unwrap_or(false),
        body["remember"].as_bool().unwrap_or(false),
        body["note"].as_str(),
    );
    match decided {
        Ok(()) => Response::new(204, "", Vec::new()),
        Err(e) => Response::error(403, e),
    }
}

/// `tool_scope` as `hello_set_tools` takes it: absent keeps the cap,
/// `null` clears it, a list sets it.
fn scope_change(value: Option<&Value>) -> ScopeChange {
    match value {
        None => ScopeChange::Keep,
        Some(Value::Null) => ScopeChange::Clear,
        Some(list) => ScopeChange::Set(strings(list).unwrap_or_default()),
    }
}

/// A JSON list's strings, `None` for anything but a list.
fn strings(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|list| {
        list.iter()
            .filter_map(|t| t.as_str().map(String::from))
            .collect()
    })
}

/// `hello_wait`, what a bot waiting on another chat's reply does.
fn wait(ctx: &Ctx, args: &Value) -> ToolOutcome {
    let Some(id) = args["session"].as_str() else {
        return ToolOutcome::Denied("`session` must be a string".into());
    };
    let kinds = strings(&args["kinds"]).unwrap_or_default();
    let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let after = args["after"].as_u64().unwrap_or(0) as usize;
    let timeout = Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(10_000));
    ToolOutcome::Ok(match ctx.host().wait_item(id, after, &kinds, timeout) {
        Wait::Found { index, item } => json!({"wait": "found", "index": index, "item": item}),
        Wait::Gone => json!({"wait": "gone"}),
        Wait::TimedOut => json!({"wait": "timed_out"}),
        Wait::Stopped => json!({"wait": "stopped"}),
    })
}

fn heartbeat(ctx: Ctx, stop: Stop) {
    let _ = std::fs::remove_file(ctx.dir().join("stopped"));
    loop {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = std::fs::write(ctx.dir().join("heartbeat"), now.to_string());
        if stop.wait(Duration::from_secs(1)) {
            break;
        }
    }
    let _ = std::fs::write(ctx.dir().join("stopped"), "");
}

/// Hello tested in its own package, against a fake `Host` and an `Appender`
/// that records, with no server running: the pattern a plugin in its own
/// repository copies.
#[cfg(test)]
mod tests {
    use super::*;
    use omnix::plugin::{Appender, Host};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct NoSessions;

    impl Host for NoSessions {
        fn sessions(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_log(&self, _: &str) -> Option<Vec<Value>> {
            None
        }
        fn create_session(&self, _: &NewSession) -> Result<String, String> {
            Err("no sessions here".into())
        }
        fn rename_session(&self, _: &str, _: &str) -> Result<(), String> {
            Err("no sessions here".into())
        }
        fn start_turn(&self, _: &str, _: &str, _: &TurnOptions) -> Result<(), String> {
            Err("no sessions here".into())
        }
        fn wait_idle(&self, _: &str, _: Duration) -> bool {
            false
        }
    }

    type Logged = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// A ctx over a folder that does not exist, so settings read as the
    /// defaults, and the items it logs.
    fn ctx() -> (Ctx, Logged) {
        let logged: Logged = Arc::default();
        let append: Appender = {
            let logged = logged.clone();
            Arc::new(move |session: &str, kind: &str, data: Value| {
                logged
                    .lock()
                    .unwrap()
                    .push((session.into(), kind.into(), data));
                Ok(())
            })
        };
        let ctx = Ctx::new(
            "hello",
            PathBuf::from("no-such-hello-folder"),
            Hello.default_settings(),
            Hello.log_kinds(),
            Arc::new(NoSessions),
            append,
        );
        (ctx, logged)
    }

    #[test]
    fn greet_answers_with_the_greeting_setting() {
        let (ctx, _) = ctx();
        let mut req = Request::new("GET", "greet");
        req.query = [("name".to_string(), "Ada".to_string())].into();
        let resp = Hello.handle(&ctx, &req);
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["greeting"], "Hello, Ada");
    }

    #[test]
    fn echo_returns_the_text_and_logs_one_item() {
        let (ctx, logged) = ctx();
        let call = ToolCall::new("s1", ".", Stop::new());
        match Hello.call_tool(&ctx, &call, "hello_echo", &json!({"text": "ping"})) {
            ToolOutcome::Ok(v) => assert_eq!(v, json!({"echo": "ping"})),
            other => panic!("{other:?}"),
        }
        Hello.call_tool(&ctx, &call, "hello_echo", &json!({"text": "ping"}));
        let logged = logged.lock().unwrap();
        let [(session, kind, first), (_, _, second)] = &logged[..] else {
            panic!("{logged:?}");
        };
        assert_eq!((session.as_str(), kind.as_str()), ("s1", ECHOED));
        assert_eq!(first["text"], "ping");
        let id = |item: &Value| item["id"].as_str().map(str::to_owned);
        assert!(id(first).is_some(), "{first}");
        assert_ne!(id(first), id(second), "two echoes share an id");
        assert!(matches!(
            Hello.call_tool(&ctx, &call, "hello_echo", &json!({"text": 1})),
            ToolOutcome::Denied(_)
        ));
    }

    #[test]
    fn ask_answers_with_the_host_refusal() {
        let (ctx, _) = ctx();
        let call = ToolCall::new("s1", ".", Stop::new());
        match Hello.call_tool(&ctx, &call, "hello_ask", &json!({"text": "hi"})) {
            ToolOutcome::Denied(e) => assert_eq!(e, "no sessions here"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_empty_greeting_is_refused() {
        assert!(Hello.check_settings(&json!({"greeting": "Hi"})).is_ok());
        assert!(Hello.check_settings(&json!({"greeting": " "})).is_err());
    }
}

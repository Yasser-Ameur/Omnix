//! The engine's own answers to calls on `$` (`docs/omnix.md` 4.18): the
//! core link of each op event, run once every hook passed the call on.
//! Each answers `{ value }`, which resolves the call, or `{ deny }`, which
//! rejects it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::chain::{Cont, Engine};
use super::runtime::Caller;
use super::{Notice, Scope};

/// `$.store`'s cap per mod, in bytes of JSON.
pub const STORE_CAP: usize = 4 * 1024 * 1024;

/// What `$.fs`, `$.http.fetch` and `$.process.run` carry at most, each
/// way: a read, a write, a body, a stream.
pub const IO_CAP: usize = 4 * 1024 * 1024;

/// One `$.state` value's cap, and a mod's whole `$.state`'s, in bytes of
/// JSON.
pub const STATE_VALUE_CAP: usize = 1024 * 1024;
pub const STATE_MOD_CAP: usize = 16 * 1024 * 1024;

/// What the engine holds for every mod across reloads.
pub(crate) struct State {
    home: Option<PathBuf>,
    /// `$.state`: `(plugin, key, id)` to its value and version.
    values: HashMap<(String, String, Option<String>), (Value, u64)>,
    /// `$.ui.status`: one line per mod, and the session it was set in.
    pub status: BTreeMap<String, (String, Option<String>)>,
}

impl State {
    pub(crate) fn new(home: Option<PathBuf>) -> State {
        State {
            home,
            values: HashMap::new(),
            status: BTreeMap::new(),
        }
    }

    fn store_path(&self, name: &str) -> Option<PathBuf> {
        self.home
            .as_ref()
            .map(|h| h.join("mods").join(name).join("store.json"))
    }

    /// The store as `[key, value]` pairs in the order the keys were first
    /// set, as Claude Code's `keys()` lists them.
    fn read_store(&self, name: &str) -> Vec<(String, Value)> {
        let text = self
            .store_path(name)
            .and_then(|p| std::fs::read_to_string(p).ok());
        match text.and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            Some(Value::Array(pairs)) => pairs
                .into_iter()
                .filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1)?.clone())))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn write_store(&self, name: &str, store: &[(String, Value)]) -> Result<(), String> {
        let Some(path) = self.store_path(name) else {
            return Err("$.store needs Omnix's home folder".into());
        };
        let pairs: Vec<Value> = store.iter().map(|(k, v)| json!([k, v])).collect();
        let text = Value::Array(pairs).to_string();
        if text.len() > STORE_CAP {
            return Err(format!(
                "$.store holds at most {STORE_CAP} bytes of JSON; this write would make it {}",
                text.len()
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }
}

/// The event `e` behind a call `op(...args)`.
pub(crate) fn event_of(op: &str, args: &[Value]) -> Value {
    let first = args.first().cloned().unwrap_or(Value::Null);
    let second = args.get(1).cloned().unwrap_or(Value::Null);
    let object = |v: Value| match v {
        Value::Object(_) => v,
        Value::Null => json!({}),
        other => json!({"value": other}),
    };
    match op {
        "ui.status" => json!({"text": first}),
        "ui.toast" => json!({
            "text": first,
            "timeoutMs": second.get("timeoutMs").cloned().unwrap_or(json!(4000)),
        }),
        "ui.log" => json!({
            "text": first,
            "to": second.get("to").cloned().unwrap_or(json!("transcript")),
        }),
        "ui.invalidate" => json!({"event": first}),
        "state.set" => {
            let mut e = object(first);
            e["value"] = second;
            if let Some(v) = args.get(2).and_then(|o| o.get("ifVersion")) {
                e["ifVersion"] = v.clone();
            }
            e
        }
        "store.get" | "store.delete" => json!({"key": first}),
        "store.set" => json!({"key": first, "value": second}),
        "clock.sleep" => json!({"ms": first}),
        "fs.read" | "fs.list" | "fs.exists" | "fs.remove" => {
            let mut e = object(second);
            e["path"] = first;
            e
        }
        "fs.write" => json!({"path": first, "text": second}),
        "process.run" => {
            let mut e = object(second);
            e["argv"] = first;
            e
        }
        "http.fetch" => {
            let mut e = object(second);
            e["url"] = first;
            e
        }
        "env.get" => json!({"name": first}),
        "env.set" => json!({"name": first, "value": second}),
        _ => object(first),
    }
}

/// The one wording for a call on `$` Omnix does not answer.
pub(crate) fn not_available(op: &str) -> String {
    format!("$.{op} is not available in Omnix")
}

/// The name and folder of the mod `owner` runs in.
fn owner_of(engine: &mut Engine, owner: Caller) -> (String, Option<PathBuf>) {
    let env = match owner {
        Caller::Env(env) => Some(env),
        Caller::Inv(inv) => engine.inv_env(inv),
        Caller::None => None,
    };
    env.and_then(|env| {
        engine
            .mod_of(env)
            .map(|m| (m.name.clone(), Some(m.root.clone())))
    })
    .unwrap_or_default()
}

/// The providing environment and kept method of `op` when it names a
/// method of a noun a mod added in `engine.create` (`voice.say`).
pub(crate) fn noun_call(engine: &Engine, op: &str) -> Option<(u64, u64)> {
    let (noun, method) = op.split_once('.')?;
    let (env, methods) = engine.nouns.get(noun)?;
    methods.get(method).map(|h| (*env, *h))
}

/// The invocations a call lies beneath: the hooks whose own calls it is
/// (`via`) and the hook it skips (`skip`).
type Above = (Vec<(u64, usize)>, Option<(u64, usize)>);

/// Runs `work` on a worker thread of its own and answers `cont` with what
/// it returns (`{ value }`), so a slow call never holds the mods thread. A
/// dispatch `work` raises lies beneath the call (`above`).
fn off_thread(
    engine: &mut Engine,
    above: Above,
    cont: Cont,
    work: impl FnOnce() -> Result<Value, String> + Send + 'static,
) {
    let id = engine.cause_for(above.0, above.1);
    engine.ops_out.insert(id, cont);
    let tx = engine.tx.clone();
    std::thread::spawn(move || {
        let result = super::with_cause(id, work);
        let _ = tx.send(super::Msg::OpDone { id, result });
    });
}

/// Runs op `op`'s core on `e` for `owner`, answering `cont`.
pub(crate) fn run(
    engine: &mut Engine,
    op: &str,
    e: Value,
    owner: Caller,
    scope: Scope,
    above: Above,
    cont: Cont,
) {
    let (name, root) = owner_of(engine, owner);
    if super::events::HOST_OPS.contains(&op) {
        if scope.session.is_none() && op.starts_with("session.") {
            engine.answer(
                cont,
                deny(&format!(
                    "$.{op}: a server wide dispatch (a timer) belongs to no session"
                )),
            );
            return;
        }
        let Some(ops) = engine.cfg.ops.clone() else {
            engine.answer(
                cont,
                deny(&format!("$.{op} is not available outside a server")),
            );
            return;
        };
        let op = op.to_string();
        let mut e = e;
        if let Value::Object(map) = &mut e {
            map.insert("__mod".into(), json!(name));
        }
        off_thread(engine, above, cont, move || ops.call(&op, &e, &scope));
        return;
    }
    let answer = match op {
        "session.id" => match &scope.session {
            Some(id) => value(json!(id)),
            None => deny("$.session.id: a server wide dispatch (a timer) belongs to no session"),
        },
        "session.cwd" => match &scope.cwd {
            Some(cwd) => value(json!(cwd.to_string_lossy())),
            None => deny("$.session.cwd: a server wide dispatch (a timer) belongs to no session"),
        },
        "fs.read" | "fs.write" | "fs.list" | "fs.exists" | "fs.remove" => {
            match fs::run(op, &e, scope.cwd.as_deref(), root.as_deref()) {
                Ok(v) => value(v),
                Err(reason) => deny(&reason),
            }
        }
        "http.fetch" => {
            off_thread(engine, above, cont, move || http_fetch(&e));
            return;
        }
        "env.get" => match e["name"].as_str() {
            Some(name) => value(env_get(scope.session.as_deref(), name)),
            None => deny("$.env.get needs a name"),
        },
        "env.set" => match (e["name"].as_str(), &scope.session) {
            (Some(var), _) if !settable_env(var) => deny(&format!(
                "$.env.set: {var} is a name a mod may not set (a secret, PATH, LD_* or DYLD_*)"
            )),
            (Some(var), Some(id)) => {
                let set = match &e["value"] {
                    Value::Null => None,
                    Value::String(v) => Some(v.clone()),
                    other => Some(other.to_string()),
                };
                super::set_session_env(id, var, set);
                value(Value::Null)
            }
            (None, _) => deny("$.env.set needs a name"),
            (_, None) => {
                deny("$.env.set: a server wide dispatch (a timer) has no session's children")
            }
        },
        "tool.register" => register(engine, &name, &e, true),
        "command.register" => register(engine, &name, &e, false),
        "command.list" => {
            let list: Vec<Value> = engine
                .shared_commands()
                .into_iter()
                .map(|c| {
                    let mut row = json!({"name": c.name, "description": c.spec["description"], "mod": c.r#mod});
                    if let Some(h) = c.spec.get("argumentHint") {
                        row["argumentHint"] = h.clone();
                    }
                    row
                })
                .collect();
            value(json!(list))
        }
        "clock.now" => value(json!(now_ms())),
        "clock.sleep" => {
            let ms = e["ms"].as_f64().filter(|m| m.is_finite() && *m >= 0.0);
            match ms {
                Some(ms) => {
                    engine.sleep(owner, ms as u64, cont);
                    return;
                }
                None => deny("$.clock.sleep needs a number of milliseconds"),
            }
        }
        "ui.status" => {
            let text = e["text"].as_str().map(|t| cut(t, 10_000));
            match &text {
                Some(text) => {
                    engine
                        .state
                        .status
                        .insert(name.clone(), (text.clone(), scope.session.clone()));
                }
                None => {
                    engine.state.status.remove(&name);
                }
            }
            engine.frame(
                "mod.status",
                json!({"mod": name, "session": scope.session, "text": text}),
                None,
            );
            value(Value::Null)
        }
        "ui.toast" => match e["text"].as_str() {
            Some(_)
                if {
                    let now = std::time::Instant::now();
                    let times = engine.ui.toasts.entry(name.clone()).or_default();
                    times.retain(|t| now.duration_since(*t) < std::time::Duration::from_secs(1));
                    let full = times.len() >= crate::mods::ui::TOASTS_A_SECOND;
                    if !full {
                        times.push_back(now);
                    }
                    full
                } =>
            {
                deny("$.ui.toast: a mod raises 5 toasts a second at most")
            }
            Some(text) => {
                let timeout = e["timeoutMs"].as_u64().unwrap_or(4000).clamp(500, 60_000);
                engine.frame(
                    "mod.toast",
                    json!({"mod": name, "session": scope.session, "text": cut(text, 10_000), "timeoutMs": timeout}),
                    None,
                );
                value(Value::Null)
            }
            None => deny("$.ui.toast needs text"),
        },
        "ui.log" => match e["text"].as_str() {
            Some(text) => {
                let to = if e["to"] == "debug" {
                    "debug"
                } else {
                    "transcript"
                };
                // A debug row goes to the server's log alone.
                if to == "debug" {
                    (engine.cfg.notices)(&Notice {
                        r#mod: name.clone(),
                        session: scope.session.clone(),
                        line: format!("{name}: {}", cut(text, 10_000)),
                        transcript: false,
                    });
                }
                engine.frame(
                    "mod.log",
                    json!({"mod": name, "session": scope.session, "text": cut(text, 10_000), "to": to}),
                    None,
                );
                value(Value::Null)
            }
            None => deny("$.ui.log needs text"),
        },
        "ui.open" => match engine.ui_open(&name, &e, owner, scope.session.clone()) {
            Ok(v) => value(v),
            Err(reason) => deny(&reason),
        },
        "ui.close" => match engine.ui_close(&name, &e) {
            Ok(v) => value(v),
            Err(reason) => deny(&reason),
        },
        "ui.panes" => value(engine.ui_panes(&name)),
        "ui.invalidate" => {
            match e["event"].as_str() {
                Some("ui.render") => engine.redraw_all(true),
                Some("tool.describe" | "command.describe") => {
                    engine
                        .shared
                        .described
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear();
                }
                _ => {}
            }
            value(Value::Null)
        }
        "state.get" => state_get(engine, &e, owner),
        "state.set" => state_set(engine, &name, &e, owner),
        "store.get" => {
            let key = e["key"].as_str().unwrap_or_default();
            // An unset key answers no `value`: the call resolves `undefined`.
            match engine
                .state
                .read_store(&name)
                .into_iter()
                .find(|(k, _)| k == key)
            {
                Some((_, v)) => value(v),
                None => json!({}),
            }
        }
        "store.keys" => value(json!(
            engine
                .state
                .read_store(&name)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        )),
        "store.set" | "store.delete" => {
            let Some(key) = e["key"].as_str() else {
                engine.answer(cont, deny("$.store needs a string key"));
                return;
            };
            let mut store = engine.state.read_store(&name);
            let at = store.iter().position(|(k, _)| k == key);
            match (op == "store.set", at) {
                (true, Some(i)) => store[i].1 = e["value"].clone(),
                (true, None) => store.push((key.to_string(), e["value"].clone())),
                (false, Some(i)) => {
                    store.remove(i);
                }
                (false, None) => {}
            }
            match engine.state.write_store(&name, &store) {
                Ok(()) => value(Value::Null),
                Err(reason) => deny(&reason),
            }
        }
        _ => deny(&not_available(op)),
    };
    engine.answer(cont, answer);
}

/// The names `/<name>` may not take, in any case: the clients' own commands.
/// Kept by hand; `every_clients_slash_command_is_a_built_in_name` reads the
/// terminal's slash table and the desktop's composer and fails when either
/// names a command this list lacks.
pub const BUILT_IN_COMMANDS: &[&str] = &[
    "model",
    "route",
    "resume",
    "sessions",
    "fork",
    "compact",
    "voice",
    "pet",
    "help",
    "mode",
    "undo",
    "redo",
    "mods",
    "clear",
    "exit",
    "quit",
    "copy",
    "rewind",
    "init",
    "config",
    "status",
    "sandbox",
    "stop",
    "pr",
    "branch",
    "effort",
    "history",
    "mcp",
    "notify",
    "new",
    "apply",
    "goal",
    "loop",
    "best-of",
    "search",
    "archive",
    "unarchive",
    "pin",
    "unpin",
    "usage",
    "continue",
    "permissions",
    "preset",
    "slot",
];

/// `$.tool.register(spec)` or `$.command.register(spec)` for mod `name`: a
/// name of letters, digits, `_` and `-` up to 64, a string description; a
/// second registration of one name replaces the first.
fn register(engine: &Engine, name: &str, spec: &Value, tool: bool) -> Value {
    let what = if tool {
        "$.tool.register"
    } else {
        "$.command.register"
    };
    let Some(own) = spec["name"].as_str() else {
        return deny(&format!("{what} needs a name"));
    };
    if own.is_empty()
        || own.len() > 64
        || !own
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return deny(&format!(
            "{what}: {own:?} is not 1 to 64 letters, digits, `_` or `-`"
        ));
    }
    if !spec["description"].is_string() {
        return deny(&format!("{what} needs a description"));
    }
    if !tool
        && BUILT_IN_COMMANDS
            .iter()
            .any(|b| b.eq_ignore_ascii_case(own))
    {
        // A notice too: a mod that swallows the rejection still
        // leaves a line naming the command it lost.
        engine.notice(
            name,
            None,
            format!("{name}: /{own} is a built in command, so the mod's command is not registered"),
        );
        return deny(&format!("{what}: /{own} is a built in command"));
    }
    if tool
        && spec
            .get("inputSchema")
            .is_some_and(|s| s.get("type") != Some(&json!("object")))
    {
        return deny(&format!(
            "{what}: an inputSchema is a JSON schema of type object"
        ));
    }
    let entry = super::Registered {
        r#mod: name.to_string(),
        name: own.to_string(),
        spec: spec.clone(),
    };
    let answer = if tool {
        json!({"tool": entry.tool_name()})
    } else {
        Value::Null
    };
    engine.register_entry(entry, tool);
    // Both clients' palettes list a command at once.
    engine.publish();
    value(answer)
}

/// `$.env.get(name)`: the value the session's `$.env.set` gave its
/// children, else the server's own, except a name the env scrub takes from
/// every child (a key, a token, a secret), which reads as unset.
fn env_get(session: Option<&str>, name: &str) -> Value {
    if let Some(id) = session
        && let Some((_, set)) = super::session_env(id).into_iter().find(|(k, _)| k == name)
    {
        return set.map(Value::String).unwrap_or(Value::Null);
    }
    let allowed = crate::process::env_allow()
        .iter()
        .any(|a| a.eq_ignore_ascii_case(name));
    if crate::process::is_secret_name(name) && !allowed {
        return Value::Null;
    }
    std::env::var(name)
        .map(Value::String)
        .unwrap_or(Value::Null)
}

/// The headers a mod may not send: credentials are the person's, never a
/// mod's to forward.
const REFUSED_HEADERS: [&str; 3] = ["authorization", "proxy-authorization", "cookie"];

/// Whether a mod may reach `ip`: never this machine (the server's own port
/// among it), a private, link local, shared, reserved, benchmarking,
/// multicast or unspecified address, nor one of these behind an IPv6 form
/// that carries an IPv4 address (mapped, compatible, NAT64, 6to4).
fn reachable(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (18..20).contains(&b))
                || (a == 192 && b == 0 && c == 0))
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                Ipv4Addr::new(a, b, c, d)
            };
            if let Some(v4) = v6.to_ipv4_mapped() {
                return reachable(IpAddr::V4(v4));
            }
            // `::a.b.c.d` (compatible) and `64:ff9b::a.b.c.d` (NAT64).
            if seg[..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified() {
                return reachable(IpAddr::V4(embedded(seg[6], seg[7])));
            }
            if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return reachable(IpAddr::V4(embedded(seg[6], seg[7])));
            }
            // 6to4 (`2002:a.b.c.d::`).
            if seg[0] == 0x2002 {
                return reachable(IpAddr::V4(embedded(seg[1], seg[2])));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0)
        }
    }
}

/// `$.http.fetch(url, { method, headers, body })` through a blocking
/// client: no `auth` (no credential handle exists here), no credential
/// header and no credentials in the URL, a 30 s limit, 4 MiB of body each
/// way. The host is resolved once, no proxy asked, every address checked
/// (`reachable`), the request pinned to those addresses, and a redirect
/// handed back to the mod, never followed, so a public address cannot
/// lead to this machine.
fn http_fetch(e: &Value) -> Result<Value, String> {
    http_fetch_with(e, &reachable)
}

/// `http_fetch` with the address check given (a test lets its own
/// loopback listener through).
fn http_fetch_with(
    e: &Value,
    reachable: &dyn Fn(std::net::IpAddr) -> bool,
) -> Result<Value, String> {
    if e.get("auth").is_some_and(|a| !a.is_null()) {
        return Err("$.http.fetch takes no auth in Omnix".into());
    }
    let url = e["url"].as_str().ok_or("$.http.fetch needs a url")?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!(
            "$.http.fetch: {url} is not an http or https address"
        ));
    }
    if e.get("socketPath").is_some_and(|s| !s.is_null()) {
        return Err("$.http.fetch takes no socketPath in Omnix".into());
    }
    let method = e["method"].as_str().unwrap_or("GET");
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("$.http.fetch: {method} is not a method"))?;
    let parsed = reqwest::Url::parse(url).map_err(|err| format!("$.http.fetch: {url}: {err}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("$.http.fetch: a mod may not put credentials in the URL".into());
    }
    // The headers are judged before anything is resolved or sent.
    let mut headers = Vec::new();
    if let Some(given) = e["headers"].as_object() {
        let secrets: Vec<String> = std::env::vars()
            .filter(|(k, v)| crate::process::is_secret_name(k) && v.len() >= 8)
            .map(|(_, v)| v)
            .collect();
        for (k, v) in given {
            if REFUSED_HEADERS.iter().any(|r| k.eq_ignore_ascii_case(r)) {
                return Err(format!("$.http.fetch: a mod may not send a {k} header"));
            }
            if let Some(v) = v.as_str() {
                if secrets.iter().any(|s| v.contains(s.as_str())) {
                    return Err(format!(
                        "$.http.fetch: the {k} header carries a secret of the server's environment"
                    ));
                }
                headers.push((k.clone(), v.to_string()));
            }
        }
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("$.http.fetch: {url} names no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> =
        std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
            .map_err(|err| format!("$.http.fetch: {host} could not be resolved: {err}"))?
            .collect();
    if addrs.is_empty() {
        return Err(format!("$.http.fetch: {host} could not be resolved"));
    }
    if let Some(bad) = addrs.iter().find(|a| !reachable(a.ip())) {
        return Err(format!(
            "$.http.fetch: {host} is {}, a loopback, private or link local address a mod may not reach",
            bad.ip()
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|e| e.to_string())?;
    let mut request = client.request(method, parsed);
    for (k, v) in headers {
        request = request.header(k, v);
    }
    if let Some(body) = e["body"].as_str() {
        if body.len() > IO_CAP {
            return Err("$.http.fetch: a body holds at most 4 MiB".into());
        }
        request = request.body(body.to_string());
    }
    let response = request.send().map_err(|e| format!("$.http.fetch: {e}"))?;
    let status = response.status().as_u16();
    let headers: Map<String, Value> = response
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_lowercase(), json!(v)))
        })
        .collect();
    let bytes = response.bytes().map_err(|e| format!("$.http.fetch: {e}"))?;
    if bytes.len() > IO_CAP {
        return Err("$.http.fetch: the body is over 4 MiB".into());
    }
    Ok(json!({
        "status": status,
        "ok": (200..300).contains(&status),
        "headers": headers,
        "text": String::from_utf8_lossy(&bytes),
    }))
}

fn state_key(e: &Value) -> Option<(String, String, Option<String>)> {
    let plugin = e["plugin"].as_str()?.to_string();
    let key = e["key"].as_str()?.to_string();
    let id = match &e["id"] {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    Some((plugin, key, id))
}

fn state_get(engine: &mut Engine, e: &Value, owner: Caller) -> Value {
    let Some(k) = state_key(e) else {
        return deny("$.state.get needs { plugin, key }");
    };
    // A read while a site draws subscribes the site: a write draws it again.
    if let Some(inst) = engine.drawing_for(owner) {
        engine.ui.subs.entry(k.clone()).or_default().insert(inst);
    }
    let (v, version) = engine
        .state
        .values
        .get(&k)
        .cloned()
        .unwrap_or((Value::Null, 0));
    let mut out = json!({"version": version});
    if version > 0 {
        out["value"] = v;
    }
    value(out)
}

fn state_set(engine: &mut Engine, caller: &str, e: &Value, owner: Caller) -> Value {
    let Some(k) = state_key(e) else {
        return deny("$.state.set needs { plugin, key }");
    };
    if engine.drawing_for(owner).is_some() {
        return deny("$.state.set: a ui.render hook only draws, it writes no state");
    }
    if k.0 != caller {
        return deny(&format!(
            "$.state.set: {}/{} belongs to {}, and only its owner writes it",
            k.0, k.1, k.0
        ));
    }
    let new = e.get("value").cloned().unwrap_or(Value::Null);
    let size = new.to_string().len();
    if size > STATE_VALUE_CAP {
        return deny(&format!(
            "$.state.set: a value holds at most {STATE_VALUE_CAP} bytes of JSON; this one is {size}"
        ));
    }
    let others: usize = engine
        .state
        .values
        .iter()
        .filter(|(key, _)| key.0 == caller && **key != k)
        .map(|(_, (v, _))| v.to_string().len())
        .sum();
    if others + size > STATE_MOD_CAP {
        return deny(&format!(
            "$.state.set: a mod's state holds at most {STATE_MOD_CAP} bytes of JSON in all"
        ));
    }
    let current = engine.state.values.get(&k).map(|(_, v)| *v).unwrap_or(0);
    if let Some(want) = e.get("ifVersion").and_then(Value::as_u64)
        && want != current
    {
        return value(json!({"isSet": false, "version": current}));
    }
    let version = current + 1;
    engine.state.values.insert(k.clone(), (new, version));
    engine.state_written(&k);
    value(json!({"isSet": true, "version": version}))
}

fn value(v: Value) -> Value {
    json!({"value": v})
}

fn deny(reason: &str) -> Value {
    json!({"deny": reason})
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `$.fs` (`docs/omnix.md` 4.18): a relative path is under the session's
/// folder; an absolute one must lie in that folder or the mod's own; a
/// network path is refused; a read or write over 4 MiB rejects.
mod fs {
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};

    use super::IO_CAP;

    pub(super) fn run(
        op: &str,
        e: &Value,
        cwd: Option<&Path>,
        root: Option<&Path>,
    ) -> Result<Value, String> {
        let raw = e["path"].as_str().unwrap_or(".");
        // A link removes by its own path, wherever it points, while its
        // folder lies inside.
        if op == "fs.remove"
            && let Some(link) = own_link(raw, cwd, root)
        {
            std::fs::remove_file(&link).map_err(|err| format!("$.fs.remove {raw}: {err}"))?;
            return Ok(Value::Null);
        }
        let path = resolve(raw, cwd, root)?;
        match op {
            "fs.read" => {
                let meta =
                    std::fs::metadata(&path).map_err(|err| format!("$.fs.read {raw}: {err}"))?;
                if meta.len() as usize > IO_CAP {
                    return Err(format!("$.fs.read {raw}: over 4 MiB"));
                }
                let bytes =
                    std::fs::read(&path).map_err(|err| format!("$.fs.read {raw}: {err}"))?;
                if e["as"] == "bytes" {
                    return Ok(json!({"base64": base64(&bytes)}));
                }
                String::from_utf8(bytes).map(Value::String).map_err(|_| {
                    format!("$.fs.read {raw}: not UTF-8 text (read it with {{ as: 'bytes' }})")
                })
            }
            "fs.write" => {
                let text = e["text"].as_str().ok_or("$.fs.write needs text")?;
                if text.len() > IO_CAP {
                    return Err(format!("$.fs.write {raw}: over 4 MiB"));
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|err| format!("$.fs.write {raw}: {err}"))?;
                }
                // The folders exist now: where the path lands is checked
                // again, and the file opened without following a link.
                resolve(raw, cwd, root)?;
                write_no_follow(&path, text.as_bytes())
                    .map_err(|err| format!("$.fs.write {raw}: {err}"))?;
                Ok(Value::Null)
            }
            "fs.list" => {
                let mut out = Vec::new();
                for entry in
                    std::fs::read_dir(&path).map_err(|err| format!("$.fs.list {raw}: {err}"))?
                {
                    let entry = entry.map_err(|err| err.to_string())?;
                    let meta =
                        std::fs::symlink_metadata(entry.path()).map_err(|err| err.to_string())?;
                    let is_link = meta.file_type().is_symlink();
                    let kind = if is_link {
                        "other"
                    } else if meta.is_dir() {
                        "dir"
                    } else if meta.is_file() {
                        "file"
                    } else {
                        "other"
                    };
                    let mtime = if kind == "file" {
                        meta.modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map_or(0, |d| d.as_millis() as u64)
                    } else {
                        0
                    };
                    out.push(json!({
                        "name": entry.file_name().to_string_lossy(),
                        "kind": kind,
                        "size": if kind == "file" { meta.len() } else { 0 },
                        "mtimeMs": mtime,
                        "isLink": is_link,
                    }));
                    if out.len() >= 10_000 {
                        break;
                    }
                }
                Ok(json!(out))
            }
            "fs.exists" => Ok(json!(path.exists())),
            "fs.remove" => {
                let meta = std::fs::symlink_metadata(&path)
                    .map_err(|err| format!("$.fs.remove {raw}: {err}"))?;
                if meta.is_dir() {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_file(&path)
                }
                .map_err(|err| format!("$.fs.remove {raw}: {err}"))?;
                Ok(Value::Null)
            }
            _ => Err(super::not_available(op)),
        }
    }

    /// Writes `bytes` to `path`, refusing a link at the last step (Unix
    /// opens with `O_NOFOLLOW`; Windows checks the entry first).
    fn write_no_follow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(not(unix))]
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(std::io::Error::other("the path is a link"));
        }
        options.open(path)?.write_all(bytes)
    }

    /// `raw` as a link of its own whose folder lands inside the session's
    /// folder or the mod's.
    fn own_link(raw: &str, cwd: Option<&Path>, root: Option<&Path>) -> Option<PathBuf> {
        let given = Path::new(raw);
        let path = if given.is_absolute() {
            given.to_path_buf()
        } else {
            cwd?.join(given)
        };
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_symlink() {
            return None;
        }
        let parent = path.parent()?;
        let name = path.file_name()?;
        let folder = cwd
            .and_then(|c| crate::mods::loader::landed_inside(c, parent))
            .or_else(|| root.and_then(|r| crate::mods::loader::landed_inside(r, parent)))?;
        Some(folder.join(name))
    }

    fn resolve(raw: &str, cwd: Option<&Path>, root: Option<&Path>) -> Result<PathBuf, String> {
        if raw.starts_with("\\\\") || raw.starts_with("//") {
            return Err(format!("$.fs: {raw} is a network path"));
        }
        let given = Path::new(raw);
        if given.is_absolute() {
            let landed = cwd
                .and_then(|c| crate::mods::loader::landed_inside(c, given))
                .or_else(|| root.and_then(|r| crate::mods::loader::landed_inside(r, given)));
            if let Some(landed) = landed {
                return Ok(landed);
            }
            return Err(format!(
                "$.fs: {raw} is outside the session's folder and the mod's own"
            ));
        }
        let cwd = cwd.ok_or("$.fs: a relative path needs a session (a timer has none)")?;
        let path = cwd.join(given);
        crate::mods::loader::landed_inside(cwd, &path)
            .ok_or_else(|| format!("$.fs: {raw} leads outside the session's folder"))
    }

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn paths_stay_in_the_session_or_the_mod() {
            let cwd = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            assert!(resolve("a/b.txt", Some(cwd.path()), Some(root.path())).is_ok());
            assert!(resolve("../x", Some(cwd.path()), Some(root.path())).is_err());
            let theirs = other.path().join("x").to_string_lossy().into_owned();
            assert!(resolve(&theirs, Some(cwd.path()), Some(root.path())).is_err());
            let own = root.path().join("x").to_string_lossy().into_owned();
            assert!(resolve(&own, Some(cwd.path()), Some(root.path())).is_ok());
            assert!(resolve("//server/share/x", Some(cwd.path()), None).is_err());
            assert!(resolve("a", None, None).is_err());
        }

        #[cfg(unix)]
        #[test]
        fn a_link_out_of_the_folder_is_refused_for_a_missing_target_too() {
            let cwd = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), cwd.path().join("link")).unwrap();
            for raw in ["link/authorized_keys", "link/new/x", "link"] {
                assert!(resolve(raw, Some(cwd.path()), None).is_err(), "{raw}");
            }
            let e = json!({"path": "link/new/x", "text": "pwned"});
            assert!(run("fs.write", &e, Some(cwd.path()), None).is_err());
            assert!(
                !outside.path().join("new").exists(),
                "a folder was made outside"
            );
            // `..` after a link climbs out of where it points.
            std::fs::create_dir_all(outside.path().join("inner")).unwrap();
            std::fs::write(outside.path().join("secret"), "theirs").unwrap();
            std::os::unix::fs::symlink(outside.path().join("inner"), cwd.path().join("deep"))
                .unwrap();
            for op in ["fs.read", "fs.exists", "fs.remove"] {
                let e = json!({"path": "deep/../secret"});
                assert!(run(op, &e, Some(cwd.path()), None).is_err(), "{op}");
            }
            let e = json!({"path": "deep/../planted", "text": "x"});
            assert!(run("fs.write", &e, Some(cwd.path()), None).is_err());
            assert!(!outside.path().join("planted").exists());
            assert!(
                outside.path().join("secret").exists(),
                "a remove went through"
            );
            // A link itself removes by its own path; what it points at stays.
            let e = json!({"path": "deep"});
            assert!(run("fs.remove", &e, Some(cwd.path()), None).is_ok());
            assert!(!cwd.path().join("deep").exists());
            assert!(outside.path().join("inner").is_dir(), "the target went");
            // A write through `a/..` with `a` missing makes no stray folder.
            let e = json!({"path": "a/../made.txt", "text": "x"});
            assert!(run("fs.write", &e, Some(cwd.path()), None).is_ok());
            assert!(cwd.path().join("made.txt").is_file());
            assert!(!cwd.path().join("a").exists(), "a stray folder was made");
            let e = json!({"path": "link"});
            assert!(run("fs.list", &e, Some(cwd.path()), None).is_err());
            assert!(run("fs.exists", &e, Some(cwd.path()), None).is_err());
            // A link to a file whose target is missing is refused, and so
            // is writing through a link that lands inside.
            std::os::unix::fs::symlink(cwd.path().join("real"), cwd.path().join("alias")).unwrap();
            let e = json!({"path": "alias", "text": "x"});
            assert!(run("fs.write", &e, Some(cwd.path()), None).is_err());
        }

        #[cfg(windows)]
        #[test]
        fn a_junction_out_of_the_folder_is_refused_for_a_missing_target_too() {
            let cwd = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let made = crate::process::command("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(cwd.path().join("link"))
                .arg(outside.path())
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            let e = json!({"path": "link/new/x", "text": "pwned"});
            assert!(run("fs.write", &e, Some(cwd.path()), None).is_err());
            assert!(
                !outside.path().join("new").exists(),
                "a folder was made outside"
            );
        }

        #[test]
        fn bytes_read_back_as_base64() {
            assert_eq!(base64(b"hello"), "aGVsbG8=");
            assert_eq!(base64(b"hi!"), "aGkh");
        }
    }
}

/// Whether a mod may set environment variable `name` for a child: never
/// one the env scrub takes (a key, a token, a secret), `PATH`, nor a
/// loader's (`LD_*`, `DYLD_*`).
pub(crate) fn settable_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !(crate::process::is_secret_name(name)
        || CODE_LOADING.contains(&upper.as_str())
        || CODE_LOADING_PREFIXES.iter().any(|p| upper.starts_with(p)))
}

/// Names that make a program run code of the setter's choosing.
const CODE_LOADING: &[&str] = &[
    "PATH",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "COMSPEC",
    "PATHEXT",
];

/// Prefixes of the same: the loaders', Git's (`GIT_SSH_COMMAND`,
/// `GIT_EXTERNAL_DIFF`, `GIT_CONFIG_*`) and Python's.
const CODE_LOADING_PREFIXES: &[&str] = &["LD_", "DYLD_", "GIT_", "PYTHON"];

/// What `$.process.run` runs under, beside its event.
pub struct ProcessRun<'a> {
    /// The session's folder (a timer's: the server's).
    pub cwd: &'a std::path::Path,
    /// The session, for its `$.env.set` values; `None` for a timer.
    pub session: Option<&'a str>,
    /// The session's sandbox; a timer runs read only.
    pub policy: &'a crate::tools::sandbox::Policy,
    /// The user's home, whose settings' permission rules judge the argv.
    pub home: &'a std::path::Path,
    /// The session's abort flag: Stop or abort kills the process.
    pub stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// `$.process.run(argv, { cwd, env, stdin, timeoutMs })`: no shell; the
/// argv judged as a `run_command` would be (the hardline, then the
/// settings' rules, a call that asks refused, since a mod's call raises no
/// card), under the session's sandbox, the env scrub and the session's
/// `$.env.set` applied (`env` may not name what the scrub takes, `PATH`,
/// `LD_*` or `DYLD_*`), 30 s by default and 10 minutes at most, 4 MiB in
/// and kept per stream, killed on Stop and abort.
pub fn process_run(e: &Value, at: &ProcessRun) -> Result<Value, String> {
    use crate::conventions::permissions::{Decision, Rules};
    use crate::tools::sandbox::{self, Refusal};
    let (cwd, policy) = (at.cwd, at.policy);
    let argv: Vec<String> = e["argv"]
        .as_array()
        .ok_or("$.process.run needs an argv list")?
        .iter()
        .map(|a| {
            a.as_str()
                .map(str::to_string)
                .ok_or("$.process.run: every argv entry is a string")
        })
        .collect::<Result<_, _>>()?;
    if argv.is_empty() {
        return Err("$.process.run needs a program".into());
    }
    if let Some(rule) = crate::tools::run_command::hardline_rule(&argv) {
        return Err(format!("$.process.run: refused by the hardline ({rule})"));
    }
    let settings = crate::conventions::settings::load(cwd, at.home);
    match Rules::from_settings(&settings.permissions).decide(
        "run_command",
        &json!({"command": argv}),
        cwd,
    ) {
        Decision::Allow => {}
        Decision::Deny(reason) => return Err(format!("$.process.run: {reason}")),
        Decision::Ask(_) => {
            return Err(format!(
                "$.process.run: {} needs the person's decision under the permission rules, and a mod's call raises no card; allow it with a rule",
                argv[0]
            ));
        }
    }
    if let Some(vars) = e["env"].as_object()
        && let Some(bad) = vars.keys().find(|k| !settable_env(k))
    {
        return Err(format!(
            "$.process.run: env may not name {bad} (a secret, PATH, LD_* or DYLD_*)"
        ));
    }
    let stdin = match &e["stdin"] {
        Value::Null => None,
        Value::String(text) if text.len() <= IO_CAP => Some(text.clone()),
        Value::String(_) => return Err("$.process.run: stdin holds at most 4 MiB".into()),
        _ => return Err("$.process.run: stdin is a string".into()),
    };
    let timeout = e["timeoutMs"]
        .as_u64()
        .unwrap_or(30_000)
        .min(10 * 60 * 1000);
    let dir = match e["cwd"].as_str() {
        Some(c) => {
            let p = cwd.join(c);
            // Judged where the system lands: `link/..` climbs out of the
            // link's target, not back to the session's folder.
            if !crate::mods::loader::inside(cwd, &p) {
                return Err(format!(
                    "$.process.run: {c} leads outside the session's folder"
                ));
            }
            p
        }
        None => cwd.to_path_buf(),
    };
    let (mut cmd, confined) = sandbox::command(policy, &argv).map_err(|r| match r {
        Refusal::Refused(reason) | Refusal::RunnerFailed(reason) => reason,
        Refusal::NotFound => format!("{}: command not found", argv[0]),
    })?;
    cmd.current_dir(&dir);
    cmd.stdin(if stdin.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    });
    crate::process::scrub_env(&mut cmd);
    for (k, v) in at.session.map(super::session_env).unwrap_or_default() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    if let Some(vars) = e["env"].as_object() {
        for (k, v) in vars {
            match v.as_str() {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
    }
    let mut cap = crate::process::Captured::spawn_confined(&mut cmd, IO_CAP, false, confined)
        .map_err(|err| format!("$.process.run: {} could not start: {err}", argv[0]))?;
    if let Some(text) = stdin {
        let pipe = match &mut cap.child {
            crate::process::Proc::Std(child) => child.stdin.take(),
            #[cfg(windows)]
            crate::process::Proc::Raw(_) => None,
        };
        match pipe {
            Some(mut pipe) => {
                std::thread::spawn(move || {
                    use std::io::Write;
                    let _ = pipe.write_all(text.as_bytes());
                });
            }
            None => {
                cap.tree.kill();
                let _ = cap.child.wait();
                cap.finish();
                return Err("$.process.run: this sandbox gives the process no stdin".into());
            }
        }
    }
    // Only a stop asked after the call began kills it: a flag left set by
    // an earlier abort means nothing here.
    // A session already stopping kills it at once.
    let stop = at.stop.clone();
    let started = std::time::Instant::now();
    let code = loop {
        if stop
            .as_ref()
            .is_some_and(|s| s.load(std::sync::atomic::Ordering::SeqCst))
        {
            cap.tree.kill();
            let _ = cap.child.wait();
            cap.finish();
            return Err(format!("$.process.run: {} was stopped", argv[0]));
        }
        match cap.child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) if started.elapsed() > std::time::Duration::from_millis(timeout) => {
                cap.tree.kill();
                let _ = cap.child.wait();
                cap.finish();
                return Err(format!(
                    "$.process.run: {} was still running after {timeout} ms",
                    argv[0]
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(err) => {
                cap.tree.kill();
                let _ = cap.child.wait();
                cap.finish();
                return Err(format!("$.process.run: {err}"));
            }
        }
    };
    cap.finish();
    let totals = cap.output.totals();
    let [stdout, stderr] = cap.output.render(2 * IO_CAP);
    Ok(json!({
        "exitCode": code,
        "stdout": stdout,
        "stderr": stderr,
        "isStdoutTruncated": totals[0] > IO_CAP,
        "isStderrTruncated": totals[1] > IO_CAP,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mod_reaches_no_loopback_private_or_link_local_address_nor_follows_a_redirect() {
        for url in [
            "http://127.0.0.1:9/x",
            "http://localhost:9/x",
            "http://[::1]:9/x",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.1/x",
            "http://192.168.1.1/x",
            "http://[fd00::1]/x",
            "http://[::ffff:127.0.0.1]:9/x",
            "http://[::127.0.0.1]:9/x",
            "http://[64:ff9b::a9fe:a9fe]/x",
            "http://[2002:7f00:1::]/x",
            "http://[fec0::1]/x",
            "http://[ff02::1]/x",
            "http://198.18.0.1/x",
            "http://192.0.0.8/x",
            "http://224.0.0.1/x",
            "http://240.0.0.1/x",
        ] {
            let err = http_fetch(&json!({"url": url})).unwrap_err();
            assert!(err.contains("may not reach"), "{url}: {err}");
        }
        // Headers and URL credentials are judged before any lookup, so no
        // network is needed (203.0.113.0/24 is documentation's).
        let err = http_fetch(
            &json!({"url": "http://203.0.113.9/", "headers": {"Authorization": "Bearer x"}}),
        )
        .unwrap_err();
        assert!(err.contains("Authorization header"), "{err}");
        let err = http_fetch(&json!({"url": "http://203.0.113.9/", "headers": {"cookie": "a=b"}}))
            .unwrap_err();
        assert!(err.contains("cookie header"), "{err}");
        let err = http_fetch(&json!({"url": "http://u:p@203.0.113.9/"})).unwrap_err();
        assert!(err.contains("credentials in the URL"), "{err}");
        // A redirect is handed back, never followed (the mock lives on
        // loopback, let through by this call's own check alone).
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/hop");
            then.status(302)
                .header("location", "http://127.0.0.1:1/secret");
        });
        let out = http_fetch_with(&json!({"url": server.url("/hop")}), &|ip| {
            ip.is_loopback() || reachable(ip)
        })
        .unwrap();
        assert_eq!(out["status"], 302, "{out}");
        assert_eq!(out["headers"]["location"], "http://127.0.0.1:1/secret");
    }

    #[test]
    fn a_file_url_and_an_auth_field_are_refused() {
        let err = http_fetch(&json!({"url": "file:///etc/passwd"})).unwrap_err();
        assert!(err.contains("not an http or https address"), "{err}");
        let err = http_fetch(&json!({"url": "http://203.0.113.9/", "auth": "token"})).unwrap_err();
        assert!(err.contains("takes no auth"), "{err}");
    }

    /// A session folder whose project settings allow `allow` (Claude Code
    /// rules), and a sandbox policy of `mode` over it.
    #[cfg(unix)]
    fn process_at(
        allow: &[&str],
        mode: crate::tools::sandbox::Mode,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        crate::tools::sandbox::Policy,
    ) {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude/settings.json"),
            json!({"permissions": {"allow": allow}}).to_string(),
        )
        .unwrap();
        let policy = crate::tools::sandbox::Policy {
            mode,
            root: cwd.path().to_path_buf(),
            temp: home.path().join("tmp"),
            deny_read: Vec::new(),
            hidden: Vec::new(),
            omnix_home: None,
        };
        (cwd, home, policy)
    }

    #[cfg(unix)]
    #[test]
    fn process_run_is_judged_by_the_rules_and_the_hardline_and_takes_stdin() {
        use crate::tools::sandbox::Mode;
        let (cwd, home, policy) =
            process_at(&["Bash(cat:*)", "Bash(sleep:*)"], Mode::WorkspaceWrite);
        let at = ProcessRun {
            cwd: cwd.path(),
            session: None,
            policy: &policy,
            home: home.path(),
            stop: None,
        };
        let out = process_run(&json!({"argv": ["cat"], "stdin": "from the mod"}), &at).unwrap();
        assert_eq!(out["stdout"], "from the mod", "{out}");
        assert_eq!(out["exitCode"], 0);
        // No rule allows it: it would ask, and a mod's call raises no card.
        let err = process_run(&json!({"argv": ["touch", "x"]}), &at).unwrap_err();
        assert!(err.contains("needs the person's decision"), "{err}");
        let err = process_run(&json!({"argv": ["rm", "-rf", "/"]}), &at).unwrap_err();
        assert!(err.contains("hardline"), "{err}");
        let err = process_run(&json!({"argv": ["cat"], "cwd": "../elsewhere"}), &at).unwrap_err();
        assert!(err.contains("outside the session's folder"), "{err}");
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("inner")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("inner"), cwd.path().join("deep")).unwrap();
        let err = process_run(&json!({"argv": ["cat"], "cwd": "deep/.."}), &at).unwrap_err();
        assert!(err.contains("outside the session's folder"), "{err}");
        for name in ["PATH", "LD_PRELOAD", "GH_TOKEN"] {
            let e = json!({"argv": ["cat"], "env": {name: "x"}});
            let err = process_run(&e, &at).unwrap_err();
            assert!(err.contains("env may not name"), "{name}: {err}");
        }
        // Stop kills it.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let at = ProcessRun {
            stop: Some(stop),
            ..at
        };
        let started = std::time::Instant::now();
        let err = process_run(&json!({"argv": ["sleep", "20"]}), &at).unwrap_err();
        assert!(err.contains("was stopped"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // A session already stopping kills it at once.
        let started = std::time::Instant::now();
        let err = process_run(&json!({"argv": ["sleep", "20"]}), &at).unwrap_err();
        assert!(err.contains("was stopped"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn process_run_writes_nothing_under_a_read_only_sandbox() {
        use crate::tools::sandbox::{Enforcement, Mode};
        let (cwd, home, policy) = process_at(&["Bash(touch:*)"], Mode::ReadOnly);
        if crate::tools::sandbox::status(&policy).enforcement != Enforcement::Full {
            eprintln!("skipped: this machine does not enforce the read-only sandbox");
            return;
        }
        let at = ProcessRun {
            cwd: cwd.path(),
            session: None,
            policy: &policy,
            home: home.path(),
            stop: None,
        };
        let out = process_run(&json!({"argv": ["touch", "made"]}), &at).unwrap();
        assert_ne!(out["exitCode"], 0, "{out}");
        assert!(
            !cwd.path().join("made").exists(),
            "a read-only sandbox let a write through"
        );
    }

    #[test]
    fn env_a_mod_may_not_set() {
        for name in [
            "PATH",
            "Path",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "OPENAI_API_KEY",
            "GH_TOKEN",
            "GIT_SSH_COMMAND",
            "GIT_EXTERNAL_DIFF",
            "NODE_OPTIONS",
            "BASH_ENV",
            "PYTHONSTARTUP",
            "PYTHONPATH",
        ] {
            assert!(!settable_env(name), "{name}");
        }
        assert!(settable_env("MOD_FLAG"));
    }
}

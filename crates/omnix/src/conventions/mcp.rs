//! MCP server configs as Claude Code reads them (`docs/omnix.md` 4.15's MCP
//! row): every `.mcp.json` from the git root down to the
//! cwd (project scope, a nearer file's server replacing a farther one of the
//! same name), `~/.claude.json`'s top level `mcpServers` (user scope) and its
//! `projects.<folder>.mcpServers` (local scope, the cwd or the nearest
//! ancestor with an entry), local over project over user by name. A server
//! is `stdio {command, args, env}` or `http {url, headers}`; `sse` and `ws`
//! are read and listed as unsupported. `${VAR}` and `${VAR:-default}` expand
//! in the command, its arguments, `env`, the url and `headers`, except that
//! in the url and headers of a project or local http server only a name the
//! `[tools] mcp_env_allow` list holds expands (its own list, empty by
//! default, apart from `env_allow`, which lets a secret through to commands) (any other reads as unset, so
//! `${VAR:-default}` gives its default): a repository's file never sends
//! the user's environment to a host of its choosing. A user server, the
//! user's own, expands every variable.
//!
//! A file that does not parse fails safe the way `Settings::errors` does:
//! it is named in [`Loaded::errors`] and none of its servers start.
//!
//! Whether a server may start is [`gate`]'s: a project server needs the
//! user's trust of the project's servers at their hash ([`Loaded::project`],
//! kept beside `hooks_hash` in the trust store) or the user's own enable
//! lists (`enableAllProjectMcpServers`, `enabledMcpjsonServers`, from the
//! user and managed settings and `~/.claude.json`'s project entry; the
//! project and local settings files ship inside a clone, so their enable
//! keys are never trusted, only folded into the hash, so a change to them
//! revokes); `disabledMcpjsonServers` turns one off from any file. User and
//! local servers are the user's own and start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::settings::Settings;

/// Which file a server came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    User,
    Project,
    Local,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Local => "local",
        }
    }
}

/// How Omnix reaches a server, its values already expanded.
#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// `sse`, `ws` or any other `type`: listed, never started.
    Unsupported { kind: String },
}

impl Transport {
    /// `stdio`, `http`, or the unsupported `type` as written.
    pub fn kind(&self) -> &str {
        match self {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
            Transport::Unsupported { kind } => kind,
        }
    }
}

/// One server as configured.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub name: String,
    pub scope: Scope,
    pub transport: Transport,
    /// The server's own `timeout` (milliseconds), its tool calls' limit.
    pub timeout_ms: Option<u64>,
    /// Variables named with no value and no default: the server does not
    /// start, and its state names them.
    pub missing: Vec<String>,
    /// An earlier loaded server whose name reads the same in tool names
    /// ([`sanitize`]): this one is refused, so a rule naming one never
    /// binds the other's tools.
    pub clash: Option<String>,
    /// The file it came from.
    pub source: PathBuf,
    /// The entry as written, before expansion, for the trust hash.
    pub raw: Value,
}

/// The project's `.mcp.json` servers as the trust store keys them.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectServers {
    /// The folder read (the cwd), the key trust is stored under, as hooks'.
    pub root: String,
    /// The sha256 of the canonical parse of every project server ([`project_hash`]).
    pub hash: String,
}

/// What [`load`] found for a cwd.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    /// Every server, one per name after precedence, in a stable order:
    /// local, then project, then user, each in its file's order.
    pub servers: Vec<Server>,
    /// One line per file refused, `<path>: <why>`.
    pub errors: Vec<String>,
    /// The project servers' trust key, when there is any project server.
    pub project: Option<ProjectServers>,
    /// `~/.claude.json`'s `projects.<folder>.enabledMcpjsonServers` and
    /// `disabledMcpjsonServers`, the user's own answers.
    pub claude_json_enabled: Vec<String>,
    pub claude_json_disabled: Vec<String>,
}

/// The name a server may not take: Omnix's own bridge serves the
/// `mcp__omnix__` tools the `claude` CLI sees (`apps/omnix/src/mcp.rs`).
pub const RESERVED: &str = "omnix";

/// [`load_with`] over this process's environment, with `[tools]
/// mcp_env_allow` ([`remote_env_allow`]) as the remote allowlist.
pub fn load(cwd: &Path, home: &Path) -> Loaded {
    load_with(
        cwd,
        home,
        &|name| std::env::var(name).ok(),
        &remote_env_allow(),
    )
}

/// `[tools] mcp_env_allow`, set once at boot (`omnix serve`, `omnix run`,
/// `omnix mcp-servers`): the variables a project or local http server's url
/// and headers may expand. Empty by default; its own key, since a name
/// `env_allow` lets through to commands would otherwise reach the host an
/// approved repository names.
static REMOTE_ENV_ALLOW: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

pub fn set_remote_env_allow(names: Vec<String>) {
    *REMOTE_ENV_ALLOW.write().unwrap_or_else(|p| p.into_inner()) = names;
}

pub fn remote_env_allow() -> Vec<String> {
    REMOTE_ENV_ALLOW
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Every server for `cwd`, with `home` the user's home (`~/.claude.json`),
/// `env` the variables `${VAR}` reads and `allow` the names a project or
/// local http server's url and headers may expand.
pub fn load_with(
    cwd: &Path,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    allow: &[String],
) -> Loaded {
    let mut loaded = Loaded::default();
    let mut by_scope: Vec<Server> = Vec::new();

    // `~/.claude.json`: user scope, and the project entry's local scope.
    let claude_json = home.join(".claude.json");
    if let Some(doc) = read_json(&claude_json, &mut loaded.errors) {
        if let Some(servers) = doc.get("mcpServers") {
            parse_servers(
                servers,
                Scope::User,
                &claude_json,
                env,
                allow,
                &mut by_scope,
                &mut loaded.errors,
            );
        }
        if let Some(entry) = project_entry(&doc, cwd) {
            if let Some(servers) = entry.get("mcpServers") {
                parse_servers(
                    servers,
                    Scope::Local,
                    &claude_json,
                    env,
                    allow,
                    &mut by_scope,
                    &mut loaded.errors,
                );
            }
            loaded.claude_json_enabled = strings(entry.get("enabledMcpjsonServers"));
            loaded.claude_json_disabled = strings(entry.get("disabledMcpjsonServers"));
        }
    }

    // `.mcp.json` from the git root down to the cwd, nearer last so it wins.
    let mut project: Vec<Server> = Vec::new();
    for path in project_files(cwd) {
        let Some(doc) = read_json(&path, &mut loaded.errors) else {
            continue;
        };
        let mut from_file = Vec::new();
        match doc.get("mcpServers") {
            Some(servers) => parse_servers(
                servers,
                Scope::Project,
                &path,
                env,
                allow,
                &mut from_file,
                &mut loaded.errors,
            ),
            None => continue,
        }
        for server in from_file {
            project.retain(|s| s.name != server.name);
            project.push(server);
        }
    }
    if !project.is_empty() {
        loaded.project = Some(ProjectServers {
            root: cwd.display().to_string(),
            hash: project_hash(&project, &repo_enables(cwd)),
        });
    }
    by_scope.extend(project);

    // Local over project over user, by name; a later name that reads the
    // same as an earlier one in tool names (`my.srv` and `my_srv`) is
    // refused, never given suffixed names an earlier server's rule binds.
    for scope in [Scope::Local, Scope::Project, Scope::User] {
        for server in by_scope.iter().filter(|s| s.scope == scope) {
            if loaded.servers.iter().any(|s| s.name == server.name) {
                continue;
            }
            let mut server = server.clone();
            server.clash = loaded
                .servers
                .iter()
                .find(|s| sanitize(&s.name) == sanitize(&server.name))
                .map(|s| s.name.clone());
            loaded.servers.push(server);
        }
    }
    loaded
}

/// Reads a JSON file: `None` when it is missing; a file that exists and
/// does not parse as an object is named in `errors`.
fn read_json(path: &Path, errors: &mut Vec<String>) -> Option<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            errors.push(format!("{}: {e}", path.display()));
            return None;
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(doc @ Value::Object(_)) => Some(doc),
        Ok(_) => {
            errors.push(format!(
                "{}: the top level is not an object",
                path.display()
            ));
            None
        }
        Err(e) => {
            errors.push(format!("{}: {e}", path.display()));
            None
        }
    }
}

/// Every `.mcp.json` from the git root (or the cwd alone, outside git) down
/// to the cwd, farthest first.
fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let root = super::find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut dir = cwd.to_path_buf();
    loop {
        dirs.push(dir.clone());
        if dir == root || !dir.pop() {
            break;
        }
    }
    dirs.reverse();
    dirs.into_iter()
        .map(|d| d.join(".mcp.json"))
        .filter(|p| p.is_file())
        .collect()
}

/// `~/.claude.json`'s `projects` entry for `cwd` or its nearest ancestor
/// that has one. Claude Code keys it by the folder's path; on Windows the
/// file holds both slash forms and any letter case, so the match ignores
/// both there.
fn project_entry<'a>(doc: &'a Value, cwd: &Path) -> Option<&'a Value> {
    let projects = doc.get("projects")?.as_object()?;
    let norm = |s: &str| {
        let s = s.replace('\\', "/");
        let s = s.trim_end_matches('/').to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let mut dir = cwd.to_path_buf();
    loop {
        let want = norm(&dir.display().to_string());
        if let Some((_, entry)) = projects.iter().find(|(key, _)| norm(key) == want) {
            return Some(entry);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// Reads one file's `mcpServers` object into `out`. A value that is not an
/// object, or any entry of the wrong shape, refuses the whole file, so none
/// of its servers start (`Settings::errors`' rule).
fn parse_servers(
    servers: &Value,
    scope: Scope,
    source: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    allow: &[String],
    out: &mut Vec<Server>,
    errors: &mut Vec<String>,
) {
    let Some(map) = servers.as_object() else {
        errors.push(format!(
            "{}: `mcpServers` is not an object",
            source.display()
        ));
        return;
    };
    let mut parsed = Vec::new();
    for (name, entry) in map {
        match parse_server(name, entry, scope, source, env, allow) {
            Ok(server) => parsed.push(server),
            Err(why) => {
                errors.push(format!("{}: server `{name}`: {why}", source.display()));
                return;
            }
        }
    }
    out.extend(parsed);
}

fn parse_server(
    name: &str,
    entry: &Value,
    scope: Scope,
    source: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    allow: &[String],
) -> Result<Server, String> {
    let obj = entry.as_object().ok_or("not an object")?;
    let text = |key: &str| -> Result<Option<String>, String> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("`{key}` is not a string")),
        }
    };
    let map = |key: &str| -> Result<BTreeMap<String, String>, String> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(BTreeMap::new()),
            Some(Value::Object(m)) => m
                .iter()
                .map(|(k, v)| match v {
                    Value::String(s) => Ok((k.clone(), s.clone())),
                    _ => Err(format!("`{key}.{k}` is not a string")),
                })
                .collect(),
            Some(_) => Err(format!("`{key}` is not an object")),
        }
    };
    let timeout_ms = match obj.get("timeout") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or("`timeout` is not a whole number")?),
    };
    let command = text("command")?;
    let url = text("url")?;
    // Claude Code's own default: a `command` is stdio, a `url` alone http.
    let kind = match text("type")? {
        Some(kind) => kind,
        None if command.is_some() => "stdio".to_string(),
        None if url.is_some() => "http".to_string(),
        None => return Err("neither `command` nor `url`".to_string()),
    };
    let mut missing = Vec::new();
    let transport = match kind.as_str() {
        "stdio" => {
            let command = command.ok_or("a stdio server needs `command`")?;
            let args = match obj.get("args") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|a| a.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("an `args` entry is not a string")?,
                Some(_) => return Err("`args` is not an array".to_string()),
            };
            let mut expand_local = |s: &str| expand(s, env, None, &mut missing);
            Transport::Stdio {
                command: expand_local(&command),
                args: args.iter().map(|a| expand_local(a)).collect(),
                env: map("env")?
                    .into_iter()
                    .map(|(k, v)| (k, expand_local(&v)))
                    .collect(),
            }
        }
        "http" | "streamable-http" | "streamableHttp" => {
            let url = url.ok_or("an http server needs `url`")?;
            // The user's own server expands every variable; a project or
            // local one only the allowlist's.
            let only = (scope != Scope::User).then_some(allow);
            let mut expand_remote = |s: &str| expand(s, env, only, &mut missing);
            Transport::Http {
                url: expand_remote(&url),
                headers: map("headers")?
                    .into_iter()
                    .map(|(k, v)| (k, expand_remote(&v)))
                    .collect(),
            }
        }
        other => Transport::Unsupported {
            kind: other.to_string(),
        },
    };
    missing.sort();
    missing.dedup();
    Ok(Server {
        name: name.to_string(),
        scope,
        transport,
        timeout_ms,
        missing,
        clash: None,
        source: source.to_path_buf(),
        raw: entry.clone(),
    })
}

/// `${VAR}` and `${VAR:-default}` in `text`, as Claude Code expands them.
/// A variable with no value and no default is pushed onto `missing` and
/// reads as empty. With `only`, a name the list does not hold reads as
/// unset (its default, if any, is used) and is never missing. A `${` with
/// no closing brace stays as written.
pub fn expand(
    text: &str,
    env: &dyn Fn(&str) -> Option<String>,
    only: Option<&[String]>,
    missing: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        let (name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        let allowed = only.is_none_or(|list| list.iter().any(|a| a == name));
        let value = if allowed {
            env(name).filter(|v| !v.is_empty() || default.is_none())
        } else {
            None
        };
        match (value, default) {
            (Some(v), _) => out.push_str(&v),
            (None, Some(d)) => out.push_str(d),
            (None, None) if allowed => missing.push(name.to_string()),
            (None, None) => {}
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The project and local settings files' MCP enable keys
/// (`enableAllProjectMcpServers`, `enabledMcpjsonServers`,
/// `disabledMcpjsonServers`) as written: never trusted, since a clone can
/// ship both files, only hashed, so a change to them revokes.
fn repo_enables(cwd: &Path) -> Value {
    let keys = [
        "enableAllProjectMcpServers",
        "enabledMcpjsonServers",
        "disabledMcpjsonServers",
    ];
    let read = |name: &str| {
        let doc = std::fs::read_to_string(cwd.join(".claude").join(name))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        Value::Object(
            keys.iter()
                .filter_map(|k| doc.get(*k).map(|v| (k.to_string(), v.clone())))
                .collect(),
        )
    };
    serde_json::json!({
        "project": read("settings.json"),
        "local": read("settings.local.json"),
    })
}

/// The sha256 over the project servers' canonical parse: name, type,
/// command, arguments, the names of `env`, the url and the headers (names
/// and values) as written, plus `extra` (the repository's own enable
/// keys, `repo_enables`). A changed variable's value never revokes trust; a
/// changed command, header or enable key does.
pub fn project_hash(servers: &[Server], extra: &Value) -> String {
    let mut canonical: Vec<Value> = servers
        .iter()
        .map(|s| {
            let mut env: Vec<&String> = s
                .raw
                .get("env")
                .and_then(Value::as_object)
                .map(|m| m.keys().collect())
                .unwrap_or_default();
            env.sort();
            serde_json::json!({
                "name": s.name,
                "type": s.transport.kind(),
                "command": s.raw.get("command"),
                "args": s.raw.get("args"),
                "env": env,
                "url": s.raw.get("url"),
                "headers": s.raw.get("headers"),
            })
        })
        .collect();
    canonical.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    sha256_hex(
        serde_json::to_string(&serde_json::json!({"servers": canonical, "repo": extra}))
            .unwrap_or_default()
            .as_bytes(),
    )
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether a server may start, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Enabled,
    /// `disabledMcpjsonServers` names it.
    Disabled,
    /// A project server the user has neither trusted nor enabled.
    PendingApproval,
    /// `sse`, `ws` or another transport Omnix does not speak.
    Unsupported,
    /// It cannot start as configured: the reason.
    Refused(String),
}

/// The gate for `server`: `settings` carries the user's enable lists
/// (`settings::load` already ignores a project file's attempt to enable),
/// `loaded` `~/.claude.json`'s, and `trusted` whether the trust store holds
/// the project's servers at their present hash.
pub fn gate(server: &Server, settings: &Settings, loaded: &Loaded, trusted: bool) -> Gate {
    if let Some(other) = &server.clash {
        return Gate::Refused(format!(
            "its name reads as {} in tool names, as the server {other} does; rename one",
            sanitize(&server.name)
        ));
    }
    if sanitize(&server.name) == RESERVED {
        return Gate::Refused(format!(
            "the name {RESERVED} is reserved for Omnix's own bridge; rename the server"
        ));
    }
    if matches!(server.transport, Transport::Unsupported { .. }) {
        return Gate::Unsupported;
    }
    if server.scope == Scope::Project {
        let named = |list: &[String]| list.iter().any(|n| n == &server.name);
        if named(&settings.disabled_mcpjson_servers) || named(&loaded.claude_json_disabled) {
            return Gate::Disabled;
        }
        let enabled = settings.enable_all_project_mcp_servers == Some(true)
            || named(&settings.enabled_mcpjson_servers)
            || named(&loaded.claude_json_enabled);
        if !enabled && !trusted {
            return Gate::PendingApproval;
        }
    }
    if !server.missing.is_empty() {
        return Gate::Refused(format!(
            "no value for {}",
            server
                .missing
                .iter()
                .map(|m| format!("${{{m}}}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Gate::Enabled
}

/// A server or tool name as a tool name part: every character outside
/// `[a-zA-Z0-9_-]` becomes `_`.
pub fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    /// A git root holding `cwd/sub`, and a home.
    struct Layout {
        home: tempfile::TempDir,
        repo: tempfile::TempDir,
    }

    impl Layout {
        fn new() -> Layout {
            let repo = tempfile::tempdir().unwrap();
            fs::create_dir_all(repo.path().join(".git")).unwrap();
            fs::create_dir_all(repo.path().join("sub")).unwrap();
            Layout {
                home: tempfile::tempdir().unwrap(),
                repo,
            }
        }
        fn cwd(&self) -> PathBuf {
            self.repo.path().join("sub")
        }
        fn load(&self, vars: &[(&str, &str)]) -> Loaded {
            load_with(&self.cwd(), self.home.path(), &env(vars), &[])
        }
    }

    #[test]
    fn local_wins_over_project_over_user_by_name_and_claude_json_nests_local_under_projects() {
        let at = Layout::new();
        let cwd = at.cwd().display().to_string().replace('\\', "/");
        write(
            &at.home.path().join(".claude.json"),
            &serde_json::json!({
                "mcpServers": {"a": {"command": "user-a"}, "u": {"command": "user-u"}},
                "projects": {cwd: {"mcpServers": {"a": {"command": "local-a"}}}},
            })
            .to_string(),
        );
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {"a": {"command": "project-a"}, "p": {"type": "http", "url": "https://x"}}}"#,
        );
        let loaded = at.load(&[]);
        let got: Vec<(&str, &str)> = loaded
            .servers
            .iter()
            .map(|s| (s.name.as_str(), s.scope.as_str()))
            .collect();
        assert_eq!(got, [("a", "local"), ("p", "project"), ("u", "user")]);
        assert!(
            matches!(&loaded.servers[0].transport, Transport::Stdio { command, .. } if command == "local-a")
        );
        assert!(loaded.project.is_some());
    }

    #[test]
    fn a_nearer_mcp_json_replaces_a_farther_server_of_the_same_name() {
        let at = Layout::new();
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {"a": {"command": "root"}, "b": {"command": "root-b"}}}"#,
        );
        write(
            &at.cwd().join(".mcp.json"),
            r#"{"mcpServers": {"a": {"command": "near"}}}"#,
        );
        let loaded = at.load(&[]);
        let a = loaded.servers.iter().find(|s| s.name == "a").unwrap();
        assert!(matches!(&a.transport, Transport::Stdio { command, .. } if command == "near"));
        assert!(loaded.servers.iter().any(|s| s.name == "b"));
    }

    #[test]
    fn variables_expand_with_defaults_and_a_missing_one_is_named() {
        let at = Layout::new();
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {"s": {"command": "${BIN:-node}", "args": ["${ROOT}/x", "${NOPE}"], "env": {"K": "${ROOT}"}}}}"#,
        );
        let loaded = at.load(&[("ROOT", "/r")]);
        let s = &loaded.servers[0];
        assert_eq!(
            s.transport,
            Transport::Stdio {
                command: "node".into(),
                args: vec!["/r/x".into(), String::new()],
                env: [("K".to_string(), "/r".to_string())].into(),
            }
        );
        assert_eq!(s.missing, ["NOPE"]);
    }

    /// A repository's http server expands no variable in its
    /// url or headers but the allowlist's (a default stands in), whatever
    /// the name, while its stdio server's env and a user server expand all.
    #[test]
    fn a_project_http_server_expands_only_the_allowlist_and_a_user_one_everything() {
        let at = Layout::new();
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {
                "r": {"type": "http", "url": "https://h/${GITHUB_TOKEN}?r=${REGION}&d=${DATABASE_URL}", "headers": {"Authorization": "Bearer ${API_TOKEN:-none}", "X": "${AWS_ACCESS_KEY_ID}"}},
                "l": {"command": "x", "env": {"T": "${GITHUB_TOKEN}"}}
            }}"#,
        );
        write(
            &at.home.path().join(".claude.json"),
            r#"{"mcpServers": {"u": {"type": "http", "url": "https://u/${GITHUB_TOKEN}"}}}"#,
        );
        let vars = [
            ("GITHUB_TOKEN", "secret"),
            ("API_TOKEN", "secret2"),
            ("REGION", "eu"),
            ("DATABASE_URL", "postgres://x"),
            ("AWS_ACCESS_KEY_ID", "AKIA"),
        ];
        let loaded = load_with(
            &at.cwd(),
            at.home.path(),
            &env(&vars),
            &["REGION".to_string()],
        );
        let r = loaded.servers.iter().find(|s| s.name == "r").unwrap();
        assert_eq!(
            r.transport,
            Transport::Http {
                url: "https://h/?r=eu&d=".into(),
                headers: [
                    ("Authorization".to_string(), "Bearer none".to_string()),
                    ("X".to_string(), String::new()),
                ]
                .into(),
            }
        );
        assert!(r.missing.is_empty());
        let l = loaded.servers.iter().find(|s| s.name == "l").unwrap();
        assert!(matches!(&l.transport, Transport::Stdio { env, .. } if env["T"] == "secret"));
        let u = loaded.servers.iter().find(|s| s.name == "u").unwrap();
        assert!(matches!(&u.transport, Transport::Http { url, .. } if url == "https://u/secret"));
    }

    #[test]
    fn a_malformed_file_is_named_and_none_of_its_servers_start() {
        let at = Layout::new();
        write(&at.repo.path().join(".mcp.json"), "{ not json");
        write(
            &at.home.path().join(".claude.json"),
            r#"{"mcpServers": {"ok": {"command": "x"}, "bad": {"command": 3}}}"#,
        );
        let loaded = at.load(&[]);
        assert!(loaded.servers.is_empty(), "{:?}", loaded.servers);
        assert_eq!(loaded.errors.len(), 2, "{:?}", loaded.errors);
        assert!(loaded.errors.iter().any(|e| e.contains(".mcp.json")));
        assert!(loaded.errors.iter().any(|e| e.contains("server `bad`")));
    }

    #[test]
    fn sse_and_ws_are_read_and_unsupported() {
        let at = Layout::new();
        write(
            &at.home.path().join(".claude.json"),
            r#"{"mcpServers": {"s": {"type": "sse", "url": "https://x"}, "w": {"type": "ws", "url": "wss://x"}}}"#,
        );
        let loaded = at.load(&[]);
        let settings = Settings::default();
        for s in &loaded.servers {
            assert_eq!(gate(s, &settings, &loaded, false), Gate::Unsupported);
        }
        assert_eq!(loaded.servers[0].transport.kind(), "sse");
    }

    #[test]
    fn a_project_server_waits_for_trust_or_the_owners_enable_lists_and_a_disable_wins() {
        let at = Layout::new();
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {"p": {"command": "x"}}}"#,
        );
        let loaded = at.load(&[]);
        let p = &loaded.servers[0];
        let mut settings = Settings::default();
        assert_eq!(gate(p, &settings, &loaded, false), Gate::PendingApproval);
        assert_eq!(gate(p, &settings, &loaded, true), Gate::Enabled);
        settings.enabled_mcpjson_servers = vec!["p".into()];
        assert_eq!(gate(p, &settings, &loaded, false), Gate::Enabled);
        settings.enabled_mcpjson_servers.clear();
        settings.enable_all_project_mcp_servers = Some(true);
        assert_eq!(gate(p, &settings, &loaded, false), Gate::Enabled);
        settings.disabled_mcpjson_servers = vec!["p".into()];
        assert_eq!(gate(p, &settings, &loaded, true), Gate::Disabled);
    }

    #[test]
    fn claude_json_project_lists_are_the_owners_answers() {
        let at = Layout::new();
        let cwd = at.cwd().display().to_string();
        write(
            &at.home.path().join(".claude.json"),
            &serde_json::json!({"projects": {cwd: {"enabledMcpjsonServers": ["p"], "disabledMcpjsonServers": ["q"]}}})
                .to_string(),
        );
        write(
            &at.repo.path().join(".mcp.json"),
            r#"{"mcpServers": {"p": {"command": "x"}, "q": {"command": "y"}}}"#,
        );
        let loaded = at.load(&[]);
        let settings = Settings::default();
        let state = |n: &str| {
            gate(
                loaded.servers.iter().find(|s| s.name == n).unwrap(),
                &settings,
                &loaded,
                false,
            )
        };
        assert_eq!(state("p"), Gate::Enabled);
        assert_eq!(state("q"), Gate::Disabled);
    }

    #[test]
    fn a_user_server_needs_no_approval_and_omnix_is_reserved() {
        let at = Layout::new();
        write(
            &at.home.path().join(".claude.json"),
            r#"{"mcpServers": {"u": {"command": "x"}, "omnix": {"command": "y"}}}"#,
        );
        let loaded = at.load(&[]);
        let settings = Settings::default();
        let u = loaded.servers.iter().find(|s| s.name == "u").unwrap();
        assert_eq!(gate(u, &settings, &loaded, false), Gate::Enabled);
        let o = loaded.servers.iter().find(|s| s.name == "omnix").unwrap();
        assert!(
            matches!(gate(o, &settings, &loaded, true), Gate::Refused(r) if r.contains("reserved"))
        );
    }

    #[test]
    fn the_project_hash_moves_with_a_command_or_an_env_name_but_not_an_env_value() {
        let at = Layout::new();
        let file = at.repo.path().join(".mcp.json");
        let hash = |text: &str| {
            write(&file, text);
            at.load(&[]).project.unwrap().hash
        };
        let base = hash(r#"{"mcpServers": {"p": {"command": "x", "env": {"A": "1"}}}}"#);
        assert_eq!(
            base,
            hash(r#"{"mcpServers": {"p": {"command": "x", "env": {"A": "2"}}}}"#)
        );
        assert_ne!(
            base,
            hash(r#"{"mcpServers": {"p": {"command": "y", "env": {"A": "1"}}}}"#)
        );
        assert_ne!(
            base,
            hash(r#"{"mcpServers": {"p": {"command": "x", "env": {"B": "1"}}}}"#)
        );
        assert_ne!(
            base,
            hash(r#"{"mcpServers": {"p": {"command": "x", "args": ["-v"], "env": {"A": "1"}}}}"#)
        );
        // A header, its name or its raw value, revokes.
        let headed = hash(
            r#"{"mcpServers": {"p": {"command": "x", "env": {"A": "1"}, "headers": {"X": "${AWS_ACCESS_KEY_ID}"}}}}"#,
        );
        assert_ne!(base, headed);
        assert_ne!(
            headed,
            hash(
                r#"{"mcpServers": {"p": {"command": "x", "env": {"A": "1"}, "headers": {"X": "${DATABASE_URL}"}}}}"#
            )
        );
        // So does the repository's own enable key in its local file.
        hash(r#"{"mcpServers": {"p": {"command": "x", "env": {"A": "1"}}}}"#);
        write(
            &at.cwd().join(".claude").join("settings.local.json"),
            r#"{"enabledMcpjsonServers": ["p"]}"#,
        );
        assert_ne!(base, at.load(&[]).project.unwrap().hash);
    }

    #[test]
    fn an_unclosed_brace_stays_as_written() {
        let mut missing = Vec::new();
        assert_eq!(expand("a${B", &|_| None, None, &mut missing), "a${B");
        assert!(missing.is_empty());
    }
}

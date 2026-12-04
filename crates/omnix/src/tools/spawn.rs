//! `spawn_agent {task, description, subagent_type?, capability?, cwd?,
//! background?, isolation?, output_schema?, tasks?, max_parallel?}`
//! (`docs/omnix.md` 4.16): the child-agent tool, with `agent_wait`,
//! `agent_send` and `agent_stop` beside it, the ops a
//! parent runs on a child it spawned, and `agent_fork`, a child that inherits the caller's context. All
//! five are ops of the child agent connector, so the five own tools of
//! `docs/omnix.md` 1b stay five.
//!
//! It also takes `isolation: "worktree"` (the child works
//! in a git worktree of its own), `output_schema` (the child's answer is
//! checked against a JSON schema, `check_schema`, and retried once), and a
//! batch of `tasks` run at most `max_parallel` at once, adapted from
//! Hermes' `delegate_task` (`tools/delegate_tool.py`, its batch `tasks`;
//! `tools/delegation_output_schema.py`, its one correction turn) and Claude
//! Code's fork subagent; the code is Omnix's own.
//! `subagent_type` names a `.claude/agents` type
//! (`conventions::agents`), listed in the description as Claude Code's Agent
//! tool lists them, and `description`, required as there, is the child's
//! title. Gated the same way every other non-reader tool in `apps/omnix`
//! already is (`turn.rs`'s `Asking`, combined with `LocalTools`):
//! `Proposed` on first use, remembered tools aside, rather than gating
//! itself the way `BrainTools::remember` or `BrowserTools` do, since a
//! spawn call carries no instance state a fresh `SpawnTools` would need to
//! see again on resume (`find_parked_call`'s input alone is enough to
//! re-run it).
//!
//! Creating a session, resolving its conventions and running its first turn
//! all live in `apps/omnix`, not this library (`docs/omnix.md` 4.1: this
//! crate takes no workspace dependency), so the actual work is behind a
//! `Spawner` trait the app implements (`turn.rs`'s `AppSpawner`).

use std::time::Duration;

use serde_json::{Value, json};

use crate::conventions::agents::{self, Agent};
use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

/// What a spawn produced: the child's session id always, and its final
/// assistant text when the caller waited for it (`background: false`).
/// `text` is `None` for a background spawn: the parent gets no text until
/// the child ends, at which point it arrives as a synthetic `agent_done`
/// tool call and result on the parent's own log (`docs/omnix.md` 4.16).
#[derive(Debug, Clone, Default)]
pub struct SpawnOutcome {
    pub child_id: String,
    pub text: Option<String>,
    /// Fields the result carries beside `child_id` and `text`: a worktree
    /// child's `branch` and `changed_files`, a checked answer's `output`,
    /// a batch task's `aborted`.
    pub extra: serde_json::Map<String, Value>,
    /// Set when the child ran but its answer failed `output_schema` after
    /// its one retry: the sentence the result carries as its error.
    pub error: Option<String>,
}

/// A spawn's `isolation` as given: none, or `"worktree"`; any other value
/// (`"remote"`, which Claude Code also names) is refused.
pub fn isolation_asked(value: Option<&Value>) -> Result<Option<&'static str>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) if v == "worktree" => Ok(Some("worktree")),
        Some(_) => Err("isolation must be \"worktree\"".into()),
    }
}

/// The isolation a child runs with: the call's, else its agent file's
/// `isolation: worktree`. The spawn tool and a mod's `$.agent.spawn` both
/// decide it here.
pub fn isolation_for(
    asked: Option<&'static str>,
    agent: Option<&crate::conventions::agents::Agent>,
) -> Option<&'static str> {
    asked.or_else(|| {
        agent
            .and_then(|a| a.claude_fields.get("isolation"))
            .and_then(Value::as_str)
            .filter(|v| *v == "worktree")
            .map(|_| "worktree")
    })
}

/// The fork tool's name: a child that inherits the caller's context.
pub const FORK: &str = "agent_fork";

/// The most tasks one batch takes.
pub const TASKS_MAX: usize = 10;

/// One `spawn_agent` call, as `SpawnTools` read it.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnRequest<'a> {
    pub task: &'a str,
    /// The call's short description, the child's title as Claude Code
    /// heads a subagent with it.
    pub description: Option<&'a str>,
    pub capability: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub background: bool,
    /// The typed spawn's agent, whose prompt, tools and model hint the
    /// child runs on; `None` for an untyped (general-purpose) one.
    pub agent: Option<&'a Agent>,
    /// `Some("worktree")` for a child in a git worktree of its own, from
    /// the call or else the agent file's `isolation: worktree`.
    pub isolation: Option<&'a str>,
    /// The JSON schema the child's answer is checked against, an object.
    pub output_schema: Option<&'a Value>,
}

/// What `agent_wait` found: the child's turn ended, with its final text and
/// whether a Stop ended it, or the timeout passed first.
#[derive(Debug, Clone, PartialEq)]
pub enum Waited {
    Ended {
        text: Option<String>,
        aborted: bool,
        /// What a spawn's result carries beside its text
        /// (`SpawnOutcome::extra`, and `error` when its answer failed its
        /// schema).
        extra: serde_json::Map<String, Value>,
    },
    TimedOut,
}

/// What `agent_send` did with its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// A steer the running child takes at its next step.
    Queued,
    /// A new turn on a child whose turn had ended, handed back as a background child's.
    Resumed,
}

/// The ops beside `spawn_agent`, each on a child the caller spawned. A
/// session is offered them whenever it is offered `spawn_agent`
/// (`conventions::agents::Agent::allows`).
pub const CHILD_OPS: [&str; 3] = ["agent_wait", "agent_send", "agent_stop"];

/// `agent_wait`'s timeout when the call names none, and the most it takes.
pub const WAIT_DEFAULT_SECS: u64 = 30;
pub const WAIT_MAX_SECS: u64 = 600;

/// Implemented by the app: creates a child session with `parent` set to the
/// caller and `kind` `"agent"`, inheriting only the caller's deny rules and
/// directory bounds (`docs/omnix.md` 4.8), and runs the request's `task` as
/// its first turn, on the calling thread when `background` is `false`,
/// blocking until it ends, or on a fresh one otherwise.
pub trait Spawner: Send + Sync {
    fn spawn(&self, req: SpawnRequest<'_>) -> Result<SpawnOutcome, String>;

    /// `agent_fork`: a child whose log starts with the caller's items up
    /// to `from` (the latest when `None`), then runs `req.task`.
    fn fork(&self, req: SpawnRequest<'_>, from: Option<u64>) -> Result<SpawnOutcome, String> {
        let _ = (req, from);
        Err("this host cannot fork a child agent".into())
    }

    /// A batch of foreground spawns, at most `max_parallel` at once (the
    /// host's own cap when `None`), each answer in its request's place.
    /// One after another unless the host runs them together.
    fn batch(
        &self,
        reqs: Vec<SpawnRequest<'_>>,
        max_parallel: Option<usize>,
    ) -> Vec<Result<SpawnOutcome, String>> {
        let _ = max_parallel;
        reqs.into_iter().map(|r| self.spawn(r)).collect()
    }

    /// `agent_wait`: blocks until child `id`'s turn ends or `timeout`
    /// passes. The error is the call's refusal (not a child of the caller).
    fn wait(&self, id: &str, timeout: Duration) -> Result<Waited, String> {
        let _ = (id, timeout);
        Err("this host cannot wait on a child agent".into())
    }

    /// `agent_send`: queues `text` as a steer child `id` takes at its next
    /// step, or, for a child whose turn ended, starts a new turn on it.
    fn send(&self, id: &str, text: &str) -> Result<Sent, String> {
        let _ = (id, text);
        Err("this host cannot message a child agent".into())
    }

    /// `agent_stop`: stops child `id` and every session under it, the ids
    /// stopped deepest first and `id` last.
    fn stop(&self, id: &str) -> Result<Vec<String>, String> {
        let _ = id;
        Err("this host cannot stop a child agent".into())
    }
}

/// Whether a `spawn_agent` input asks for a background child: its
/// `background`, else Claude Code's `run_in_background`, as a bool, false
/// when missing or not a bool. The one reading of the flag, so the fork's
/// settle rule (`apps/omnix/src/session.rs`) never drifts from the spawn.
pub fn is_background(args: &Value) -> bool {
    args.get("background")
        .or_else(|| args.get("run_in_background"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The one tool this crate offers over a `Spawner`. `call` never gates the
/// call itself (no self-proposing, unlike `BrainTools::remember`): the
/// caller's own `Asking`-style wrapper decides whether this is a first use
/// that should park, exactly as it already does for `apply_patch` and
/// `run_command`.
pub struct SpawnTools<S: Spawner> {
    spawner: S,
    agents: Vec<Agent>,
}

impl<S: Spawner> SpawnTools<S> {
    /// `agents` are the types `subagent_type` may name (`agents::discover`,
    /// less any a deny rule names): an untyped call is `general-purpose`,
    /// so it runs only while that type is listed.
    pub fn new(spawner: S, agents: Vec<Agent>) -> SpawnTools<S> {
        SpawnTools { spawner, agents }
    }
}

impl<S: Spawner> ToolHandler for SpawnTools<S> {
    fn specs(&self) -> Vec<ToolSpec> {
        let op = |name: &str, description: &str, properties: Value, required: Value| ToolSpec {
            name: name.into(),
            description: description.into(),
            schema: json!({"type": "object", "properties": properties, "required": required}),
            strict: false,
            parallel_safe: false,
        };
        let id = json!({"type": "string", "description": "The child_id spawn_agent returned."});
        let isolation = json!({"type": "string", "enum": ["worktree"], "description": "worktree: the child works in a git worktree of its own and its answer names its branch."});
        let mut specs = vec![ToolSpec {
            name: "spawn_agent".into(),
            description: format!(
                "Spawns a child agent session to run a task. `background: true` returns the \
                 child's id at once; otherwise blocks until the child's turn ends and returns \
                 its final text. `tasks` runs a batch, one child per task, and returns every \
                 answer; `output_schema` makes the child answer with JSON matching it.\n\n{}",
                agents::types_text(&self.agents)
            ),
            schema: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string"},
                    "subagent_type": {"type": "string", "description": "The agent type to run the task as."},
                    "description": {"type": "string", "description": "A short (3-5 word) description of the task, the child's title."},
                    "capability": {"type": "string"},
                    "cwd": {"type": "string"},
                    "background": {"type": "boolean"},
                    "isolation": isolation,
                    "output_schema": {"type": "object", "description": "A JSON schema the child's final answer must match."},
                    "tasks": {
                        "type": "array",
                        "description": "A batch in place of `task`: one child per task, at most `max_parallel` at once.",
                        "items": {
                            "type": "object",
                            "properties": {"prompt": {"type": "string"}, "description": {"type": "string"}},
                            "required": ["prompt"],
                        },
                    },
                    "max_parallel": {"type": "integer"},
                },
                "required": ["description"],
            }),
            strict: false,
            parallel_safe: false,
        }];
        specs.push(op(
            "agent_wait",
            &format!(
                "Waits until a child agent this session spawned ends its turn and returns its final \
                 text, or returns `timed_out: true` after `timeout_secs` (default \
                 {WAIT_DEFAULT_SECS}, at most {WAIT_MAX_SECS})."
            ),
            json!({"id": id, "timeout_secs": {"type": "integer"}}),
            json!(["id"]),
        ));
        specs.push(op(
            "agent_send",
            "Sends a message to a child agent this session spawned: a running one reads it at \
             its next step, one that ended takes it as a new turn.",
            json!({"id": id, "text": {"type": "string"}}),
            json!(["id", "text"]),
        ));
        specs.push(op(
            "agent_stop",
            "Stops a child agent this session spawned, and every agent under it.",
            json!({"id": id}),
            json!(["id"]),
        ));
        specs.push(op(
            FORK,
            "Spawns a child agent that inherits this session's context up to now (or up to item \
             `from`), then runs `task`. Answers as spawn_agent does.",
            json!({
                "task": {"type": "string"},
                "description": {"type": "string", "description": "A short (3-5 word) description of the task, the child's title."},
                "from": {"type": "integer", "description": "The item of this session's log the child's context ends at."},
                "background": {"type": "boolean"},
                "isolation": isolation,
            }),
            json!(["task", "description"]),
        ));
        specs
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if CHILD_OPS.contains(&name) {
            return self.child_op(name, args);
        }
        if name != "spawn_agent" && name != FORK {
            return ToolOutcome::Denied(format!("unknown tool `{name}`"));
        }
        // Claude Code's own field names are taken too (`prompt`,
        // `run_in_background`), so a PreToolUse hook's `updatedInput`, which
        // it writes in that shape, still spawns.
        let field = |ours: &str, theirs: &str| args.get(ours).or_else(|| args.get(theirs));
        let task = field("task", "prompt").and_then(Value::as_str);
        let description = args
            .get("description")
            .and_then(Value::as_str)
            .filter(|d| !d.trim().is_empty());
        let capability = args.get("capability").and_then(Value::as_str);
        let cwd = args.get("cwd").and_then(Value::as_str);
        let background = is_background(args);
        let asked = match isolation_asked(args.get("isolation")) {
            Ok(asked) => asked,
            Err(reason) => return ToolOutcome::Denied(reason),
        };
        let output_schema = match args.get("output_schema") {
            None | Some(Value::Null) => None,
            Some(v) if v.is_object() => match unchecked_keyword(v, 0) {
                Some(keyword) => {
                    return ToolOutcome::Denied(format!(
                        "output_schema uses `{keyword}`, which the check does not read; leave it out"
                    ));
                }
                None => Some(v),
            },
            Some(_) => {
                return ToolOutcome::Denied("output_schema must be a JSON schema object".into());
            }
        };
        if name == FORK {
            let Some(task) = task else {
                return ToolOutcome::Denied("`agent_fork` needs a `task`".into());
            };
            let from = match args.get("from") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_u64() {
                    Some(n) => Some(n),
                    None => {
                        return ToolOutcome::Denied(
                            "from must be a whole number, an item of this session's log".into(),
                        );
                    }
                },
            };
            let req = SpawnRequest {
                task,
                description,
                capability: None,
                cwd: None,
                background,
                agent: None,
                isolation: asked,
                output_schema: None,
            };
            return answer(self.spawner.fork(req, from));
        }
        // `agents::Narrowed` refuses a type not listed before any hook
        // runs, but only against the call's original input: a PreToolUse
        // hook's `updatedInput` reaches here after it, so this refusal is
        // what stops a hook naming a type the list left out
        // (`workspace_parity.rs`'s
        // `a_hooks_updated_input_naming_an_unlisted_type_is_refused`).
        let agent = match agents::resolve(&self.agents, args) {
            Ok(agent) => agent,
            Err(reason) => return ToolOutcome::Denied(reason),
        };
        let isolation = isolation_for(asked, agent);
        let req = |task, description| SpawnRequest {
            task,
            description,
            capability,
            cwd,
            background,
            agent,
            isolation,
            output_schema,
        };
        if let Some(tasks) = args.get("tasks") {
            if task.is_some() {
                return ToolOutcome::Denied("give `task` or `tasks`, not both".into());
            }
            if background {
                return ToolOutcome::Denied(
                    "a batch waits for all its tasks; leave background out".into(),
                );
            }
            let parsed: Option<Vec<(&str, Option<&str>)>> = tasks
                .as_array()
                .filter(|l| (1..=TASKS_MAX).contains(&l.len()))
                .and_then(|l| {
                    l.iter()
                        .map(|t| {
                            let prompt = t.get("prompt").and_then(Value::as_str)?;
                            let description = t.get("description").and_then(Value::as_str);
                            Some((prompt, description))
                        })
                        .collect()
                });
            let Some(parsed) = parsed else {
                return ToolOutcome::Denied(format!(
                    "tasks must be a list of 1 to {TASKS_MAX} {{prompt, description}}"
                ));
            };
            let max_parallel = match args.get("max_parallel") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_u64().filter(|n| *n >= 1) {
                    Some(n) => Some(n as usize),
                    None => {
                        return ToolOutcome::Denied(
                            "max_parallel must be a whole number of at least 1".into(),
                        );
                    }
                },
            };
            let reqs = parsed.iter().map(|(p, d)| req(p, *d)).collect();
            let rows: Vec<Value> = self
                .spawner
                .batch(reqs, max_parallel)
                .into_iter()
                .zip(&parsed)
                .map(|(result, (_, description))| match result {
                    Ok(o) => {
                        let mut row = json!({
                            "child_id": o.child_id,
                            "description": description,
                            "text": o.text,
                        });
                        for (k, v) in o.extra {
                            row[k] = v;
                        }
                        if let Some(error) = o.error {
                            row["error"] = json!(error);
                        }
                        row
                    }
                    Err(error) => {
                        json!({"child_id": null, "description": description, "error": error})
                    }
                })
                .collect();
            return ToolOutcome::Ok(json!({"tasks": rows}));
        }
        let Some(task) = task else {
            return ToolOutcome::Denied("`spawn_agent` needs a `task`".into());
        };
        answer(self.spawner.spawn(req(task, description)))
    }
}

/// A spawn's or a fork's tool result: `{child_id, text}` and its extra
/// fields, or an error for a refusal or an answer that failed its schema
/// (the child's text kept in the sentence).
fn answer(spawned: Result<SpawnOutcome, String>) -> ToolOutcome {
    match spawned {
        Ok(SpawnOutcome {
            child_id,
            text,
            error: Some(error),
            ..
        }) => ToolOutcome::Denied(format!(
            "child agent {child_id}: {error}\n\nIts answer was:\n{}",
            text.unwrap_or_default()
        )),
        Ok(outcome) => {
            let mut v = json!({"child_id": outcome.child_id, "text": outcome.text});
            for (k, x) in outcome.extra {
                v[k] = x;
            }
            ToolOutcome::Ok(v)
        }
        Err(reason) => ToolOutcome::Denied(reason),
    }
}

/// The block a child's task gains when its spawn names `output_schema`
/// (Hermes' output contract, adapted): only a JSON value matching it.
pub fn contract_block(schema: &Value) -> String {
    let shown = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "\n\nOutput contract, checked by a machine: your final reply must be only a JSON value \
         that matches this JSON schema, with no prose before or after it and no code fence. \
         Anything else costs one correction turn, and failing again is reported to your caller \
         as an error.\n{shown}"
    )
}

/// The message of the one correction turn a failing answer gets: the
/// errors verbatim, never the schema again.
pub fn retry_text(errors: &str) -> String {
    format!(
        "Your final reply did not match the output schema: {errors}. Reply again with only the \
         corrected JSON value."
    )
}

/// The JSON value an answer holds: the text itself, or the body of a code
/// fence around it. The error says why it is not JSON.
pub fn answer_value(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```")
        .map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric()))
        .and_then(|rest| rest.trim_end().strip_suffix("```"))
        .unwrap_or(trimmed);
    serde_json::from_str(body.trim()).map_err(|e| format!("the reply is not JSON ({e})"))
}

/// How deep `check_schema` follows a schema, so a deep or self nesting one
/// never runs away.
const SCHEMA_DEPTH: usize = 32;

/// Checks `value` against `schema`: `type` (a name or a list), `properties`,
/// `required`, `additionalProperties` (false or a schema), `items`, `enum`,
/// `const`, `minItems`, `maxItems`, `minLength`, `maxLength`, `minimum`,
/// `maximum` and `anyOf`; any other keyword is not checked. The errors, one
/// per failing place, each led by its path (`$.items[2].name`).
/// The keywords `check_schema` reads.
const CHECKED: [&str; 14] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "const",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "anyOf",
];

/// Keywords that only describe, which no check needs.
const ANNOTATIONS: [&str; 6] = [
    "$schema",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
];

/// The first keyword of `schema`, at any depth, that `check_schema` would
/// pass over (`oneOf`, `$ref`, `pattern`, `format`, ...), so a spawn is
/// refused rather than its answer silently half checked.
fn unchecked_keyword(schema: &Value, depth: usize) -> Option<String> {
    let fields = schema.as_object()?;
    if depth > SCHEMA_DEPTH {
        return Some(format!("a nesting past {SCHEMA_DEPTH} levels"));
    }
    for (key, value) in fields {
        if !CHECKED.contains(&key.as_str()) && !ANNOTATIONS.contains(&key.as_str()) {
            return Some(key.clone());
        }
        let inner: Vec<&Value> = match key.as_str() {
            "properties" => value
                .as_object()
                .into_iter()
                .flat_map(|p| p.values())
                .collect(),
            "anyOf" => value.as_array().into_iter().flatten().collect(),
            "items" | "additionalProperties" => vec![value],
            _ => Vec::new(),
        };
        if let Some(found) = inner
            .into_iter()
            .find_map(|s| unchecked_keyword(s, depth + 1))
        {
            return Some(found);
        }
    }
    None
}

pub fn check_schema(schema: &Value, value: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    check_at(schema, value, "$", 0, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_at(schema: &Value, value: &Value, path: &str, depth: usize, errors: &mut Vec<String>) {
    if depth > SCHEMA_DEPTH {
        errors.push(format!(
            "{path}: the schema nests past {SCHEMA_DEPTH} levels"
        ));
        return;
    }
    let Some(schema) = schema.as_object() else {
        return;
    };
    if let Some(wanted) = schema.get("type") {
        let names: Vec<&str> = match wanted {
            Value::String(t) => vec![t.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let have = type_of(value);
        let fits = names
            .iter()
            .any(|t| *t == have || (*t == "number" && have == "integer"));
        if !names.is_empty() && !fits {
            errors.push(format!(
                "{path}: expected {}, found {have}",
                names.join(" or ")
            ));
            return;
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        errors.push(format!(
            "{path}: {value} is not one of {}",
            Value::Array(allowed.clone())
        ));
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        errors.push(format!("{path}: expected {constant}"));
    }
    if let Some(any) = schema.get("anyOf").and_then(Value::as_array) {
        let fits = any.iter().any(|s| {
            let mut inner = Vec::new();
            check_at(s, value, path, depth + 1, &mut inner);
            inner.is_empty()
        });
        if !fits {
            errors.push(format!("{path}: matches none of anyOf"));
        }
    }
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    match value {
        Value::String(s) => {
            let len = s.chars().count() as f64;
            if bound("minLength").is_some_and(|m| len < m) {
                errors.push(format!("{path}: shorter than minLength"));
            }
            if bound("maxLength").is_some_and(|m| len > m) {
                errors.push(format!("{path}: longer than maxLength"));
            }
        }
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or_default();
            if bound("minimum").is_some_and(|m| n < m) {
                errors.push(format!("{path}: below minimum"));
            }
            if bound("maximum").is_some_and(|m| n > m) {
                errors.push(format!("{path}: above maximum"));
            }
        }
        Value::Array(items) => {
            let len = items.len() as f64;
            if bound("minItems").is_some_and(|m| len < m) {
                errors.push(format!("{path}: fewer items than minItems"));
            }
            if bound("maxItems").is_some_and(|m| len > m) {
                errors.push(format!("{path}: more items than maxItems"));
            }
            if let Some(item) = schema.get("items") {
                for (i, v) in items.iter().enumerate() {
                    check_at(item, v, &format!("{path}[{i}]"), depth + 1, errors);
                }
            }
        }
        Value::Object(fields) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            for key in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !fields.contains_key(key) {
                    errors.push(format!("{path}: missing required field {key}"));
                }
            }
            for (key, v) in fields {
                let at = format!("{path}.{key}");
                match properties.and_then(|p| p.get(key)) {
                    Some(s) => check_at(s, v, &at, depth + 1, errors),
                    None => match schema.get("additionalProperties") {
                        Some(Value::Bool(false)) => {
                            errors.push(format!("{at}: no such field is allowed"))
                        }
                        Some(extra @ Value::Object(_)) => {
                            check_at(extra, v, &at, depth + 1, errors)
                        }
                        _ => {}
                    },
                }
            }
        }
        _ => {}
    }
}

impl<S: Spawner> SpawnTools<S> {
    /// `agent_wait`, `agent_send` or `agent_stop`, each naming its child
    /// by `id`.
    fn child_op(&self, name: &str, args: &Value) -> ToolOutcome {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return ToolOutcome::Denied(format!("`{name}` needs an `id`"));
        };
        let result = match name {
            "agent_wait" => {
                let secs = args
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(WAIT_DEFAULT_SECS)
                    .min(WAIT_MAX_SECS);
                self.spawner
                    .wait(id, Duration::from_secs(secs))
                    .map(|waited| match waited {
                        Waited::Ended {
                            text,
                            aborted,
                            extra,
                        } => {
                            let mut v = json!({
                                "child_id": id, "text": text, "timed_out": false, "aborted": aborted,
                            });
                            for (k, x) in extra {
                                v[k] = x;
                            }
                            v
                        }
                        Waited::TimedOut => json!({
                            "child_id": id, "text": null, "timed_out": true, "aborted": false,
                        }),
                    })
            }
            "agent_send" => match args.get("text").and_then(Value::as_str) {
                Some(text) => self.spawner.send(id, text).map(|sent| match sent {
                    Sent::Queued => json!({"child_id": id, "queued": true}),
                    Sent::Resumed => json!({"child_id": id, "queued": false, "resumed": true}),
                }),
                None => Err("`agent_send` needs a `text`".into()),
            },
            _ => self
                .spawner
                .stop(id)
                .map(|stopped| json!({"child_id": id, "stopped": stopped})),
        };
        match result {
            Ok(v) => ToolOutcome::Ok(v),
            Err(reason) => ToolOutcome::Denied(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A request as the fake saw it: its task, description, capability,
    /// cwd, background flag and agent name.
    type Call = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
    );

    struct Fake {
        calls: Mutex<Vec<Call>>,
        result: Result<SpawnOutcome, String>,
    }

    impl Spawner for Fake {
        fn spawn(&self, req: SpawnRequest<'_>) -> Result<SpawnOutcome, String> {
            self.calls.lock().unwrap().push((
                req.task.to_string(),
                req.description.map(String::from),
                req.capability.map(String::from),
                req.cwd.map(String::from),
                req.background,
                req.agent.map(|a| a.name.clone()),
            ));
            match &self.result {
                Ok(o) => Ok(o.clone()),
                Err(e) => Err(e.clone()),
            }
        }
    }

    #[test]
    fn a_foreground_spawn_returns_the_child_id_and_text() {
        let tools = SpawnTools::new(
            Fake {
                calls: Mutex::new(Vec::new()),
                result: Ok(SpawnOutcome {
                    child_id: "c1".into(),
                    text: Some("done".into()),
                    ..Default::default()
                }),
            },
            vec![agents::general_purpose()],
        );
        match tools.call("spawn_agent", &json!({"task": "say hi"})) {
            ToolOutcome::Ok(v) => {
                assert_eq!(v["child_id"], "c1");
                assert_eq!(v["text"], "done");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(
            tools.spawner.calls.lock().unwrap()[0],
            ("say hi".to_string(), None, None, None, false, None),
        );
    }

    #[test]
    fn a_background_spawn_has_no_text() {
        let tools = SpawnTools::new(
            Fake {
                calls: Mutex::new(Vec::new()),
                result: Ok(SpawnOutcome {
                    child_id: "c2".into(),
                    text: None,
                    ..Default::default()
                }),
            },
            vec![agents::general_purpose()],
        );
        match tools.call(
            "spawn_agent",
            &json!({"task": "say hi", "background": true}),
        ) {
            ToolOutcome::Ok(v) => {
                assert_eq!(v["child_id"], "c2");
                assert!(v["text"].is_null());
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn a_spawner_error_is_denied() {
        let tools = SpawnTools::new(
            Fake {
                calls: Mutex::new(Vec::new()),
                result: Err("depth cap reached".into()),
            },
            vec![agents::general_purpose()],
        );
        match tools.call("spawn_agent", &json!({"task": "x"})) {
            ToolOutcome::Denied(reason) => assert!(reason.contains("depth cap")),
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_task_is_denied_without_reaching_the_spawner() {
        let tools = SpawnTools::new(
            Fake {
                calls: Mutex::new(Vec::new()),
                result: Ok(SpawnOutcome {
                    child_id: "never".into(),
                    text: None,
                    ..Default::default()
                }),
            },
            vec![agents::general_purpose()],
        );
        assert!(matches!(
            tools.call("spawn_agent", &json!({})),
            ToolOutcome::Denied(_)
        ));
        assert!(tools.spawner.calls.lock().unwrap().is_empty());
    }

    fn reviewer() -> Agent {
        Agent {
            name: "reviewer".into(),
            description: "Reviews diffs".into(),
            tools: None,
            disallowed_tools: vec![],
            model: None,
            effort: None,
            prompt: "REVIEW".into(),
            path: Default::default(),
            claude_only: vec![],
            claude_fields: Default::default(),
        }
    }

    fn fake() -> Fake {
        Fake {
            calls: Mutex::new(Vec::new()),
            result: Ok(SpawnOutcome {
                child_id: "c".into(),
                text: None,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_typed_spawn_hands_the_spawner_its_agent_and_takes_claude_codes_fields() {
        let tools = SpawnTools::new(fake(), vec![agents::general_purpose(), reviewer()]);
        let out = tools.call(
            "spawn_agent",
            &json!({"prompt": "look", "subagent_type": "reviewer", "description": "Review it", "run_in_background": true}),
        );
        assert!(matches!(out, ToolOutcome::Ok(_)), "{out:?}");
        assert_eq!(
            tools.spawner.calls.lock().unwrap()[0],
            (
                "look".to_string(),
                Some("Review it".to_string()),
                None,
                None,
                true,
                Some("reviewer".to_string()),
            ),
        );
        let description = &tools.specs()[0].description;
        assert!(
            description.contains("- reviewer: Reviews diffs (Tools: *)"),
            "{description}"
        );
    }

    #[test]
    fn general_purpose_is_an_untyped_spawn_and_an_unknown_type_is_refused() {
        let tools = SpawnTools::new(fake(), vec![agents::general_purpose(), reviewer()]);
        tools.call(
            "spawn_agent",
            &json!({"task": "x", "subagent_type": "general-purpose"}),
        );
        assert_eq!(tools.spawner.calls.lock().unwrap()[0].5, None);
        match tools.call(
            "spawn_agent",
            &json!({"task": "x", "subagent_type": "nope"}),
        ) {
            ToolOutcome::Denied(reason) => assert_eq!(
                reason,
                "Agent type 'nope' not found. Available agents: general-purpose, reviewer"
            ),
            other => panic!("expected Denied, got {other:?}"),
        }
        assert_eq!(tools.spawner.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_untyped_spawn_is_refused_once_general_purpose_is_not_listed() {
        // `offered_agents` drops it under an `Agent(general-purpose)` deny.
        let tools = SpawnTools::new(fake(), vec![reviewer()]);
        assert!(matches!(
            tools.call("spawn_agent", &json!({"task": "x"})),
            ToolOutcome::Denied(_)
        ));
        assert!(tools.spawner.calls.lock().unwrap().is_empty());
        assert!(
            !tools.specs()[0].description.contains("general-purpose:"),
            "{}",
            tools.specs()[0].description
        );
    }

    /// A spawner that records each child op and answers from `waited`.
    struct Ops {
        seen: Mutex<Vec<String>>,
        waited: Waited,
    }

    impl Spawner for Ops {
        fn spawn(&self, _: SpawnRequest<'_>) -> Result<SpawnOutcome, String> {
            Err("no spawn here".into())
        }
        fn wait(&self, id: &str, timeout: Duration) -> Result<Waited, String> {
            self.seen
                .lock()
                .unwrap()
                .push(format!("wait {id} {}", timeout.as_secs()));
            Ok(self.waited.clone())
        }
        fn send(&self, id: &str, text: &str) -> Result<Sent, String> {
            self.seen.lock().unwrap().push(format!("send {id} {text}"));
            match id {
                "idle" => Err(format!(
                    "child agent {id} is waiting on a decision, so it cannot take a message"
                )),
                "ended" => Ok(Sent::Resumed),
                _ => Ok(Sent::Queued),
            }
        }
        fn stop(&self, id: &str) -> Result<Vec<String>, String> {
            self.seen.lock().unwrap().push(format!("stop {id}"));
            Ok(vec!["g".into(), id.into()])
        }
    }

    fn ops(waited: Waited) -> SpawnTools<Ops> {
        SpawnTools::new(
            Ops {
                seen: Mutex::new(Vec::new()),
                waited,
            },
            vec![agents::general_purpose()],
        )
    }

    /// The three ops sit beside `spawn_agent`, each reaching the spawner
    /// with its child's id, and `agent_wait`'s timeout defaults to 30 s
    /// and is cut to 600.
    #[test]
    fn agent_wait_send_and_stop_reach_the_spawner_by_child_id() {
        let tools = ops(Waited::Ended {
            text: Some("found it".into()),
            aborted: false,
            extra: Default::default(),
        });
        let names: Vec<String> = tools.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "spawn_agent",
                "agent_wait",
                "agent_send",
                "agent_stop",
                "agent_fork"
            ]
        );
        match tools.call("agent_wait", &json!({"id": "c1"})) {
            ToolOutcome::Ok(v) => assert_eq!(
                v,
                json!({"child_id": "c1", "text": "found it", "timed_out": false, "aborted": false})
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
        tools.call("agent_wait", &json!({"id": "c1", "timeout_secs": 99999}));
        match tools.call("agent_send", &json!({"id": "c1", "text": "also check b"})) {
            ToolOutcome::Ok(v) => assert_eq!(v, json!({"child_id": "c1", "queued": true})),
            other => panic!("expected Ok, got {other:?}"),
        }
        match tools.call("agent_stop", &json!({"id": "c1"})) {
            ToolOutcome::Ok(v) => assert_eq!(v, json!({"child_id": "c1", "stopped": ["g", "c1"]})),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(
            *tools.spawner.seen.lock().unwrap(),
            [
                "wait c1 30",
                "wait c1 600",
                "send c1 also check b",
                "stop c1"
            ]
        );
    }

    /// A timeout is an answer, not an error; a refusal and a missing field
    /// are tool errors.
    #[test]
    fn agent_wait_times_out_as_an_answer_and_a_refused_op_is_a_tool_error() {
        let tools = ops(Waited::TimedOut);
        match tools.call("agent_wait", &json!({"id": "c1", "timeout_secs": 1})) {
            ToolOutcome::Ok(v) => {
                assert_eq!(v["timed_out"], true);
                assert!(v["text"].is_null());
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        match tools.call("agent_send", &json!({"id": "idle", "text": "x"})) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("waiting on a decision"), "{reason}")
            }
            other => panic!("expected Denied, got {other:?}"),
        }
        for (name, args) in [
            ("agent_wait", json!({})),
            ("agent_send", json!({"id": "c1"})),
            ("agent_stop", json!({"id": 3})),
        ] {
            assert!(
                matches!(tools.call(name, &args), ToolOutcome::Denied(_)),
                "{name}"
            );
        }
    }

    /// One call the batch, fork and isolation tests' spawner saw: its
    /// task, isolation, whether it carried a schema, and the fork cut.
    type Seen = (String, Option<String>, bool, Option<Option<u64>>);

    #[derive(Default)]
    struct Rec {
        seen: Mutex<Vec<Seen>>,
        max_parallel: Mutex<Option<Option<usize>>>,
    }

    impl Spawner for Rec {
        fn spawn(&self, req: SpawnRequest<'_>) -> Result<SpawnOutcome, String> {
            self.seen.lock().unwrap().push((
                req.task.to_string(),
                req.isolation.map(String::from),
                req.output_schema.is_some(),
                None,
            ));
            match req.task {
                "refuse" => Err("the [agents] max_children cap".into()),
                "bad answer" => Ok(SpawnOutcome {
                    child_id: "c-bad".into(),
                    text: Some("not json".into()),
                    error: Some("the child's answer did not match output_schema after one retry: the reply is not JSON".into()),
                    ..Default::default()
                }),
                task => Ok(SpawnOutcome {
                    child_id: format!("c-{task}"),
                    text: Some(format!("did {task}")),
                    extra: json!({"branch": format!("omnix/c-{task}")})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    error: None,
                }),
            }
        }

        fn fork(&self, req: SpawnRequest<'_>, from: Option<u64>) -> Result<SpawnOutcome, String> {
            self.seen.lock().unwrap().push((
                req.task.to_string(),
                req.isolation.map(String::from),
                false,
                Some(from),
            ));
            Ok(SpawnOutcome {
                child_id: "fork-1".into(),
                text: Some("forked".into()),
                ..Default::default()
            })
        }

        fn batch(
            &self,
            reqs: Vec<SpawnRequest<'_>>,
            max_parallel: Option<usize>,
        ) -> Vec<Result<SpawnOutcome, String>> {
            *self.max_parallel.lock().unwrap() = Some(max_parallel);
            reqs.into_iter().map(|r| self.spawn(r)).collect()
        }
    }

    fn rec(agents: Vec<Agent>) -> SpawnTools<Rec> {
        SpawnTools::new(Rec::default(), agents)
    }

    /// `tasks` runs one child per task, every answer in its task's
    /// place with the task's description, a refused task carrying
    /// `child_id: null` and its error; `max_parallel` reaches the host.
    #[test]
    fn a_batch_answers_every_task_in_order_with_its_own_child() {
        let tools = rec(vec![agents::general_purpose()]);
        let out = tools.call(
            "spawn_agent",
            &json!({"description": "three checks", "max_parallel": 2, "isolation": "worktree", "tasks": [
                {"prompt": "a", "description": "check a"},
                {"prompt": "refuse", "description": "check b"},
                {"prompt": "bad answer"},
            ]}),
        );
        let ToolOutcome::Ok(v) = out else {
            panic!("expected Ok, got {out:?}")
        };
        assert_eq!(
            v["tasks"],
            json!([
                {"child_id": "c-a", "description": "check a", "text": "did a", "branch": "omnix/c-a"},
                {"child_id": null, "description": "check b", "error": "the [agents] max_children cap"},
                {"child_id": "c-bad", "description": null, "text": "not json", "error": "the child's answer did not match output_schema after one retry: the reply is not JSON"},
            ])
        );
        assert_eq!(*tools.spawner.max_parallel.lock().unwrap(), Some(Some(2)));
        let seen = tools.spawner.seen.lock().unwrap();
        assert!(seen.iter().all(|s| s.1.as_deref() == Some("worktree")));
    }

    /// A batch refuses `task` beside `tasks`, `background`, an empty or
    /// oversized list, a task without a prompt and a bad `max_parallel`,
    /// before any child.
    #[test]
    fn a_batch_refuses_a_bad_shape_before_any_child() {
        let tools = rec(vec![agents::general_purpose()]);
        let many: Vec<Value> = (0..=TASKS_MAX)
            .map(|n| json!({"prompt": format!("{n}")}))
            .collect();
        for (args, says) in [
            (
                json!({"task": "x", "tasks": [{"prompt": "a"}]}),
                "give `task` or `tasks`, not both",
            ),
            (
                json!({"background": true, "tasks": [{"prompt": "a"}]}),
                "a batch waits for all its tasks; leave background out",
            ),
            (
                json!({"tasks": []}),
                "tasks must be a list of 1 to 10 {prompt, description}",
            ),
            (
                json!({"tasks": many}),
                "tasks must be a list of 1 to 10 {prompt, description}",
            ),
            (
                json!({"tasks": [{"description": "no prompt"}]}),
                "tasks must be a list of 1 to 10 {prompt, description}",
            ),
            (
                json!({"tasks": [{"prompt": "a"}], "max_parallel": 0}),
                "max_parallel must be a whole number of at least 1",
            ),
        ] {
            match tools.call("spawn_agent", &args) {
                ToolOutcome::Denied(reason) => assert_eq!(reason, says),
                other => panic!("expected Denied for {args}, got {other:?}"),
            }
        }
        assert!(tools.spawner.seen.lock().unwrap().is_empty());
    }

    /// `isolation` is `worktree` or refused; an agent file's
    /// `isolation: worktree` applies when the call names none; a schema
    /// that is not an object is refused; an answer that failed its schema
    /// is a tool error keeping the child's text.
    #[test]
    fn isolation_and_output_schema_reach_the_host_or_are_refused() {
        let mut isolated = reviewer();
        isolated
            .claude_fields
            .insert("isolation".into(), json!("worktree"));
        let tools = rec(vec![agents::general_purpose(), isolated]);
        assert!(matches!(
            tools.call("spawn_agent", &json!({"task": "a", "isolation": "container"})),
            ToolOutcome::Denied(r) if r == "isolation must be \"worktree\""
        ));
        assert!(matches!(
            tools.call("spawn_agent", &json!({"task": "a", "output_schema": "{}"})),
            ToolOutcome::Denied(r) if r == "output_schema must be a JSON schema object"
        ));
        // A keyword the check would pass over, at any
        // depth, refuses the spawn by name.
        for (schema, keyword) in [
            (json!({"oneOf": [{"type": "string"}]}), "oneOf"),
            (
                json!({"type": "object", "properties": {"a": {"$ref": "#/x"}}}),
                "$ref",
            ),
            (
                json!({"type": "array", "items": {"type": "string", "pattern": "^a"}}),
                "pattern",
            ),
            (
                json!({"anyOf": [{"type": "string", "format": "date"}]}),
                "format",
            ),
        ] {
            let out = tools.call(
                "spawn_agent",
                &json!({"task": "a", "output_schema": schema}),
            );
            assert!(
                matches!(&out, ToolOutcome::Denied(r) if r == &format!(
                    "output_schema uses `{keyword}`, which the check does not read; leave it out"
                )),
                "{out:?}"
            );
        }
        let out = tools.call(
            "spawn_agent",
            &json!({"task": "a", "subagent_type": "reviewer", "output_schema": {"type": "object"}}),
        );
        assert!(
            matches!(&out, ToolOutcome::Ok(v) if v["branch"] == "omnix/c-a"),
            "{out:?}"
        );
        match tools.call("spawn_agent", &json!({"task": "bad answer"})) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.starts_with(
                    "child agent c-bad: the child's answer did not match output_schema"
                ));
                assert!(reason.ends_with("Its answer was:\nnot json"), "{reason}");
            }
            other => panic!("expected Denied, got {other:?}"),
        }
        let seen = tools.spawner.seen.lock().unwrap();
        assert_eq!(seen[0], ("a".into(), Some("worktree".into()), true, None));
    }

    /// `agent_fork` reaches the host's fork with its task, its cut
    /// and its isolation, and answers as a spawn does; a bad `from` is
    /// refused.
    #[test]
    fn agent_fork_forks_at_its_cut_and_answers_as_a_spawn() {
        let tools = rec(vec![agents::general_purpose()]);
        match tools.call(
            FORK,
            &json!({"task": "try the other way", "description": "Other way", "from": 7}),
        ) {
            ToolOutcome::Ok(v) => assert_eq!(v, json!({"child_id": "fork-1", "text": "forked"})),
            other => panic!("expected Ok, got {other:?}"),
        }
        tools.call(FORK, &json!({"task": "b", "isolation": "worktree"}));
        assert!(matches!(
            tools.call(FORK, &json!({"task": "c", "from": "x"})),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            tools.call(FORK, &json!({})),
            ToolOutcome::Denied(_)
        ));
        let seen = tools.spawner.seen.lock().unwrap();
        assert_eq!(
            seen[0],
            ("try the other way".into(), None, false, Some(Some(7)))
        );
        assert_eq!(
            seen[1],
            ("b".into(), Some("worktree".into()), false, Some(None))
        );
        assert_eq!(seen.len(), 2);
    }

    /// A message to a child whose turn ended resumes it.
    #[test]
    fn agent_send_to_an_ended_child_says_it_resumed() {
        let tools = ops(Waited::TimedOut);
        match tools.call("agent_send", &json!({"id": "ended", "text": "and now b"})) {
            ToolOutcome::Ok(v) => assert_eq!(
                v,
                json!({"child_id": "ended", "queued": false, "resumed": true})
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// The schema check reads each keyword it names, says where an answer
    /// fails, and stops at a schema nested past its depth bound.
    #[test]
    fn the_schema_check_reads_each_keyword_and_names_where_it_fails() {
        let schema = json!({
            "type": "object",
            "properties": {
                "verdict": {"type": "string", "enum": ["pass", "fail"]},
                "score": {"type": "integer", "minimum": 0, "maximum": 10},
                "files": {"type": "array", "items": {"type": "string", "minLength": 1}, "maxItems": 2},
                "note": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "kind": {"const": "review"},
            },
            "required": ["verdict", "score"],
            "additionalProperties": false,
        });
        let good =
            json!({"verdict": "pass", "score": 7, "files": ["a"], "note": null, "kind": "review"});
        assert_eq!(check_schema(&schema, &good), Ok(()));
        let bad = json!({"verdict": "maybe", "score": 11.5, "files": ["", "b", "c"], "note": 3, "kind": "x", "extra": 1});
        let errors = check_schema(&schema, &bad).unwrap_err();
        for expected in [
            "$.verdict: \"maybe\" is not one of [\"pass\",\"fail\"]",
            "$.score: expected integer, found number",
            "$.files: more items than maxItems",
            "$.files[0]: shorter than minLength",
            "$.note: matches none of anyOf",
            "$.kind: expected \"review\"",
            "$.extra: no such field is allowed",
        ] {
            assert!(
                errors.iter().any(|e| e == expected),
                "{expected} not in {errors:?}"
            );
        }
        assert_eq!(
            check_schema(&schema, &json!({"verdict": "pass"})).unwrap_err(),
            ["$: missing required field score"]
        );
        // A schema nesting past the bound stops there instead of running on.
        let mut deep = json!({"type": "array"});
        let mut value = json!(1);
        for _ in 0..40 {
            deep = json!({"type": "array", "items": deep});
            value = json!([value]);
        }
        let errors = check_schema(&deep, &value).unwrap_err();
        assert!(
            errors[0].ends_with("the schema nests past 32 levels"),
            "{errors:?}"
        );
    }

    /// An answer is its JSON, a code fence around it dropped.
    #[test]
    fn an_answer_is_read_as_json_inside_or_outside_a_fence() {
        assert_eq!(answer_value(" {\"a\": 1} "), Ok(json!({"a": 1})));
        assert_eq!(
            answer_value("```json\n{\"a\": 1}\n```"),
            Ok(json!({"a": 1}))
        );
        assert!(answer_value("Here it is: {}").is_err());
        assert!(contract_block(&json!({"type": "object"})).contains("\"type\": \"object\""));
        assert!(!retry_text("$: x").contains("type"));
    }
}

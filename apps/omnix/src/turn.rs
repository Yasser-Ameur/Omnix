//! Rebuilding a session's message list from its log, and running a turn's
//! tool loop on its own thread (the router is blocking, over
//! `reqwest::blocking`): append the user item, assemble the session's
//! handler (`assemble_tools`, below) and system prompt from the same
//! instruction, settings, hook and skill files a Claude Code repository
//! would carry (`docs/omnix.md` 4.15), run `omnix::run::run`, streaming
//! through a sink that fans text and reasoning out to `/events` live, and a
//! `RunLog` that fans every item it writes (assistant, usage, tool.result,
//! approval.needed) out the same way. `RunStatus::Parked` ends the thread
//! with the session marked waiting rather than idle; a decision on
//! `serve.rs`'s `/decisions` route resumes the same loop from here too.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use omnix::conventions::agents::{self, Agent, ModelPick, Narrowed};
use omnix::conventions::hooks::{AgentIdentity, Event, HookContext, Runner};
use omnix::conventions::instructions::Nested;
use omnix::conventions::permissions::{Decision, Rules};
use omnix::conventions::skills::SkillTools;
use omnix::conventions::{Governed, auto, instructions, settings, skills};
use omnix::lineage::{self, Chain};
use omnix::log;
use omnix::model::{
    Block, Message, Request, Role, Steer, Steers, StreamEvent, ToolHandler, ToolOutcome, ToolSpec,
    Usage,
};
use omnix::prices::Price;
use omnix::providers::Provider;
use omnix::router::{Candidate, Route, Router};
use omnix::run::{self, Limits, RunLog, RunStatus};
use omnix::tools::LocalTools;
use omnix::tools::brain::{BrainTools, Combined};
use omnix::tools::browser::BrowserTools;
use omnix::tools::computer::{ComputerTools, Tier};
use omnix::tools::run_command::ExecResult;
use omnix::tools::sandbox::Escalations;
use omnix::tools::spawn::{Sent, SpawnOutcome, SpawnRequest, SpawnTools, Spawner, Waited};
use omnix::truncate::Policy;
use serde_json::{Value, json};

use crate::config::{BrainConfig, Config};
use crate::session::{LogEvent, Sessions};

/// Reader tools never need a decision (`docs/omnix.md` 4.11): a run that
/// only looks around, or waits on its own child agent, never parks.
pub(crate) const READERS: [&str; 5] = [
    "read_file",
    "list_dir",
    "grep_files",
    "agent_wait",
    "session_search",
];

/// `user`, `assistant` and `tool.result` items carry a message; every other
/// kind (`text.delta`, `tool.call`, `reasoning`, `usage`, `route`,
/// `turn.done`, `error`, `session`, `decision`, `fork`, the header) is a record of
/// how a turn unfolded, not part of the next turn's context, and is skipped
/// here so the rebuilt message list is the same shape a fresh run would have
/// built. `tool.result` matters here because a tool call that ran inline
/// (a reader, or any tool a prior decision already remembered) never gets a
/// message-shaped log item of its own the way `resume_turn` builds one by
/// hand for a decided call: without this case, a later `/turns` call on the
/// same session would rebuild a transcript with an assistant `tool_use`
/// block and no matching tool result, which every provider's wire format
/// requires. A `compaction` item replays the pass the loop made at that
/// point (`compact::replay`), so a later turn continues from the compacted
/// transcript and never resends what was already summarised away.
///
/// A `tool.result` whose `id` was never carried by any assistant `tool_use`
/// block earlier in this same log gets one synthesized right before it: the
/// cases that produce such an orphan are `turn.rs`'s `AppSpawner`,
/// appending a background spawn's `agent_done` tool call and result to the
/// parent's log well after the turn that spawned it ended (`docs/omnix.md`
/// 4.16), and a fork settling such a child, which reports to the source
/// (`Sessions::fork`). Every provider's wire format still requires a
/// `tool_use` before its `tool_result`, so one is invented here rather than
/// sending an orphan on the parent's next turn.
///
/// A fork (`Sessions::fork`) is rebuilt by this same path:
/// its log is the source's items up to the fork point, then its `fork`
/// marker, an error `tool.result` for each call the cut left open and an
/// `agent_done` pair for each background child that reports to the source,
/// so its first turn sends the source's context up to that point and
/// nothing after it.
pub fn rebuild_messages(items: &[Value]) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut tool_use_ids: HashSet<String> = HashSet::new();
    for item in items {
        match item.get("item").and_then(Value::as_str) {
            Some("user") => {
                if let Some(text) = item
                    .get("data")
                    .and_then(|d| d.get("text"))
                    .and_then(Value::as_str)
                {
                    let mut content = vec![Block::Text {
                        text: text.to_string(),
                    }];
                    content.extend(
                        item["data"]["attachments"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(attachment_block),
                    );
                    messages.push(Message {
                        role: Role::User,
                        content,
                    });
                }
            }
            Some("assistant") => {
                if let Ok(m) = serde_json::from_value::<Message>(item["data"].clone()) {
                    for block in &m.content {
                        if let Block::ToolUse { id, .. } = block {
                            tool_use_ids.insert(id.clone());
                        }
                    }
                    messages.push(m);
                }
            }
            Some("tool.result") => {
                if let Some(id) = item
                    .get("data")
                    .and_then(|d| d.get("id"))
                    .and_then(Value::as_str)
                {
                    if tool_use_ids.insert(id.to_string()) {
                        let name = item["data"]["name"].as_str().unwrap_or("tool").to_string();
                        messages.push(Message {
                            role: Role::Assistant,
                            content: vec![Block::ToolUse {
                                id: id.to_string(),
                                name,
                                input: json!({}),
                            }],
                        });
                    }
                    let block = Block::ToolResult {
                        id: id.to_string(),
                        content: log::model_content(&item["data"]["content"]),
                        is_error: item["data"]["is_error"].as_bool().unwrap_or(false),
                    };
                    // A batch's results share one user message, every
                    // tool_result ahead of any reminder text: a batch that
                    // parked logs its reminders before the decided call's
                    // result, and a `tool` message after user text (Chat
                    // Completions) or a tool_result after text (Messages)
                    // is refused.
                    match messages.last_mut() {
                        Some(m)
                            if m.role == Role::User
                                && m.content
                                    .iter()
                                    .any(|b| matches!(b, Block::ToolResult { .. })) =>
                        {
                            let at = m
                                .content
                                .iter()
                                .position(|b| !matches!(b, Block::ToolResult { .. }))
                                .unwrap_or(m.content.len());
                            m.content.insert(at, block);
                        }
                        _ => messages.push(Message {
                            role: Role::User,
                            content: vec![block],
                        }),
                    }
                }
            }
            // Context a hook or a nested CLAUDE.md added (`run.rs`,
            // `run_turn`): it rides on the user message it followed, after
            // the prompt or the tool results, where it was first sent.
            Some("reminder") => {
                let text = item["data"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                match messages.last_mut() {
                    Some(m) if m.role == Role::User => m.content.push(Block::Text { text }),
                    _ => messages.push(Message {
                        role: Role::User,
                        content: vec![Block::Text { text }],
                    }),
                }
            }
            Some("compaction") => omnix::compact::replay(&mut messages, &item["data"]),
            // A monitor's lines, their own user message
            // where the loop sent them (`run.rs`'s `monitor_in`).
            Some(omnix::log::MONITOR_EVENT) => messages.push(Message {
                role: Role::User,
                content: vec![Block::Text {
                    text: omnix::tools::monitor::event_text(&item["data"]),
                }],
            }),
            _ => {}
        }
    }
    messages
}

/// A text attachment is cut here, with a marker naming the full size.
const TEXT_ATTACHMENT_CAP: usize = 200 * 1024;

/// One `{name, mime, path, bytes}` entry of a `user` item, read back from
/// the file `serve.rs` stored: an image becomes `Block::Image` (its path
/// kept for `claude_code`), anything else a text block `Attached <name>:`
/// then the content. Read at every rebuild rather than kept on the log, so
/// the log never carries the bytes and a later turn still sends them.
fn attachment_block(a: &Value) -> Block {
    let name = a["name"].as_str().unwrap_or("file");
    let mime = a["mime"].as_str().unwrap_or_default();
    let path = a["path"].as_str().unwrap_or_default();
    let Ok(bytes) = std::fs::read(path) else {
        return Block::Text {
            text: format!("Attached {name}: the stored file is missing."),
        };
    };
    if mime.starts_with("image/") {
        return Block::Image {
            media_type: mime.to_string(),
            data: omnix::tools::computer::base64_encode(&bytes),
            path: Some(path.to_string()),
        };
    }
    let mut text =
        String::from_utf8_lossy(&bytes[..bytes.len().min(TEXT_ATTACHMENT_CAP)]).into_owned();
    if bytes.len() > TEXT_ATTACHMENT_CAP {
        text.push_str(&format!(
            "\n[truncated at 200 KB, the file is {} bytes]",
            bytes.len()
        ));
    }
    Block::Text {
        text: format!("Attached {name}:\n{text}"),
    }
}

/// Tool names a prior `remember: true` decision already allowed for this
/// session: scanned from the log rather than kept only in memory, so it
/// survives a server restart the same way the rest of a session's state
/// does.
fn remembered_tools(items: &[Value]) -> HashSet<String> {
    items
        .iter()
        .filter(|i| i["item"] == "decision")
        .filter(|i| i["data"]["allow"] == true && i["data"]["remember"] == true)
        .filter_map(|i| i["data"]["name"].as_str().map(String::from))
        .collect()
}

/// Origins a prior `remember: true` decision on `browser_navigate` already
/// allowed for this session (`docs/omnix.md` 4.16, ADR-47): seeded into a
/// fresh `BrowserTools`' allowlist the same way `remembered_tools` seeds
/// `Asking`, so a second navigate to the same origin in a later turn never
/// parks again: the allowlist a fresh `BrowserTools` starts with otherwise
/// only ever has this session's turn on it, never a past one's.
fn remembered_origins(items: &[Value]) -> HashSet<String> {
    items
        .iter()
        .filter(|i| i["item"] == "decision")
        .filter(|i| {
            i["data"]["allow"] == true
                && i["data"]["remember"] == true
                && i["data"]["name"] == "browser_navigate"
        })
        .filter_map(|i| i["data"]["origin"].as_str().map(String::from))
        .collect()
}

/// The origin (`scheme://host[:port]`) of `raw`, or `None` for anything not
/// shaped like an `http`/`https` URL: just enough of `crates/omnix/src/
/// tools/browser.rs`'s own (private) `origin_of` parse to key a `decision`
/// item's `origin` field by, since that module has no reason to expose it
/// and this app is not the one to widen its public surface.
fn url_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// The `parent` chain above `id` (`lineage::walk`, `docs/omnix.md` 4.8's
/// depth cap on spawning, 4.16), each hop reading only a log's `session`
/// item (`log::read_session`), at most `cap` ancestors. `home` is the omnix
/// app's own home (`~/.omnix`), where `runs/<id>/log.jsonl` lives for every
/// session on this server, parent or child alike.
fn chain_of(home: &Path, id: &str, cap: usize) -> Chain {
    let parent_of = |id: &str| match log::read_session(&home.join("runs").join(id)) {
        Ok(data) => Some(data.and_then(|d| d["parent"].as_str().map(str::to_string))),
        Err(_) => None,
    };
    lineage::walk(parent_of, id, cap)
}

/// The top level session above `id` (`id` itself when it is one, or when
/// its chain is broken, which the spawn gate already refuses).
pub(crate) fn tree_root(home: &Path, id: &str) -> String {
    match chain_of(home, id, 64) {
        Chain::Root { ancestors } => ancestors.last().cloned().unwrap_or_else(|| id.to_string()),
        _ => id.to_string(),
    }
}

/// The text of the last `assistant` item on `dir`'s log, joining every text
/// block: what a foreground `spawn_agent` hands back to its caller, and what
/// a background one's `agent_done` result carries once the child ends
/// (`docs/omnix.md` 4.16). `None` when the child never produced one (an
/// empty run, or one that is still parked).
fn final_assistant_text(dir: &Path) -> Option<String> {
    let items = log::read(dir).ok()?;
    let last = items.iter().rev().find(|i| i["item"] == "assistant")?;
    let message: Message = serde_json::from_value(last["data"].clone()).ok()?;
    let text: String = message
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Some(text)
}

/// Implements `omnix::tools::spawn::Spawner` for a session running on this
/// server (`docs/omnix.md` 4.16): creates a child session the same way
/// `POST /sessions` does (`Sessions::create_session`), with `parent` set to
/// the caller and `kind` `"agent"`, and runs `task` as its first turn,
/// blocking on this thread for a foreground spawn, or on a fresh one for a
/// background spawn, handing the child's result back to the parent's log as
/// a synthetic `agent_done` tool call and result once it ends
/// (`hand_back`, at the parent's next step boundary), the same shape every
/// other tool call and result already take so the parent's transcript
/// shows the hand back with no second channel. It also answers
/// `agent_wait`, `agent_send` and `agent_stop` on the children it spawned.
#[derive(Clone)]
struct AppSpawner {
    /// This app's own home (`~/.omnix`), not the conventions layer's
    /// `~/.claude` (`computer_tools`'s doc comment draws the same line).
    home: PathBuf,
    parent_id: String,
    parent_cwd: PathBuf,
    capability: String,
    router: Arc<Mutex<Router>>,
    providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    prices: Arc<BTreeMap<String, Price>>,
    sessions: Sessions,
    server_cwd: PathBuf,
    brain_workspace: Option<PathBuf>,
}

impl AppSpawner {
    fn turn_context(&self, child_id: String, capability: String, task: &str) -> TurnContext {
        TurnContext {
            home: self.home.clone(),
            id: child_id,
            capability,
            text: task.to_string(),
            router: self.router.clone(),
            providers: self.providers.clone(),
            prices: self.prices.clone(),
            sessions: self.sessions.clone(),
            server_cwd: self.server_cwd.clone(),
            brain_workspace: self.brain_workspace.clone(),
            // A spawned child always routes on the ordinary candidate order
            // and its own settings-resolved mode: only the top level turn a
            // client posted `model`/`effort`/`mode` on ever pins one
            // (`docs/omnix.md` 4.10).
            model: None,
            provider: None,
            effort: None,
            mode: None,
            attachments: Vec::new(),
            marks: Value::Null,
        }
    }
}

/// A session's agent file as one turn loaded it (`main_agent`): `None` for
/// a session that runs as none, `Some(Err)` with the sentence the turn
/// fails on. Each turn, resumed decision and bridge call loads it once and
/// hands that one value to every reader, so the prompt, the preferences,
/// the CLI's configuration and the tool cut never see two files. Beside
/// the agent, the sha256 of the bytes it was read from.
type MainAgent = Option<Result<(Agent, String), String>>;

/// The path of the agent file a session runs as: the latest
/// `session.agent` item's (`Host::set_session_agent`, `null` for none),
/// else the `session` item's `main_agent.path` (`NewSession::agent`).
/// While a turn is open only items before its `user` item count, so a
/// change logged meanwhile waits for the next turn, as `tools_override`'s
/// does.
pub(crate) fn agent_path(items: &[Value]) -> Option<&str> {
    let before = open_turn(items).unwrap_or(items.len());
    match items[..before]
        .iter()
        .rposition(|i| i["item"] == "session.agent")
    {
        Some(i) => items[i]["data"]["path"].as_str(),
        None => {
            items.iter().find(|i| i["item"] == "session")?["data"]["main_agent"]["path"].as_str()
        }
    }
}

/// The agent path and the cap (`tool_scope`, null for none) the session's
/// next turn will start with: the latest `session.agent` and
/// `session.tools` items, a turn open in the log (running, parked, or left
/// by a crash) counting as ended, as `close_crashed_turn` makes it at that
/// turn's start. The plugin host checks every change against this.
pub(crate) fn next_turn_agent(items: &[Value]) -> (Option<String>, Value) {
    let mut view = items.to_vec();
    close_crashed_turn(&mut view);
    let path = agent_path(&view).map(str::to_string);
    let scope = tools_override(&view)
        .or_else(|| {
            view.iter()
                .find(|i| i["item"] == "session")
                .map(|i| &i["data"]["main_agent"])
        })
        .map_or(Value::Null, |d| d["tool_scope"].clone());
    (path, scope)
}

/// The agent file a session runs as (`agent_path`), read afresh now, so
/// an edit reaches the session's next turn, and cut to the session's
/// `tool_scope` (`Agent::scoped`).
fn main_agent(items: &[Value]) -> MainAgent {
    let path = agent_path(items)?;
    // An open turn keeps the agent its start loaded and recorded, its cut
    // without the prompt (`main_agent_with_prompt` reads that back), so no
    // reader of one turn sees two versions of the file.
    if let Some(u) = open_turn(items)
        && let Some(recorded) = items[u]["data"].get("main_agent")
    {
        return Some(
            serde_json::from_value::<Agent>(recorded["agent"].clone())
                .map(|agent| (agent, recorded["hash"].as_str().unwrap_or("").to_string()))
                .map_err(|e| format!("This turn's recorded agent could not be read: {e}")),
        );
    }
    let scope = session_scope(items);
    Some(
        agents::load_hashed(Path::new(path))
            .map(|(a, hash)| (a.scoped(scope.as_deref()), hash))
            .ok_or_else(|| {
                format!(
                    "This session runs as the agent file {path}, which could not be read as an agent: it is missing, or lacks a name or a description."
                )
            }),
    )
}

/// `main_agent` for a reader that needs the prompt, which a turn's record
/// leaves out: inside an open turn the file is read again and must still
/// hash to what the turn's start read, or the turn ends (`Err`) rather than
/// run as two versions of it. The cut stays the recorded one.
fn main_agent_with_prompt(items: &[Value]) -> MainAgent {
    let recorded = open_turn(items).is_some_and(|u| items[u]["data"]["main_agent"].is_object());
    match main_agent(items) {
        Some(Ok((mut agent, hash))) if recorded => Some(match agents::load_hashed(&agent.path) {
            Some((file, now)) if now == hash => {
                agent.prompt = file.prompt;
                Ok((agent, hash))
            }
            _ => Err(format!(
                "The agent file {} changed or went away during this turn, so the turn ends rather than run as two versions of it.",
                agent.path.display()
            )),
        }),
        other => other,
    }
}

/// The cap on a session's tools: an agent session's `main_agent.tool_scope`,
/// or the one its latest `session.tools` item set (`tools_override`), or the
/// `tool_scope` a child agent took from its parent at its spawn, so a cap
/// reaches every depth. `None` caps nothing.
fn session_scope(items: &[Value]) -> Option<Vec<String>> {
    let data = &items.iter().find(|i| i["item"] == "session")?["data"];
    let scope = if agent_path(items).is_some() {
        let set = tools_override(items).unwrap_or(&data["main_agent"]);
        set["tool_scope"].as_array()?
    } else {
        data["tool_scope"].as_array()?
    };
    let scope: Vec<String> = scope
        .iter()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect();
    // A scope holding `*` caps nothing, here as in `Agent::scoped`.
    (!scope.iter().any(|e| e.trim() == "*")).then_some(scope)
}

/// Whether the session runs as an agent file (`main_agent`), whose tools
/// are cut by the main-thread rule (`Agent::allows_main`).
fn main_thread(items: &[Value]) -> bool {
    agent_path(items).is_some()
}

/// A typed child's agent, from its `session` item: the agent as
/// it was spawned, and the route candidate its model hint picked (`None`
/// runs on the route default). For a session run as an agent file, the file
/// as `main` loaded it and its raw model hint, which `Prefer::apply`
/// resolves against the route; none while it could not be read.
fn session_agent(items: &[Value], main: &MainAgent) -> Option<(Agent, Option<String>)> {
    match main {
        Some(Ok((a, _))) => return Some((a.clone(), a.model.clone())),
        Some(Err(_)) => return None,
        None => {}
    }
    let data = &items.iter().find(|i| i["item"] == "session")?["data"]["agent"];
    let agent = serde_json::from_value(data.clone()).ok()?;
    Some((agent, data["resolved_model"].as_str().map(str::to_string)))
}

/// The agent a session's tools are cut to (`Narrowed`): a child's own
/// type, or `general-purpose` for an untyped child, so a child is offered
/// `spawn_agent` only when its agent's `tools` names `Agent` or `Task`, as
/// a Claude Code subagent spawns none (`Agent::allows`). `None` for a top
/// level session, which keeps every tool.
/// A session run as an agent file is cut to the file `main` loaded
/// (`main_thread`), and to no tool at all while it could not be read.
fn tool_agent(items: &[Value], main: &MainAgent) -> Option<Agent> {
    match main {
        Some(Ok((a, _))) => return Some(a.clone()),
        Some(Err(_)) => {
            return Some(Agent {
                name: "unreadable agent file".into(),
                tools: Some(Vec::new()),
                ..agents::general_purpose()
            });
        }
        None => {}
    }
    let agent = session_agent(items, main).map(|(a, _)| a).or_else(|| {
        items
            .iter()
            .any(|i| i["item"] == "session" && i["data"]["kind"] == "agent")
            .then(agents::general_purpose)
    })?;
    // A child under a capped parent is cut by the cap too, never to more
    // than the subagent rule gave it: a scope naming `Agent` hands no
    // child a spawn its own type lacks.
    let Some(scope) = session_scope(items) else {
        return Some(agent);
    };
    let spawns = agent.allows("spawn_agent");
    let mut cut = agent.scoped(Some(&scope));
    if !spawns {
        cut.disallowed_tools.push("Agent".into());
    }
    Some(cut)
}

/// A typed child's model and effort: preferences on its route,
/// never a pin. The candidates carrying the hinted model move to the front
/// (a Claude alias no candidate carries, a copy of the `claude_code` one
/// running it) and the rest stay behind them, so a hinted candidate cooling
/// down or failing falls over to the next one as any turn does. The effort
/// applies to whichever answers, at the level its provider takes
/// (`provider_effort`): a Claude Code agent's `max` is `high` on `openai`,
/// and a provider that takes none keeps its own. A turn that names its own model or effort wins
/// over both.
#[derive(Debug, Clone, Default)]
struct Prefer {
    model: Option<String>,
    effort: Option<String>,
}

impl Prefer {
    fn of(agent: Option<&(Agent, Option<String>)>) -> Prefer {
        agent.map_or_else(Prefer::default, |(a, model)| Prefer {
            model: model.clone(),
            effort: a.effort.clone(),
        })
    }

    /// Reorders `capability`'s route (`route_key`) in `router`, a turn's
    /// own copy.
    fn apply(&self, router: &mut Router, capability: &str) {
        let key = route_key(router, capability).to_string();
        let Some(route) = router.routes.get_mut(&key) else {
            return;
        };
        // The hint as a route candidate: a typed child's was picked at its
        // spawn and reads back as itself; an agent file's (`main_agent`)
        // is picked here, `inherit` and a hint no candidate carries
        // keeping the route's own order.
        let models: Vec<String> = route.candidates.iter().map(|c| c.model.clone()).collect();
        let on_cli = route.candidates.iter().any(|c| c.provider == "claude_code");
        let model = match agents::pick_model(self.model.as_deref(), &models, None, on_cli) {
            ModelPick::Candidate(m) | ModelPick::Cli(m) => Some(m),
            ModelPick::Default | ModelPick::Unmatched(_) => None,
        };
        if let Some(model) = &model {
            // A Claude model no candidate carries (`ModelPick::Cli`) runs
            // on a copy of the route's `claude_code` candidate, whose CLI
            // resolves it, ahead of the rest.
            if !route.candidates.iter().any(|c| c.model == *model)
                && agents::claude_model(model)
                && let Some(cli) = route
                    .candidates
                    .iter()
                    .find(|c| c.provider == "claude_code")
            {
                let mut cli = cli.clone();
                cli.model = model.clone();
                route.candidates.insert(0, cli);
            }
            route.candidates.sort_by_key(|c| c.model != *model);
        }
        if let Some(effort) = &self.effort {
            for c in &mut route.candidates {
                if let Some(level) = provider_effort(&c.provider, &c.model, effort) {
                    c.effort = Some(level);
                }
            }
        }
    }
}

/// The route a turn on `capability` runs: its own, or `default`, the one
/// `Router::pick` falls back to.
fn route_key<'a>(router: &Router, capability: &'a str) -> &'a str {
    if router.routes.contains_key(capability) {
        capability
    } else {
        "default"
    }
}

/// Whether `level` ranks above `current` (none, or a word off the scale,
/// ranks lowest): the rank `tui/ultrathink.rs`'s `raises` and `composer.js`'s
/// `raisesEffort` use, so a steer only ever raises a turn.
pub(crate) fn effort_raises(level: &str, current: Option<&str>) -> bool {
    const RANKS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
    let rank = |e: &str| RANKS.iter().position(|r| *r == e);
    rank(level) > current.and_then(rank)
}

/// The effort the running turn's next request on
/// `c` runs at when a steer raised the turn (`Sessions::raise_effort`, held
/// in the turn's pin), else `None`: the highest level `c` lists at or below
/// the raise (as `provider_effort` maps an agent's), when that ranks above
/// `c`'s own, so a failover candidate that lacks the level keeps its effort
/// and a level never lowers one. The turn chained after a steer asks the
/// same hook, so it stays unpinned with its whole route.
fn steer_raise(sessions: &Sessions, id: &str, c: &Candidate) -> Option<String> {
    const RANKS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
    let want = sessions.turn_pin(id).effort?;
    let listed = crate::serve::candidate_efforts(&c.provider, &c.model, &[]);
    let rank = RANKS.iter().position(|l| *l == want)?;
    let level = RANKS[..=rank]
        .iter()
        .rev()
        .find(|l| listed.iter().any(|e| e == **l))?;
    effort_raises(level, c.effort.as_deref()).then(|| level.to_string())
}

/// The effort the turn's final request ran `candidate` at: what the loop
/// applied of a steer's raise to it, else its own.
fn applied_effort(applied: &Applied, candidate: &Candidate) -> Option<String> {
    match applied.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        Some((provider, model, level))
            if *provider == candidate.provider && *model == candidate.model =>
        {
            Some(level.clone())
        }
        _ => candidate.effort.clone(),
    }
}

/// What the loop applied of a steer's raise: the provider, model and level
/// of the last attempt that took one.
type Applied = Arc<Mutex<Option<(String, String, String)>>>;

/// The router's hook for this turn. Each attempt
/// that `steer_raise` raises logs one `route` item with `raised: true`
/// naming the candidate that runs and the level it runs at (again only when
/// either changes), so the log never claims a raise no request took. The
/// second value is what was applied, for the turn's final `route` item.
fn effort_hook(
    sessions: &Sessions,
    dir: &Path,
    id: &str,
    mode: Option<String>,
) -> (omnix::router::EffortRaise, Applied) {
    let applied: Applied = Arc::default();
    let seen = applied.clone();
    let (sessions, dir, id) = (sessions.clone(), dir.to_path_buf(), id.to_string());
    let hook: omnix::router::EffortRaise = Arc::new(move |c| {
        let level = steer_raise(&sessions, &id, c)?;
        let key = (c.provider.clone(), c.model.clone(), level.clone());
        let mut last = seen.lock().unwrap_or_else(|p| p.into_inner());
        if last.as_ref() != Some(&key) {
            *last = Some(key);
            record(
                &dir,
                &sessions,
                &id,
                "route",
                json!({"provider": c.provider, "model": c.model, "effort": level, "mode": mode, "skipped": [], "raised": true}),
            );
        }
        Some(level)
    });
    (hook, applied)
}

/// The effort level `provider` takes for `wanted` on `model`
/// (`serve::candidate_efforts`: the model's own catalog levels when the
/// catalog lists it, else the provider's): `wanted` itself when listed,
/// else the highest listed level below it, and `None` for a model that
/// takes no level or a level no order knows.
fn provider_effort(provider: &str, model: &str, wanted: &str) -> Option<String> {
    const ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
    let accepted = crate::serve::candidate_efforts(provider, model, &[]);
    let rank = ORDER.iter().position(|l| *l == wanted)?;
    ORDER[..=rank]
        .iter()
        .rev()
        .find(|l| accepted.iter().any(|a| a == *l))
        .map(|l| l.to_string())
}

/// The workspace instructions, then the MCP servers' own
/// (`mcp_routes::attach_for_turn`), when any sent some.
fn with_mcp_instructions(text: String, mcp: &str) -> String {
    match (text.is_empty(), mcp.is_empty()) {
        (_, true) => text,
        (true, false) => mcp.to_string(),
        (false, false) => format!("{text}\n\n{mcp}"),
    }
}

/// The session's parent (a child agent's), from its `session` item.
fn session_parent(items: &[Value]) -> Option<String> {
    items.iter().find(|i| i["item"] == "session")?["data"]["parent"]
        .as_str()
        .map(str::to_string)
}

/// A typed child's system prompt: the workspace instructions,
/// then the agent file's own prompt, last, so the `claude_code` route can
/// hand it to `--agent` in place of appending it.
fn agent_system(text: String, agent: Option<&Agent>) -> String {
    match agent {
        Some(a) if text.is_empty() => a.prompt.clone(),
        Some(a) => format!("{text}\n\n{}", a.prompt),
        None => text,
    }
}

impl AppSpawner {
    /// The `session` item's `agent` for a typed spawn on `capability` in
    /// `cwd`: the agent itself, the candidate its model hint picked among
    /// the route's (`agents::pick_model`; `inherit`, or no `model` line at
    /// all as in Claude Code, taking the parent's model when the route
    /// carries it), and `note`, plain sentences one per line for a person:
    /// a hint no candidate carries, which then runs on the route default,
    /// and the claude only fields (`Agent::claude_only`) this route would
    /// not apply.
    fn agent_item(&self, agent: &Agent, capability: &str, cwd: &Path) -> Value {
        let (key, candidates): (String, Vec<(String, String)>) = {
            let router = self.router.lock().unwrap();
            let key = route_key(&router, capability);
            let candidates = router
                .routes
                .get(key)
                .map(|r| {
                    r.candidates
                        .iter()
                        .map(|c| (c.provider.clone(), c.model.clone()))
                        .collect()
                })
                .unwrap_or_default();
            (key.to_string(), candidates)
        };
        let models: Vec<String> = candidates.iter().map(|(_, m)| m.clone()).collect();
        let hint = agent.model.as_deref().unwrap_or("inherit");
        // A shipped agent's `cheapest` or
        // `dearest` names the route's candidate by price.
        let priced = priced_model(hint, &candidates, &self.prices);
        let hint = priced.as_deref().unwrap_or(hint);
        let parent_model = (hint == "inherit")
            .then(|| log::read(&self.home.join("runs").join(&self.parent_id)).ok())
            .flatten()
            .and_then(|items| inherited_model(&items));
        let on_cli = candidates.iter().any(|(p, _)| p == "claude_code");
        let mut item = serde_json::to_value(agent).unwrap_or_default();
        let mut notes = Vec::new();
        match agents::pick_model(Some(hint), &models, parent_model.as_deref(), on_cli) {
            ModelPick::Default => {}
            ModelPick::Candidate(model) | ModelPick::Cli(model) => {
                item["resolved_model"] = json!(model)
            }
            ModelPick::Unmatched(hint) => notes.push(match models.first() {
                Some(default) => format!(
                    "Agent {} asks for {hint}, which the {key} route does not offer, so it runs on {default}.",
                    agent.name
                ),
                None => format!(
                    "Agent {} asks for {hint}, which the {key} route does not offer.",
                    agent.name
                ),
            }),
        }
        // What the claude CLI would drop too: nothing when it reads the file
        // itself, else the nested fields an inline definition cannot carry.
        let cli_drops: Vec<&String> = if agents::cli_reads(agent, cwd, &user_home()) {
            Vec::new()
        } else {
            agent
                .claude_only
                .iter()
                .filter(|k| !agent.claude_fields.contains_key(*k))
                .collect()
        };
        let elsewhere = candidates.iter().any(|(p, _)| p != "claude_code");
        let dropped: Vec<&String> = if on_cli {
            cli_drops.clone()
        } else {
            agent.claude_only.iter().collect()
        };
        if !dropped.is_empty() {
            notes.push(format!(
                "Agent {} sets {}, which the {key} route does not apply.",
                agent.name,
                spoken_list(&dropped)
            ));
        }
        let cli_only: Vec<&String> = agent
            .claude_only
            .iter()
            .filter(|k| !cli_drops.contains(k))
            .collect();
        if on_cli && elsewhere && !cli_only.is_empty() {
            notes.push(format!(
                "Agent {} sets {}, which applies only while the claude CLI answers.",
                agent.name,
                spoken_list(&cli_only)
            ));
        }
        if !notes.is_empty() {
            item["note"] = json!(notes.join("\n"));
        }
        item
    }
}

/// The model of `candidates` (provider, model) that `hint` names by price
/// (`agents::CHEAPEST` or `agents::DEAREST`, the shipped agents' hints):
/// each priced at its input plus output rate, by the model's own row first
/// (a plan candidate is priced as its model's API row, so plan and key
/// candidates compare), a local model free. The first of equal prices
/// wins; `None` for any other hint or no candidate.
fn priced_model(
    hint: &str,
    candidates: &[(String, String)],
    prices: &BTreeMap<String, Price>,
) -> Option<String> {
    let price = |(provider, model): &(String, String)| {
        // An unpriced model reads as the dearest, as `auto::candidates`
        // sorts it: never as free.
        omnix::prices::budget_price(prices, provider, model)
            .map_or(f64::MAX, |(p, _)| p.input + p.output)
    };
    let pick = match hint {
        agents::CHEAPEST => candidates.iter().min_by(|a, b| {
            price(a)
                .partial_cmp(&price(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        agents::DEAREST => candidates.iter().rev().max_by(|a, b| {
            price(a)
                .partial_cmp(&price(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        _ => None,
    };
    pick.map(|(_, model)| model.clone())
}

/// `a`, `a and b`, `a, b and c`.
fn spoken_list(items: &[&String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!(
            "{} and {last}",
            rest.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The model a child whose agent says `inherit` takes from its parent's
/// log: the last `route` a turn settled on. A turn's `planned` route is
/// written before its run and names the candidate it tried first, not the
/// one that answered after a failover, so it counts only when the turn was
/// pinned (`pinned: true`), which never falls over. `None` when no turn has
/// settled yet: the child's route then runs its own order, which skips a
/// cooling candidate as the parent's did.
fn inherited_model(items: &[Value]) -> Option<String> {
    items
        .iter()
        .rev()
        .filter(|i| i["item"] == "route")
        .filter(|i| i["data"]["raised"] != true)
        .find(|i| i["data"]["planned"] != true || i["data"]["pinned"] == true)
        .and_then(|i| i["data"]["model"].as_str().map(str::to_string))
}

#[cfg(feature = "mods")]
thread_local! {
    /// Set while the spawn runs as the core of the mods' `agent.spawn`
    /// chain, so it is not raised twice.
    static IN_SPAWN_CORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `IN_SPAWN_CORE` held for its lifetime and cleared on drop, a panic
/// included, so a failed spawn never leaves later ones skipping the hooks.
#[cfg(feature = "mods")]
struct InSpawnCore;

#[cfg(feature = "mods")]
impl InSpawnCore {
    fn enter() -> Self {
        IN_SPAWN_CORE.with(|c| c.set(true));
        InSpawnCore
    }
}

#[cfg(feature = "mods")]
impl Drop for InSpawnCore {
    fn drop(&mut self) {
        IN_SPAWN_CORE.with(|c| c.set(false));
    }
}

/// A spawn's `cwd` `c` under the session folder `cwd`: where it lands
/// (`loader::landed_inside`), spelt plain (`mods::plain`, no Windows
/// verbatim prefix, which no child's folder is named with); a folder
/// outside the session's is refused.
#[cfg(feature = "mods")]
fn spawn_cwd(cwd: &Path, c: &str) -> Result<String, String> {
    let landed = omnix::mods::loader::landed_inside(cwd, &cwd.join(c))
        .ok_or_else(|| format!("{c} leads outside the session's folder"))?;
    Ok(omnix::mods::plain(landed).to_string_lossy().into_owned())
}

/// The agent types a spawn of the session whose log is `items` may run as,
/// a mod's steer included: every offered type the session's own agent may
/// spawn (`agents::spawnable`, its `tools: Agent(...)` limit) that no mod's
/// `agent.offer` hook hides, the one list the tool resolves against.
#[cfg(feature = "mods")]
fn steerable_types(items: &[Value], cwd: &Path, link: Option<&omnix::mods::Link>) -> Vec<Agent> {
    let narrow = tool_agent(items, &main_agent(items));
    agents::spawnable(offered_agents(cwd, &user_home()), narrow.as_ref())
        .into_iter()
        .filter(|a| link.is_none_or(|l| l.host.offers_agent(&l.scope, &a.name, &a.description)))
        .collect()
}

impl AppSpawner {
    /// `spawn` with the mods' `agent.spawn` chain around it.
    #[cfg(feature = "mods")]
    fn spawn_through_mods(
        &self,
        link: &omnix::mods::Link,
        req: SpawnRequest<'_>,
    ) -> Result<SpawnOutcome, String> {
        let kind = req
            .agent
            .map(|a| a.name.clone())
            .unwrap_or_else(|| agents::GENERAL_PURPOSE.to_string());
        // `model` is the agent's own, pinned: Omnix's spawn takes no per
        // call model, so a hook changing it fails visibly.
        let mut e = json!({
            "prompt": req.task,
            "description": req.description.unwrap_or_default(),
            "subagentType": kind,
            "model": req.agent.and_then(|a| a.model.clone()),
            "background": req.background,
            "tool_use_id": omnix::model::call_site().map(|s| s.id),
        });
        // The call's `cwd`, resolved as a mod's own spawn resolves it (one
        // outside the session's folder refuses the spawn), and the spawn's
        // isolation (the call's ask, else its type's file), when set.
        if let Some(c) = req.cwd {
            e["cwd"] =
                json!(spawn_cwd(&self.parent_cwd, c).map_err(|r| format!("agent.spawn: {r}"))?);
        }
        if let Some(isolation) = req.isolation {
            e["isolation"] = json!(isolation);
        }
        // What a steer may run as, read before the chain runs.
        // A log that cannot be read refuses the spawn: with no main agent
        // the list would lose the session's own `Agent(...)` limit.
        let items = read_retried(&self.home.join("runs").join(&self.parent_id))
            .map_err(|e| format!("the session's log could not be read: {e:#}"))?;
        let types = steerable_types(&items, &self.parent_cwd, Some(link));
        // The call's own isolation, apart from the one its type's file
        // gave, so a steer takes the new type's file instead.
        let asked = req
            .isolation
            .filter(|_| omnix::tools::spawn::isolation_for(None, req.agent).is_none())
            .map(|_| "worktree");
        let outcome: std::cell::RefCell<Option<Result<SpawnOutcome, String>>> =
            std::cell::RefCell::new(None);
        let mut core = |e: Value| -> Value {
            let task = e["prompt"].as_str().unwrap_or(req.task).to_string();
            let description = e["description"].as_str().map(str::to_string);
            // A hook's `subagentType` steers the spawn to that type, resolved
            // against the list the tool resolves against (`steerable_types`);
            // a name not on it refuses the spawn. The steered type's own
            // `isolation` applies, the call's asked one kept.
            let steered = match e["subagentType"].as_str() {
                Some(name) if name != kind => {
                    match agents::resolve(&types, &json!({"subagent_type": name})) {
                        Ok(found) => Some(found),
                        Err(_) => {
                            let reason =
                                format!("agent.spawn: no agent type {name} is offered here");
                            *outcome.borrow_mut() = Some(Err(reason.clone()));
                            return json!({"deny": reason});
                        }
                    }
                }
                _ => None,
            };
            let (agent, isolation) = match steered {
                Some(found) => (found, omnix::tools::spawn::isolation_for(asked, found)),
                None => (req.agent, req.isolation),
            };
            let run = {
                let _core = InSpawnCore::enter();
                self.spawn(SpawnRequest {
                    task: &task,
                    description: description.as_deref().filter(|d| !d.is_empty()),
                    background: e["background"].as_bool().unwrap_or(req.background),
                    agent,
                    isolation,
                    ..req.clone()
                })
            };
            let answer = match &run {
                Ok(o) => json!({"model": null, "agentId": o.child_id}),
                Err(reason) => json!({"deny": reason}),
            };
            *outcome.borrow_mut() = Some(run);
            answer
        };
        let answer = link
            .host
            .dispatch("agent.spawn", e, &link.scope, &mut core)?;
        if let Some(reason) = answer["deny"].as_str() {
            return Err(reason.to_string());
        }
        outcome
            .into_inner()
            .unwrap_or_else(|| Err("a mod's agent.spawn hook answered without spawning".into()))
    }
}

impl Spawner for AppSpawner {
    /// The spawn through every mod's `agent.spawn` hook first:
    /// a hook rewrites `prompt`, `description`, `background` or
    /// `subagentType` (an offered type, else refused; its isolation the
    /// call's own ask, else the steered type's file), or answers `{deny}`;
    /// `model` is pinned. The spawn itself is the core.
    fn spawn(&self, req: SpawnRequest<'_>) -> Result<SpawnOutcome, String> {
        #[cfg(feature = "mods")]
        if !IN_SPAWN_CORE.with(std::cell::Cell::get)
            && let Some(link) = mods_link(&self.home, &self.parent_cwd, &self.parent_id)
            && link.host.hooks("agent.spawn", &link.scope)
        {
            return self.spawn_through_mods(&link, req);
        }
        self.make_child(req, None)
    }

    fn fork(&self, req: SpawnRequest<'_>, from: Option<u64>) -> Result<SpawnOutcome, String> {
        // The `agent_fork` call itself, which the child's copy closes as
        // where it forked.
        let call_id = omnix::model::call_site().map(|site| site.id);
        self.make_child(req, Some((from, call_id)))
    }

    /// Runs every task as a foreground child on a thread of its own, at
    /// most `max_parallel` at once and never more than the places the
    /// session's `[agents] max_children` cap has left, each further task
    /// starting as one ends.
    fn batch(
        &self,
        reqs: Vec<SpawnRequest<'_>>,
        max_parallel: Option<usize>,
    ) -> Vec<Result<SpawnOutcome, String>> {
        let cap = crate::config::Config::load(&self.home)
            .map(|c| c.agents.max_children)
            .unwrap_or_else(|_| crate::config::AgentsConfig::default().max_children);
        let live = live_children(&self.sessions, &self.home)
            .iter()
            .filter(|p| **p == self.parent_id)
            .count();
        let at_once = max_parallel
            .unwrap_or(cap)
            .min(cap.saturating_sub(live))
            .max(1);
        let results: Vec<Mutex<Option<Result<SpawnOutcome, String>>>> =
            reqs.iter().map(|_| Mutex::new(None)).collect();
        let next = Mutex::new(0usize);
        std::thread::scope(|scope| {
            for _ in 0..at_once.min(reqs.len()) {
                scope.spawn(|| {
                    loop {
                        let i = {
                            let mut next = next.lock().unwrap_or_else(|p| p.into_inner());
                            let i = *next;
                            *next += 1;
                            i
                        };
                        let Some(req) = reqs.get(i) else { break };
                        let req = SpawnRequest {
                            background: false,
                            ..req.clone()
                        };
                        let mut outcome = self.spawn(req);
                        if let Ok(o) = &mut outcome {
                            let dir = self.home.join("runs").join(&o.child_id);
                            o.extra.insert("aborted".into(), json!(ended_aborted(&dir)));
                        }
                        *results[i].lock().unwrap_or_else(|p| p.into_inner()) = Some(outcome);
                    }
                });
            }
        });
        results
            .into_iter()
            .map(|r| {
                r.into_inner()
                    .unwrap_or_else(|p| p.into_inner())
                    .unwrap_or_else(|| Err("the batch never reached this task".into()))
            })
            .collect()
    }

    fn wait(&self, id: &str, timeout: Duration) -> Result<Waited, String> {
        self.child(id)?;
        let deadline = Instant::now() + timeout;
        let stop = self.sessions.stop_flag(&self.parent_id);
        loop {
            let dir = self.home.join("runs").join(id);
            // A child whose answer is being
            // checked, or is on its one retry, has not ended yet.
            if !self.sessions.is_running(id)
                && self.sessions.parked(id).is_none()
                && !schema_pending(&dir)
            {
                let (extra, error) = child_result(&dir);
                let mut extra = extra;
                if let Some(error) = error {
                    extra.insert("error".into(), json!(error));
                }
                return Ok(Waited::Ended {
                    text: final_assistant_text(&dir),
                    aborted: ended_aborted(&dir),
                    extra,
                });
            }
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("the wait was stopped".to_string());
            }
            if Instant::now() >= deadline {
                return Ok(Waited::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A steer for a child whose turn runs; a new turn for one that
    /// ended, handed back as a background child's.
    fn send(&self, id: &str, text: &str) -> Result<Sent, String> {
        self.child(id)?;
        if self.sessions.steer(id, Steer::parent(text), None).is_ok() {
            return Ok(Sent::Queued);
        }
        if self.sessions.parked(id).is_some() {
            return Err(format!(
                "child agent {id} is waiting on a decision, so it cannot take a message"
            ));
        }
        let capability = log::read(&self.home.join("runs").join(id))
            .ok()
            .and_then(|items| {
                items
                    .first()
                    .and_then(|h| h["capability"].as_str().map(str::to_string))
            })
            .unwrap_or_else(|| self.capability.clone());
        {
            let _gate = SPAWN_GATE.lock().unwrap_or_else(|p| p.into_inner());
            self.check_stopped(&[])?;
            self.check_caps()?;
            // An idle compaction pass holding the child gives
            // way.
            crate::serve::cancel_idle_pass(&self.sessions, id);
            if !self.sessions.try_start_turn(id) {
                return Err(format!(
                    "child agent {id} has a turn starting, so it cannot take a message now"
                ));
            }
        }
        let this = self.clone();
        let (child, text) = (id.to_string(), text.to_string());
        std::thread::spawn(move || {
            let mut guard = ChildGuard {
                spawner: this.clone(),
                child: child.clone(),
                finished: false,
                hand_back: true,
            };
            // The turn that resumes the child is the
            // parent's message, marked as its steer would be.
            let mut ctx = this.turn_context(child.clone(), capability, &text);
            ctx.marks = Steer::parent(text).marks();
            run_turn(ctx);
            child_turn_ended(&this.home, &child);
            guard.finished = true;
            hand_back(&this.sessions, &this.home, &this.parent_id, &child);
        });
        Ok(Sent::Resumed)
    }

    fn stop(&self, id: &str) -> Result<Vec<String>, String> {
        self.child(id)?;
        Ok(abort_tree(&self.sessions, &self.home, id))
    }
}

/// The server's hook host (`hooks::HookHost`): an
/// async hook's `hook` item and error line on the session's log, an
/// `asyncRewake` hook's turn, an `agent` hook's child and an `mcp_tool`
/// hook's call, each on the session the event fired in.
#[derive(Clone)]
pub(crate) struct ServeHookHost {
    /// Finished async hooks' context for each session's next turn
    /// (`take_async_context`).
    pub pending: Arc<Mutex<HashMap<String, Vec<String>>>>,
    pub home: PathBuf,
    pub router: Arc<Mutex<Router>>,
    pub providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    pub prices: Arc<BTreeMap<String, Price>>,
    pub sessions: Sessions,
    pub server_cwd: PathBuf,
    pub brain_workspace: Option<PathBuf>,
}

/// Each server's hook host by its home (`register_hook_host`), so two
/// servers in one process (the tests' rigs) never share one.
static HOOK_HOSTS: LazyLock<Mutex<HashMap<PathBuf, Arc<ServeHookHost>>>> =
    LazyLock::new(Default::default);

/// Makes `host` the one every runner of its home's sessions carries
/// (`session_runner`).
pub(crate) fn register_hook_host(host: Arc<ServeHookHost>) {
    HOOK_HOSTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(host.home.clone(), host);
}

/// Drops the hook host of the server at `omnix_home`, as it stops.
pub(crate) fn unregister_hook_host(omnix_home: &Path) {
    HOOK_HOSTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(omnix_home);
}

fn hook_host(omnix_home: &Path) -> Option<Arc<ServeHookHost>> {
    HOOK_HOSTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(omnix_home)
        .cloned()
}

/// How long a rewake waits for its session to be idle.
const WAKE_WAIT: Duration = Duration::from_secs(600);

/// The most finished async hooks' texts kept per session for its next
/// turn; older ones are dropped.
const MAX_PENDING: usize = 20;

/// `list` with `texts` added, cut to its `MAX_PENDING` newest.
fn keep_newest(list: &mut Vec<String>, texts: Vec<String>) {
    list.extend(texts);
    let over = list.len().saturating_sub(MAX_PENDING);
    list.drain(..over);
}

/// What a child's turn leaves behind once it ends: its
/// FileChanged watches and the async context no later turn of it will
/// read, as `session_end` drops them for a session. A session's delete
/// calls it for every session it removes, so a child a resumed decision
/// ran (`resume_turn`, `resume_bridge_decision`, `resume_trust`) keeps
/// neither past its delete.
pub(crate) fn child_turn_ended(omnix_home: &Path, id: &str) {
    omnix::conventions::hooks::unwatch(Some(omnix_home), id);
    take_async_context(omnix_home, id);
}

/// The most turns `asyncRewake` hooks start in a row before a person's
/// own message, as `run.rs`'s `MAX_STOP_BLOCKS` bounds a Stop hook.
pub(crate) const MAX_WAKES: usize = 3;

/// How many turns at the end of the log an `asyncRewake` hook started in
/// a row: the trailing `user` items marked `system: true`.
fn wakes_in_a_row(items: &[Value]) -> usize {
    items
        .iter()
        .rev()
        .filter(|i| i["item"] == "user")
        // A monitor's wake is counted apart
        // (`loops.rs`), so it never spends a hook's.
        .filter(|u| u["data"]["monitor"] != true)
        .take_while(|u| u["data"]["system"] == true)
        .count()
}

impl ServeHookHost {
    /// The capability session `id` routes on, from its log's header.
    fn capability(&self, id: &str) -> String {
        log::read(&self.home.join("runs").join(id))
            .ok()
            .and_then(|items| {
                items
                    .first()
                    .and_then(|h| h["capability"].as_str().map(str::to_string))
            })
            .unwrap_or_else(|| "default".to_string())
    }

    fn turn(&self, id: &str, text: &str) -> TurnContext {
        TurnContext {
            home: self.home.clone(),
            id: id.to_string(),
            capability: self.capability(id),
            text: text.to_string(),
            router: self.router.clone(),
            providers: self.providers.clone(),
            prices: self.prices.clone(),
            sessions: self.sessions.clone(),
            server_cwd: self.server_cwd.clone(),
            brain_workspace: self.brain_workspace.clone(),
            model: None,
            provider: None,
            effort: None,
            mode: None,
            attachments: Vec::new(),
            marks: json!({"system": true}),
        }
    }
}

impl ServeHookHost {
    /// The context finished async hooks left for session `id`, once.
    fn take_context(&self, id: &str) -> Vec<String> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
            .unwrap_or_default()
    }
}

/// The context finished async hooks left for session `id` on this home's
/// server, which its next turn sends after its `user` item.
fn take_async_context(omnix_home: &Path, id: &str) -> Vec<String> {
    hook_host(omnix_home)
        .map(|host| host.take_context(id))
        .unwrap_or_default()
}

impl omnix::conventions::hooks::HookHost for ServeHookHost {
    /// Keeps the 20 newest (`MAX_PENDING`) per session.
    fn context(&self, session: &str, texts: Vec<String>) {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        keep_newest(pending.entry(session.to_string()).or_default(), texts);
    }

    fn record(&self, session: &str, kind: &str, data: Value) {
        record(
            &self.home.join("runs").join(session),
            &self.sessions,
            session,
            kind,
            data,
        );
    }

    /// Waits, bounded, for the session to be idle (no turn running or
    /// parked), then runs `text` as a turn whose `user` item carries
    /// `system: true`, unless `MAX_WAKES` such turns already ran in a row
    /// or the wait ran out, each said in a hook line. A session gone
    /// meanwhile wakes nothing and has nowhere to say so.
    fn wake(&self, session: &str, text: &str) {
        let this = self.clone();
        let (id, text) = (session.to_string(), text.to_string());
        std::thread::spawn(move || {
            let deadline = Instant::now() + WAKE_WAIT;
            let dir = this.home.join("runs").join(&id);
            let dropped = |why: &str| {
                record_hook_lines(&dir, &this.sessions, &id, &[why.to_string()]);
            };
            // A session whose header cannot be read is not woken: whether
            // it is an agent hook's child cannot be known.
            // An older session with no session item reads as a top level
            // one; a log that cannot be read is not woken.
            let Ok(header) = log::read_session(&dir) else {
                dropped(
                    "An asyncRewake hook's wake was dropped: the session's log could not be read.",
                );
                return;
            };
            let header = header.unwrap_or_default();
            // An `agent` hook's child answers its hook once; nobody reads a
            // woken turn of it.
            if header["kind"] == "agent" && header["hook_agent"] == true {
                dropped("An asyncRewake hook does not wake an agent hook's child.");
                return;
            }
            loop {
                if !dir.is_dir() {
                    return;
                }
                if Instant::now() > deadline {
                    dropped(
                        "An asyncRewake hook's wake was dropped: the session stayed busy for ten minutes.",
                    );
                    return;
                }
                // An idle compaction pass holding the session gives way
                // to the wake.
                crate::serve::cancel_idle_pass(&this.sessions, &id);
                if this.sessions.parked(&id).is_none() && !this.sessions.is_running(&id) {
                    if wakes_in_a_row(&log::read(&dir).unwrap_or_default()) >= MAX_WAKES {
                        dropped(
                            "An asyncRewake hook's wake was dropped: three woken turns ran in a row.",
                        );
                        return;
                    }
                    if this.sessions.try_start_turn(&id) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let ctx = this.turn(&id, &text);
            let idle = crate::serve::IdleCtx::of_turn(&ctx);
            let began = crate::serve::idle_generation(&id);
            run_turn(ctx);
            if header["kind"] == "agent" {
                child_turn_ended(&this.home, &id);
            } else {
                // The woken turn of a top level session ends like any
                // other.
                crate::serve::idle_compact(&idle, &id, began);
            }
        });
    }

    /// A background child of the session, typed `hook-agent` with the
    /// readers alone, waited for within the call's timeout (then stopped).
    fn agent(
        &self,
        call: &omnix::conventions::hooks::AgentCall,
    ) -> omnix::conventions::hooks::AgentAnswer {
        use omnix::conventions::hooks::{AGENT_SYSTEM, AgentAnswer, HOOK_AGENT};
        let spawner = AppSpawner {
            home: self.home.clone(),
            parent_id: call.session.clone(),
            parent_cwd: call.cwd.clone(),
            capability: self.capability(&call.session),
            router: self.router.clone(),
            providers: self.providers.clone(),
            prices: self.prices.clone(),
            sessions: self.sessions.clone(),
            server_cwd: self.server_cwd.clone(),
            brain_workspace: self.brain_workspace.clone(),
        };
        let agent = Agent {
            name: HOOK_AGENT.to_string(),
            description: "Checks one condition for a hook, reading files.".to_string(),
            tools: Some(vec!["Read".into(), "Grep".into(), "Glob".into()]),
            disallowed_tools: Vec::new(),
            model: call.model.clone(),
            effort: None,
            prompt: AGENT_SYSTEM.to_string(),
            path: PathBuf::new(),
            claude_only: Vec::new(),
            claude_fields: serde_json::Map::new(),
        };
        let cwd = call.cwd.display().to_string();
        let made = spawner.make_child_as(
            SpawnRequest {
                task: &call.prompt,
                description: Some("Agent hook"),
                capability: None,
                cwd: Some(&cwd),
                background: true,
                agent: Some(&agent),
                isolation: None,
                output_schema: None,
            },
            None,
            true,
        );
        let child = match made {
            Ok(outcome) => outcome.child_id,
            Err(why) => {
                return AgentAnswer {
                    child: None,
                    answer: Err(format!("the agent hook's child could not start: {why}")),
                };
            }
        };
        let answer = match spawner.wait(&child, call.timeout) {
            Ok(Waited::Ended {
                text: Some(text),
                aborted: false,
                ..
            }) => Ok(text),
            Ok(Waited::Ended { .. }) => Err("the agent hook's child ended with no answer".into()),
            Ok(Waited::TimedOut) => {
                let _ = spawner.stop(&child);
                Err("hook timed out".into())
            }
            Err(why) => Err(why),
        };
        AgentAnswer {
            child: Some(child),
            answer,
        }
    }

    /// The call as the model's would be judged before it runs: a deny rule
    /// naming `mcp__<server>__<tool>` (the session's settings, its MCP
    /// aliases) or a mod's `tool.check` deny refuses it; an ask does not
    /// stop it, as no one is there to ask.
    fn mcp_tool(
        &self,
        session: &str,
        server: &str,
        tool: &str,
        input: &Value,
        timeout: Duration,
    ) -> Result<(String, bool), String> {
        let dir = self.home.join("runs").join(session);
        let items = log::read(&dir).unwrap_or_default();
        let (cwd, _) = session_settings(&items, &self.server_cwd);
        let tools = crate::mcp_routes::session_tools(&self.sessions, session, &self.home);
        let rules = tools.govern(Rules::from_settings(
            &settings::load(&cwd, &user_home()).permissions,
        ));
        let name = format!(
            "mcp__{}__{}",
            omnix::conventions::mcp::sanitize(server),
            omnix::conventions::mcp::sanitize(tool)
        );
        let decision = rules.decide(&name, input, &cwd);
        #[cfg(feature = "mods")]
        let decision = match mods_link(&self.home, &cwd, session) {
            // A mod's `decider: "person"` ask has no one to ask here.
            Some(link) => {
                let reads = rules.reads(&name, input);
                match omnix::mods::tools::judge(&link, &cwd, &name, input, decision, reads) {
                    judged if judged.person => Decision::Deny(judged.reason.unwrap_or_default()),
                    judged => judged.decision,
                }
            }
            None => decision,
        };
        if let Decision::Deny(reason) = decision {
            return Err(format!("{name} is refused: {reason}"));
        }
        tools.call_server_tool(server, tool, input, timeout)
    }
}

/// The children whose answer is being checked against their
/// `output_schema`, or is on its one retry, by log folder (a session id
/// alone can repeat across homes, as tests' do): `agent_wait` waits for
/// them.
static SCHEMA_PENDING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

fn schema_pending(dir: &Path) -> bool {
    SCHEMA_PENDING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(dir)
}

/// A child's result fields beside its text:
/// `branch` and `changed_files` for a child in a worktree, `output` for an
/// answer that matches its `output_schema`, and the error when it does
/// not.
fn child_result(dir: &Path) -> (serde_json::Map<String, Value>, Option<String>) {
    let mut extra = serde_json::Map::new();
    if let Some(Value::Object(fields)) = crate::worktrees::result_fields(dir) {
        extra.extend(fields);
    }
    let schema = log::read_session(dir)
        .ok()
        .flatten()
        .and_then(|s| s.get("output_schema").cloned());
    let Some(schema) = schema else {
        return (extra, None);
    };
    let text = final_assistant_text(dir).unwrap_or_default();
    match checked(&schema, &text) {
        Ok(value) => {
            extra.insert("output".into(), value);
            (extra, None)
        }
        Err(errors) => {
            // A turn `agent_send` resumed has no retry of its own.
            let retried = log::read(dir)
                .unwrap_or_default()
                .iter()
                .rev()
                .find(|i| i["item"] == "user")
                .is_some_and(|u| u["data"]["schema_retry"] == true);
            let after = if retried { " after one retry" } else { "" };
            (
                extra,
                Some(format!(
                    "the child's answer did not match output_schema{after}: {errors}"
                )),
            )
        }
    }
}

/// `text` read as JSON and checked against `schema`, the errors joined.
fn checked(schema: &Value, text: &str) -> Result<Value, String> {
    let value = omnix::tools::spawn::answer_value(text)?;
    omnix::tools::spawn::check_schema(schema, &value)
        .map(|()| value)
        .map_err(|errors| errors.join("; "))
}

impl AppSpawner {
    /// `spawn` and `fork`'s one path: the checks, the worktree when the
    /// child asks for one, the child's log (a fork's copy when `fork` is
    /// set, with the cut and the call that made it), then its turn on this
    /// thread or a fresh one, its answer checked against `output_schema`.
    fn make_child(
        &self,
        req: SpawnRequest<'_>,
        fork: Option<(Option<u64>, Option<String>)>,
    ) -> Result<SpawnOutcome, String> {
        self.make_child_as(req, fork, false)
    }

    /// `make_child`, with `hook` for an `agent` hook's own child: its
    /// session item is marked `hook_agent: true`, which no spawn the model
    /// or a mod makes can set, and as a background child whose end the
    /// caller waits for itself it leaves no `agent_done` on its parent's
    /// log.
    fn make_child_as(
        &self,
        req: SpawnRequest<'_>,
        fork: Option<(Option<u64>, Option<String>)>,
        hook: bool,
    ) -> Result<SpawnOutcome, String> {
        let hands_back = !hook;
        let SpawnRequest {
            task,
            description,
            capability,
            cwd,
            background,
            agent,
            isolation,
            output_schema,
        } = req;
        // A chain that loops or cannot be read is refused, never read as
        // a short one; each refusal names its own cause.
        let ancestors = match chain_of(&self.home, &self.parent_id, 3) {
            Chain::Root { ancestors } if ancestors.len() < 3 => ancestors,
            Chain::Root { .. } => {
                return Err(
                    "this session is three levels deep already and may not spawn another child"
                        .to_string(),
                );
            }
            Chain::TooDeep => {
                return Err("this session's parent chain runs past three levels, so it may not spawn another child".to_string());
            }
            Chain::Cycle { at } => {
                return Err(format!(
                    "this session's parent chain loops back to {at}, so it may not spawn another child"
                ));
            }
            Chain::Unreadable { at } => {
                return Err(format!(
                    "the log of {at}, in this session's parent chain, could not be read, so it may not spawn another child"
                ));
            }
        };
        let capability = capability.unwrap_or(&self.capability).to_string();
        let cwd_path = cwd
            .map(PathBuf::from)
            .unwrap_or_else(|| self.parent_cwd.clone());
        // The child is offered what its parent was (`run_command`), and an
        // agent's `tools` narrow from there, as a Claude Code subagent
        // listing Bash gets Bash.
        // Never read as empty: the parent's cap must reach the child.
        let parent_items = read_retried(&self.home.join("runs").join(&self.parent_id))
            .map_err(|e| format!("could not read this session's log: {e:#}"))?;
        let tools: &[&str] = if session_settings(&parent_items, &self.server_cwd).1 {
            &["run_command"]
        } else {
            &[]
        };
        let child_id = crate::ids::new_run_id();
        // The child's own worktree, named after
        // it, made before the caps are taken (git can take a while) and
        // taken back when the child is refused.
        let made = match isolation {
            Some(_) => Some(crate::worktrees::create(&cwd_path, &child_id).map_err(|r| {
                let sentence = r.sentence();
                if sentence.contains("is not inside a git repository") {
                    format!(
                        "{} is not inside a git repository, so a child cannot work in a worktree of it",
                        cwd_path.display()
                    )
                } else {
                    sentence
                }
            })?),
            None => None,
        };
        let drop_worktree = |made: &Option<crate::worktrees::Created>| {
            if let Some(info) = made
                .as_ref()
                .and_then(|m| crate::worktrees::Info::of(&json!({"worktree": m.info})))
            {
                let _ = crate::worktrees::remove(&info);
            }
        };
        let child_cwd = made
            .as_ref()
            .map(|m| m.cwd.clone())
            .unwrap_or_else(|| cwd_path.clone());
        let mut extra: Vec<(&str, Value)> = session_scope(&parent_items)
            .map(|scope| ("tool_scope", json!(scope)))
            .into_iter()
            .collect();
        if let Some(m) = &made {
            extra.push(("worktree", m.info.clone()));
        }
        if let Some(schema) = output_schema {
            extra.push(("output_schema", schema.clone()));
        }
        if hook {
            extra.push(("hook_agent", json!(true)));
        }
        let task = match output_schema {
            Some(schema) => format!("{task}{}", omnix::tools::spawn::contract_block(schema)),
            None => task.to_string(),
        };
        // The caps are checked, and the child created and marked running,
        // under one lock, so two spawns at once never both take the last
        // place.
        {
            let _gate = SPAWN_GATE.lock().unwrap_or_else(|p| p.into_inner());
            let checked = self
                .check_stopped(&ancestors)
                .and_then(|()| self.check_caps());
            if let Err(e) = checked {
                drop_worktree(&made);
                return Err(e);
            }
            let created = match &fork {
                None => self
                    .sessions
                    .create_session_as(
                        child_id.clone(),
                        &capability,
                        child_cwd.to_str(),
                        tools,
                        Some(&self.parent_id),
                        "agent",
                        agent.map(|a| self.agent_item(a, &capability, &child_cwd)),
                        description,
                        &extra,
                    )
                    .map(|_| ())
                    .map_err(|e| format!("could not create the child session: {e}")),
                Some((from, call_id)) => {
                    let mut session = json!({
                        "cwd": child_cwd.to_str(),
                        "tools": tools,
                        "parent": self.parent_id,
                        "kind": "agent",
                        "forked_from": {"source": self.parent_id, "at_item": from},
                    });
                    for (key, value) in &extra {
                        session[*key] = value.clone();
                    }
                    let child = crate::session::ChildFork {
                        session,
                        call_id: call_id.clone(),
                        title: description.unwrap_or("Forked agent").to_string(),
                    };
                    self.sessions
                        .fork_child(&self.parent_id, *from, &child_id, child)
                        .map_err(|e| match e {
                            crate::session::ForkError::BadIndex(why) => why,
                            crate::session::ForkError::NotFound => {
                                "this session's log could not be read".to_string()
                            }
                            crate::session::ForkError::Running => {
                                "this session cannot be forked now".to_string()
                            }
                            crate::session::ForkError::Io(why) => {
                                format!("could not write the forked child: {why}")
                            }
                        })
                }
            };
            if let Err(e) = created {
                drop_worktree(&made);
                return Err(e);
            }
            // Marked running the way a client's own turn is, so its row
            // reads `running` and a delete of its parent without `?force=1`
            // is a 409 while it works; `drive` clears it through
            // `finish_turn` or `park`.
            self.sessions.try_start_turn(&child_id);
            // The child starts from its parent's choice and
            // the narrowest mode the parent's settings named.
            self.sessions.inherit_sandbox(&self.parent_id, &child_id);
        }
        let child_dir = self.home.join("runs").join(&child_id);
        // A child in its own worktree starts in another
        // folder than its parent's, Claude Code's CwdChanged, on its hooks.
        if made.is_some() {
            let hooks = session_runner(&self.home, &child_cwd, &user_home(), &child_id, None, None);
            omnix::conventions::cwd_changed(&hooks, &cwd_path, &child_cwd);
            record_hook_lines(&child_dir, &self.sessions, &child_id, &hooks.take_notices());
        }
        if output_schema.is_some() {
            SCHEMA_PENDING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(child_dir.clone());
        }
        if background {
            let this = self.clone();
            let child_id_bg = child_id.clone();
            std::thread::spawn(move || {
                // Ends the child and hands an error back if its turn
                // panics, so it never holds a cap's place.
                let mut guard = ChildGuard {
                    spawner: this.clone(),
                    child: child_id_bg.clone(),
                    finished: false,
                    hand_back: hands_back,
                };
                let ctx = this.turn_context(child_id_bg.clone(), capability.clone(), &task);
                run_turn(ctx);
                this.schema_retry(&child_id_bg, &capability);
                child_turn_ended(&this.home, &child_id_bg);
                guard.finished = true;
                if hands_back {
                    hand_back(&this.sessions, &this.home, &this.parent_id, &child_id_bg);
                }
            });
            Ok(SpawnOutcome {
                child_id,
                ..Default::default()
            })
        } else {
            // The same guard as a background child's: a panic in the
            // child's turn ends it and frees its place, and the spawn's own
            // result carries the error, as a foreground child hands back
            // through that result rather than an `agent_done`.
            let mut guard = ChildGuard {
                spawner: self.clone(),
                child: child_id.clone(),
                finished: false,
                hand_back: false,
            };
            let ctx = self.turn_context(child_id.clone(), capability.clone(), &task);
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_turn(ctx);
                self.schema_retry(&child_id, &capability);
            }));
            child_turn_ended(&self.home, &child_id);
            if ran.is_err() {
                SCHEMA_PENDING
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&child_dir);
                drop(guard);
                return Err(format!("child agent {child_id}: {CHILD_PANICKED}"));
            }
            guard.finished = true;
            let text = final_assistant_text(&child_dir);
            let (extra, error) = child_result(&child_dir);
            Ok(SpawnOutcome {
                child_id,
                text,
                extra,
                error,
            })
        }
    }

    /// A child's one correction turn: when its
    /// session keeps an `output_schema` and its last reply does not match
    /// it, one more turn with the errors (`schema_retry: true`); then the
    /// child is no longer pending for `agent_wait`.
    fn schema_retry(&self, child: &str, capability: &str) {
        let dir = self.home.join("runs").join(child);
        let schema = log::read_session(&dir)
            .ok()
            .flatten()
            .and_then(|s| s.get("output_schema").cloned());
        let ended_well = !ended_aborted(&dir) && self.sessions.parked(child).is_none();
        if let Some(schema) = schema
            && ended_well
            && let Err(errors) = checked(&schema, &final_assistant_text(&dir).unwrap_or_default())
            && self.sessions.try_start_turn(child)
        {
            let mut ctx = self.turn_context(
                child.to_string(),
                capability.to_string(),
                &omnix::tools::spawn::retry_text(&errors),
            );
            ctx.marks = json!({"schema_retry": true});
            run_turn(ctx);
        }
        SCHEMA_PENDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&dir);
    }
}

/// Held while a spawn checks the caps and creates its child,
/// so the count it read is still the count when the child is marked
/// running.
static SPAWN_GATE: Mutex<()> = Mutex::new(());

/// A background child's thread: when it unwinds before its turn ended (a
/// panic), the child is ended with an `error`, its place under the caps
/// freed, and an `agent_done` carrying the error handed back.
struct ChildGuard {
    spawner: AppSpawner,
    child: String,
    finished: bool,
    /// A background child's: the error goes back as an `agent_done`. A
    /// foreground child's spawn returns it instead.
    hand_back: bool,
}

/// What a child whose turn panicked logs and hands back.
const CHILD_PANICKED: &str = "the child agent's turn failed: its thread panicked";

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let AppSpawner {
            sessions,
            home,
            parent_id,
            ..
        } = &self.spawner;
        let dir = home.join("runs").join(&self.child);
        // A child that panicked is checked no more, so `agent_wait` ends.
        SCHEMA_PENDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&dir);
        let message = CHILD_PANICKED;
        record(
            &dir,
            sessions,
            &self.child,
            "error",
            json!({"message": message}),
        );
        record(
            &dir,
            sessions,
            &self.child,
            "turn.done",
            json!({"stop": {"type": "other", "reason": "error"}, "ts": crate::ids::now_string()}),
        );
        sessions.finish_turn(&self.child);
        if !self.hand_back {
            return;
        }
        let mut handback = handback_of(sessions, home, parent_id, &self.child);
        handback.result["is_error"] = json!(true);
        handback.result["content"]["error"] = json!(message);
        let parent_dir = home.join("runs").join(parent_id);
        let mut all = handbacks();
        match all.get_mut(&parent_dir) {
            Some(waiting) if waiting.open => waiting.queue.push(handback),
            _ => handback.land(&parent_dir),
        }
    }
}

impl AppSpawner {
    /// Refuses a spawn while a Stop is landing on this session or on any
    /// ancestor whose turn still runs or waits (`abort_tree` sets them all
    /// under `SPAWN_GATE`, which the caller holds), so no child escapes a
    /// tree abort. An idle ancestor's flag is a past Stop's and refuses
    /// nothing.
    fn check_stopped(&self, ancestors: &[String]) -> Result<(), String> {
        let flagged = |id: &str| {
            self.sessions
                .stop_flag(id)
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        // The caller spawns from inside its own turn, whose start cleared
        // any older flag, so a flag on it is this Stop's.
        if flagged(&self.parent_id) {
            return Err("this session is being stopped, so it may not spawn another child".into());
        }
        for a in ancestors {
            let live = self.sessions.is_running(a) || self.sessions.parked(a).is_some();
            if live && flagged(a) {
                return Err(format!(
                    "{a}, above this session, is being stopped, so this session may not spawn another child"
                ));
            }
        }
        Ok(())
    }

    /// `[agents] max_children` and `max_total` (`config.rs`), read now, so
    /// an edit holds from the next spawn; a config that cannot be read
    /// keeps the defaults, with a notice on the server's output. Each
    /// refusal names its cap.
    fn check_caps(&self) -> Result<(), String> {
        let caps = match crate::config::Config::load(&self.home) {
            Ok(cfg) => cfg.agents,
            Err(e) => {
                eprintln!(
                    "omnix serve: config.toml could not be read ({e:#}), so the [agents] caps are the defaults"
                );
                Default::default()
            }
        };
        let live = live_children(&self.sessions, &self.home);
        if live.iter().filter(|p| **p == self.parent_id).count() >= caps.max_children {
            return Err(format!(
                "this session already has {} child agents running, the [agents] max_children cap, so it may not spawn another",
                caps.max_children
            ));
        }
        if live.len() >= caps.max_total {
            return Err(format!(
                "this server already has {} child agents running, the [agents] max_total cap, so this session may not spawn another",
                caps.max_total
            ));
        }
        Ok(())
    }

    /// `Ok` when `id` is a child this session spawned: a plain name whose
    /// log's `session` item names this session as its `parent`.
    fn child(&self, id: &str) -> Result<(), String> {
        let parent = crate::ids::is_plain_name(id)
            .then(|| log::read_session(&self.home.join("runs").join(id)).ok())
            .flatten()
            .flatten()
            .and_then(|d| d["parent"].as_str().map(str::to_string));
        match parent {
            Some(p) if p == self.parent_id && !self.sessions.is_deleted(id) => Ok(()),
            _ => Err(format!("{id} is not a child agent of this session")),
        }
    }
}

/// The parent of every child agent on this server whose turn runs or waits
/// on a decision, one entry per child: what the caps count.
fn live_children(sessions: &Sessions, home: &Path) -> Vec<String> {
    sessions
        .list_ids()
        .into_iter()
        .filter(|id| sessions.is_running(id) || sessions.parked(id).is_some())
        .filter_map(|id| {
            log::read_session(&home.join("runs").join(&id))
                .ok()
                .flatten()
        })
        .filter(|d| d["kind"] == "agent")
        .filter_map(|d| d["parent"].as_str().map(str::to_string))
        .collect()
}

/// Whether `dir`'s last turn ended `aborted`.
fn ended_aborted(dir: &Path) -> bool {
    log::read(dir).ok().is_some_and(|items| {
        items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .is_some_and(|i| i["data"]["stop"]["reason"] == "aborted")
    })
}

/// Every session under `id` at any depth, the deepest first:
/// each session's `parent` chain walked with `lineage::walk` (`chain_of`),
/// as the spawn gate walks it, and kept when `id` is on it. A chain that
/// loops, runs too deep or cannot be read is no descendant.
fn descendants(sessions: &Sessions, home: &Path, id: &str) -> Vec<String> {
    let mut found: Vec<(usize, String)> = sessions
        .list_ids()
        .into_iter()
        .filter(|other| other != id)
        .filter_map(|other| match chain_of(home, &other, 3) {
            Chain::Root { ancestors } => ancestors
                .iter()
                .position(|a| a == id)
                .map(|depth| (depth, other)),
            _ => None,
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, other)| other).collect()
}

/// Stops `id` and every child agent under it (`POST /sessions/{id}/abort`,
/// `agent_stop`), the deepest first and `id` last, and answers the ids in
/// that order. Each one stops as a lone abort stops it: the turn after its
/// current step, a call parked on its approval cancelled.
/// A stop the server makes itself (a
/// hook's `continue: false` on a bridged call, a resumed bridge decision
/// that failed) ends the session's monitors as the person's Stop does.
fn stop_with_monitors(sessions: &Sessions, id: &str) {
    sessions.request_stop(id);
    omnix::tools::monitor::forget(id);
}

pub(crate) fn abort_tree(sessions: &Sessions, home: &Path, id: &str) -> Vec<String> {
    // The walk and every flag land under the spawn gate: a spawn either
    // made its child before the walk, which then finds it, or sees its own
    // or an ancestor's flag and refuses (`AppSpawner::check_stopped`).
    let (stopped, parks) = {
        let _gate = SPAWN_GATE.lock().unwrap_or_else(|p| p.into_inner());
        let mut stopped = descendants(sessions, home, id);
        stopped.push(id.to_string());
        let parks: Vec<_> = stopped
            .iter()
            .map(|s| {
                let parked = sessions.take_parked(s, None);
                sessions.request_stop(s);
                parked
            })
            .collect();
        (stopped, parks)
    };
    for (s, parked) in stopped.iter().zip(parks) {
        // The Stop kills the session's monitors here,
        // never through a flag the next turn resets.
        omnix::tools::monitor::forget(s);
        let dir = home.join("runs").join(s);
        // Stop while a call waits on its approval cancels it. A
        // bridge's waiter is answered once its call is marked closed
        // (`close_bridge_park`), so the CLI's reply and its kill close it
        // alike; the own loop's turn already ended at the park, so the call
        // and the turn are closed here, and its waiting hand backs land.
        let own_park = parked.as_ref().is_some_and(|p| !p.bridge);
        close_park(sessions, &dir, s, parked);
        if own_park {
            close_handbacks(&dir);
        }
    }
    stopped
}

/// Closes the park an abort took: a bridge's waiter is answered once its
/// call is marked closed, an own-loop park's call and turn are closed.
pub(crate) fn close_park(
    sessions: &Sessions,
    dir: &Path,
    id: &str,
    parked: Option<crate::session::Parked>,
) {
    let Some(parked) = parked else { return };
    let waiter = sessions
        .bridge_waiters()
        .lock()
        .unwrap()
        .remove(&parked.tool_call_id);
    match waiter {
        Some(tx) => {
            close_bridge_park(dir, sessions, id, &parked.tool_call_id);
            let _ = tx.send(json!({"content": "aborted", "is_error": true, "allow": false, "reason": "aborted"}));
        }
        None => cancel_parked(dir, sessions, id, &parked.tool_call_id),
    }
}

/// A background child's `agent_done` pair waiting for its parent's next
/// step boundary.
struct Handback {
    sessions: Sessions,
    parent: String,
    call: Value,
    result: Value,
}

impl Handback {
    fn land(self, dir: &Path) {
        record(dir, &self.sessions, &self.parent, "tool.call", self.call);
        record(
            dir,
            &self.sessions,
            &self.parent,
            "tool.result",
            self.result,
        );
    }
}

/// A parent's hand backs: `open` while its turn runs or is parked, when a
/// hand back waits in `queue` for the next step boundary.
#[derive(Default)]
struct Handbacks {
    open: bool,
    queue: Vec<Handback>,
}

/// Every parent's hand backs, keyed by its log's folder (a session id alone
/// can repeat across homes, as tests' do). Each write happens under this
/// lock, so a hand back and a turn's open or close never interleave.
static HANDBACKS: LazyLock<Mutex<HashMap<PathBuf, Handbacks>>> = LazyLock::new(Default::default);

fn handbacks() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Handbacks>> {
    HANDBACKS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Hands background child `child`'s end back to `parent` as an
/// `agent_done` call and result (`docs/omnix.md` 4.16): at
/// once when the parent's turn is not open, so its next turn reads it
/// ahead of that turn's `user` item; else at the parent's next step
/// boundary (`land_handbacks`) or its turn's end (`close_handbacks`),
/// never in the middle of a model call. The result says whether a Stop
/// ended the child.
fn hand_back(sessions: &Sessions, home: &Path, parent: &str, child: &str) {
    let handback = handback_of(sessions, home, parent, child);
    let dir = home.join("runs").join(parent);
    let mut all = handbacks();
    match all.get_mut(&dir) {
        Some(waiting) if waiting.open => waiting.queue.push(handback),
        _ => handback.land(&dir),
    }
}

/// After a restart (`serve.rs`'s boot), queues again the hand back of
/// every background child that ended while its parent's turn waited on a
/// decision and that its parent's log never took (`unreported_children`),
/// in the order the children's logs were last written. The queue lands
/// where a live one would: at that turn's next boundary or end, or ahead
/// of the parent's next `user` item. A child whose turn never ended (the
/// stop killed it mid run) has nothing to hand back.
pub(crate) fn requeue_handbacks(sessions: &Sessions, home: &Path) {
    for parent in sessions.list_ids() {
        let dir = home.join("runs").join(&parent);
        let Ok(items) = log::read(&dir) else { continue };
        if !crate::session::session_awaiting(&items) {
            continue;
        }
        let mut ended: Vec<(std::time::SystemTime, String)> =
            crate::session::unreported_children(&items)
                .into_iter()
                .filter_map(|child| {
                    let child_dir = home.join("runs").join(&child);
                    let child_items = log::read(&child_dir).ok()?;
                    let done = child_items.iter().any(|i| i["item"] == "turn.done")
                        && open_turn(&child_items).is_none();
                    let written = std::fs::metadata(child_dir.join(log::FILE_NAME))
                        .and_then(|m| m.modified())
                        .ok()?;
                    done.then_some((written, child))
                })
                .collect();
        if ended.is_empty() {
            continue;
        }
        ended.sort();
        let mut all = handbacks();
        let waiting = all.entry(dir).or_default();
        waiting.open = true;
        for (_, child) in ended {
            waiting
                .queue
                .push(handback_of(sessions, home, &parent, &child));
        }
    }
}

/// `child`'s `agent_done` call and result for `parent`, its text and
/// `aborted` read from its log now.
fn handback_of(sessions: &Sessions, home: &Path, parent: &str, child: &str) -> Handback {
    let child_dir = home.join("runs").join(child);
    let call_id = crate::ids::new_run_id();
    let mut content = json!({
        "child_id": child,
        "text": final_assistant_text(&child_dir),
        "aborted": ended_aborted(&child_dir),
    });
    // A worktree child's branch and files, a
    // checked answer's `output`, or the schema's error.
    let (extra, error) = child_result(&child_dir);
    for (k, v) in extra {
        content[k] = v;
    }
    if let Some(error) = &error {
        content["error"] = json!(error);
    }
    Handback {
        sessions: sessions.clone(),
        parent: parent.to_string(),
        call: json!({"id": call_id, "name": "agent_done", "input": {"child_id": child}}),
        result: json!({
            "id": call_id,
            "name": "agent_done",
            "is_error": error.is_some(),
            "content": content,
        }),
    }
}

/// A turn of `dir`'s session starts: anything still waiting lands first,
/// ahead of its `user` item, and later hand backs wait for a boundary.
fn open_handbacks(dir: &Path) {
    let mut all = handbacks();
    let waiting = all.entry(dir.to_path_buf()).or_default();
    for h in std::mem::take(&mut waiting.queue) {
        h.land(dir);
    }
    waiting.open = true;
}

/// A step boundary of `dir`'s turn: every waiting hand back lands, in the
/// order its child ended.
fn land_handbacks(dir: &Path) {
    let mut all = handbacks();
    if let Some(waiting) = all.get_mut(dir) {
        for h in std::mem::take(&mut waiting.queue) {
            h.land(dir);
        }
    }
}

/// `dir`'s turn ended: what still waits lands after its `turn.done`, and
/// later hand backs land at once.
fn close_handbacks(dir: &Path) {
    let mut all = handbacks();
    if let Some(waiting) = all.remove(dir) {
        for h in waiting.queue {
            h.land(dir);
        }
    }
}

/// `cwd` and whether `run_command` is offered, from the `session` item
/// `POST /sessions` writes (`serve.rs`); a session created before that item
/// existed, or with neither field set, gets the server's own cwd and no
/// `run_command`.
pub(crate) fn session_settings(items: &[Value], server_cwd: &Path) -> (PathBuf, bool) {
    let data = items
        .iter()
        .find(|i| i["item"] == "session")
        .map(|i| &i["data"]);
    let cwd = data
        .and_then(|d| d["cwd"].as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| server_cwd.to_path_buf());
    let allow_command = tools_override(items)
        .or(data)
        .and_then(|d| d["tools"].as_array())
        .map(|tools| tools.iter().any(|t| t.as_str() == Some("run_command")))
        .unwrap_or(false);
    (cwd, allow_command)
}

/// The opt-in tools and cap a turn runs with (`Host::set_session_tools`):
/// while a turn is open, the record on its own `user` item (`session_tools`,
/// written at its start), so every reader of that turn, a resumed decision,
/// a bridge call or a spawn, sees what its start saw and a change logged
/// meanwhile waits for the next turn; else the latest `session.tools`
/// item. A log from before the record reads the latest one before the
/// turn's `user` item.
fn tools_override(items: &[Value]) -> Option<&Value> {
    let latest = |items: &[Value]| -> Option<usize> {
        items.iter().rposition(|i| i["item"] == "session.tools")
    };
    match open_turn(items) {
        Some(u) if items[u]["data"]["session_tools"].is_object() => {
            Some(&items[u]["data"]["session_tools"])
        }
        Some(u) => latest(&items[..u]).map(|i| &items[i]["data"]),
        None => latest(items).map(|i| &items[i]["data"]),
    }
}

/// The `user` item of the turn still open, the last one that opens a turn
/// (any but a steer taken mid turn) when no `turn.done` follows it. An
/// earlier one a crash left without a `turn.done` is not the open turn.
pub(crate) fn open_turn(items: &[Value]) -> Option<usize> {
    let mut boundary = true;
    let mut opener = None;
    for (i, item) in items.iter().enumerate() {
        match item["item"].as_str() {
            Some("turn.done" | "fork") => boundary = true,
            Some("user") => {
                if boundary || item["data"]["steer"] != true {
                    opener = Some(i);
                }
                boundary = false;
            }
            _ => {}
        }
    }
    opener.filter(|u| !items[*u..].iter().any(|i| i["item"] == "turn.done"))
}

/// What a starting turn reads its tools and agent from: no earlier turn
/// runs while one starts, so a turn a crash left open is closed here, in
/// this turn's own view, never in the log.
fn close_crashed_turn(prior: &mut Vec<Value>) {
    if open_turn(prior).is_some() {
        prior.push(json!({"item": "turn.done", "data": {}}));
    }
}

/// How many times the session's log compacted, which moves
/// `Sessions::instructions` to read the files again.
fn compactions(items: &[Value]) -> usize {
    items.iter().filter(|i| i["item"] == "compaction").count()
}

/// The last `approval.needed` item for `tool_call_id`, so a decision can
/// look up what was actually proposed: `run.rs` writes the name, input and
/// its own `approval_id` once, when the call parks, and this is the only
/// place that data lives. The `approval_id` matters beyond logging for
/// exactly one tool: `BrainTools::remember` proposes under an id of
/// its own (`remember-N`), and a fresh `BrainTools` built for this decision
/// (a new HTTP request, `docs/omnix.md` 4.15) never saw that proposal, so an
/// allow on `remember` cannot go through `BrainTools::commit(id)` the way a
/// long-lived terminal session could: see `resume_turn`'s `"remember"`
/// case, which uses `BrainTools::commit_now` instead.
fn find_parked_call(items: &[Value], tool_call_id: &str) -> Option<(String, String, Value)> {
    items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .map(|i| {
            (
                i["data"]["approval_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                i["data"]["name"].as_str().unwrap_or_default().to_string(),
                i["data"]["input"].clone(),
            )
        })
}

/// Whether the call's park was raised by the loop's own guards (a repeated
/// call, a credential upload, an invisible character): its
/// `approval.needed` carries a `reason`, and its approval is never
/// remembered, so the next such call asks again.
fn guarded_park(items: &[Value], tool_call_id: &str) -> bool {
    items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .is_some_and(|i| i["data"]["reason"].is_string())
}

/// Whether the call parked on a mod's `decider: "person"` ask:
/// its approval is never remembered, so no later call passes unasked.
fn person_park(items: &[Value], tool_call_id: &str) -> bool {
    items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .is_some_and(|i| i["data"]["decider"] == "person")
}

/// A `decision` item's data: `origin` only for a `browser_navigate`, and
/// `note` only when the person wrote one, so a replay draws the
/// same line the live answer did.
fn decision_item(
    tool_call_id: &str,
    name: &str,
    allow: bool,
    remember: bool,
    origin: Option<&str>,
    note: Option<&str>,
) -> Value {
    let mut data = json!({
        "tool_call_id": tool_call_id,
        "name": name,
        "allow": allow,
        "remember": remember,
        "origin": origin,
    });
    if let Some(note) = note {
        data["note"] = json!(note);
    }
    data
}

/// A denied call's result, the model's only word of the denial: the note
/// follows it, as Claude Code hands a rejection's comment to the
/// model, never as a second user message.
fn denied_content(approval_id: &str, note: Option<&str>) -> String {
    let denied = format!("denied by the operator (approval {approval_id})");
    match note {
        Some(note) => format!("{denied}. The user said what to do instead: {note}"),
        None => denied,
    }
}

/// Closes a call a Stop cancelled while it waited on its approval: its
/// `aborted` error result, as any call a Stop cuts off, then the turn's
/// `aborted` end. No `decision` item: nobody answered it. The turn already
/// ended at the park, so the session only needs its row redrawn.
pub fn cancel_parked(dir: &Path, sessions: &Sessions, id: &str, tool_call_id: &str) {
    // A `trust` proposal holds back a turn that never started: it closes
    // with `trust.decided` and the turn's end, no call to close.
    if let Some(asked) = log::read(dir)
        .ok()
        .and_then(|items| trust_park(&items, tool_call_id))
    {
        drop_pending_attachments(&asked);
        let input = &asked["input"];
        record(
            dir,
            sessions,
            id,
            "trust.decided",
            json!({"root": input["root"], "hooks_hash": input["hooks_hash"], "trusted": false}),
        );
        record(
            dir,
            sessions,
            id,
            "turn.done",
            json!({"stop": {"type": "other", "reason": "aborted"}, "ts": crate::ids::now_string()}),
        );
        sessions.notify(id);
        return;
    }
    // The usage guard's proposal has no call to close either.
    if log::read(dir)
        .ok()
        .is_some_and(|items| guard_park(&items, tool_call_id))
    {
        record(
            dir,
            sessions,
            id,
            "turn.done",
            json!({"stop": {"type": "other", "reason": "aborted"}, "ts": crate::ids::now_string()}),
        );
        sessions.notify(id);
        return;
    }
    let name = log::read(dir)
        .ok()
        .and_then(|items| find_parked_call(&items, tool_call_id))
        .map(|(_, name, _)| name)
        .unwrap_or_default();
    record(
        dir,
        sessions,
        id,
        "tool.result",
        json!({
            "id": tool_call_id,
            "name": name,
            "is_error": true,
            "content": "aborted",
            "closed": "aborted",
        }),
    );
    record(
        dir,
        sessions,
        id,
        "turn.done",
        json!({"stop": {"type": "other", "reason": "aborted"}, "ts": crate::ids::now_string()}),
    );
    sessions.notify(id);
}

/// Closes a bridge park a Stop answered as an `aborted` denial,
/// so its card reads interrupted whichever lands first, the CLI's reply or
/// the kill. A tool park's call is the bridge's own, whose result only the
/// server writes: it is logged closed here, before the answer reaches the
/// CLI. A permission park's call is the CLI's, so its own result, when the
/// CLI writes one before it dies, is marked closed as it is logged
/// (`drive`'s delegated sink).
pub fn close_bridge_park(dir: &Path, sessions: &Sessions, id: &str, tool_call_id: &str) {
    let items = log::read(dir).unwrap_or_default();
    let asked = items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id);
    if asked.is_some_and(|i| i["data"]["bridge_kind"] == "tool") {
        record(
            dir,
            sessions,
            id,
            "tool.result",
            json!({
                "id": tool_call_id,
                "name": asked.map_or(Value::Null, |i| i["data"]["name"].clone()),
                "is_error": true,
                "content": "aborted",
                "closed": "aborted",
            }),
        );
    } else {
        sessions.stop_answered(id, tool_call_id);
    }
}

/// A bridge park the bridge's 10 minute wait gave up on: a `tool` park's
/// call, the bridge's own, is closed `timed_out` with an error result, so
/// its approval card settles; a `permission` park's call is the CLI's,
/// settled by the CLI's own result once it reads the denial.
pub fn close_timed_out_park(dir: &Path, sessions: &Sessions, id: &str, tool_call_id: &str) {
    let items = log::read(dir).unwrap_or_default();
    let asked = items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .filter(|i| i["data"]["bridge_kind"] == "tool");
    if let Some(asked) = asked {
        record(
            dir,
            sessions,
            id,
            "tool.result",
            json!({
                "id": tool_call_id,
                "name": asked["data"]["name"].clone(),
                "is_error": true,
                "content": "timed out waiting for a decision",
                "closed": "timed_out",
            }),
        );
    }
}

/// Wraps a boxed tool source with the terminal's stand in permission model
/// (`docs/omnix.md` 4.11): a reader always runs; anything else parks the
/// first time it is called in a session, unless a prior decision already
/// remembered that tool name. Boxed rather than a concrete `LocalTools`
/// (which it wrapped alone before) so `assemble_tools` can fold
/// `SpawnTools` in beside it: `spawn_agent` gates the same way `apply_patch`
/// and `run_command` already do, since a spawn call carries no instance
/// state a decision needs to see again, unlike `BrainTools::remember` or
/// `BrowserTools`, which gate themselves.
struct Asking {
    inner: Box<dyn ToolHandler>,
    remembered: HashSet<String>,
    /// True when a `Governed` wrapper sits directly above this
    /// `Asking` (`with_session_handler`'s conventions-or-mode branch).
    /// `Governed::call` already ran `Rules::decide` before ever reaching
    /// here and only calls through on `Decision::Allow`; without this flag,
    /// `Asking`'s own reader-or-remembered gate re-asked about EVERY tool
    /// `Rules::decide` had just allowed (an explicit `allow` rule, or a
    /// mode that auto-allows something Asking's own hardcoded rule does
    /// not know about, such as `acceptEdits` auto-allowing a file edit or
    /// `bypassPermissions` allowing everything), a second, contradicting
    /// gate underneath the first, so nothing but a reader or a tool from a
    /// past `remember: true` decision ever actually got through Governed's
    /// own Allow on a call's first attempt. `false` everywhere else
    /// (the bare no-conventions branch, and `resume_turn`/
    /// `resume_bridge_decision`'s own direct `assemble_tools` dispatch,
    /// which deliberately never wraps `Governed` and needs `remembered`'s
    /// real gate to let only the one just-approved call through).
    bypass: bool,
    /// True only on the stack a decided call runs on, whose
    /// one call is the escalation the user just allowed. Anywhere else an
    /// escalating call parks, whatever was remembered (`docs/omnix.md` 4.10's
    /// Sandbox: an escalation's approval is never remembered).
    escalation_approved: bool,
}

impl ToolHandler for Asking {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if omnix::tools::sandbox::escalates(name, args) && !self.escalation_approved {
            return ToolOutcome::Proposed(crate::ids::new_run_id());
        }
        let reader = (READERS.contains(&name)
            && !omnix::conventions::permissions::searches_every_project(name, args))
            || omnix::tools::monitor::is_stop(name, args);
        if self.bypass || reader || self.remembered.contains(name) {
            self.inner.call(name, args)
        } else {
            ToolOutcome::Proposed(crate::ids::new_run_id())
        }
    }
}

/// The identity element for `Combined` when a session has no brain workspace
/// or no skills: `Combined` always takes two handlers, so this stands in for
/// "nothing on this side" rather than branching the whole assembly's type
/// over every combination of the two.
struct Empty;

impl ToolHandler for Empty {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn call(&self, name: &str, _args: &Value) -> ToolOutcome {
        ToolOutcome::Denied(format!("unknown tool `{name}`"))
    }
}

/// The user's real home, where `~/.claude/CLAUDE.md`, `settings.json` and
/// `skills/` live, distinct from `TurnContext::home` (`~/.omnix`, or
/// `$OMNIX_HOME`), which is this app's own data directory. A caller with no
/// home directory at all (never true for a real user, only conceivable in a
/// stripped down container) gets an empty conventions layer rather than a
/// hard failure: nothing under `.claude/` or `CLAUDE.md` will resolve from
/// "" either, which is the same as finding none of it.
pub(crate) fn user_home() -> PathBuf {
    // `OMNIX_USER_HOME` lets a test point the conventions layer at an empty
    // directory instead of the developer's own `~/.claude`, whose hooks and
    // rules would otherwise run inside the test.
    std::env::var_os("OMNIX_USER_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default())
}

/// The notes connector over `<workspace>/_second_brain/` (`config.rs`'s
/// `[brain]`), its scripts run by `[brain] python` from
/// `<omnix_home>/config.toml`.
fn brain_tools(omnix_home: &Path, workspace: &Path) -> BrainTools {
    let python = Config::load(omnix_home)
        .map(|c| c.brain.python().to_string())
        .unwrap_or_else(|_| BrainConfig::DEFAULT_PYTHON.to_string());
    BrainTools::new(python, workspace.join("_second_brain"), workspace)
}

/// `[computer]` from `<omnix_home>/config.toml` (`docs/omnix.md` 4.16):
/// `None` when the section is missing, `enabled = false`, or the
/// build is not Windows, so a session's handler leaves the tool out
/// entirely rather than offering it and denying every call. `omnix_home` is
/// this app's own data directory (`~/.omnix`, `TurnContext::home`), not the
/// `~/.claude`-shaped `home` the rest of this function reads conventions
/// from, so callers must capture it before that variable gets reassigned to
/// `user_home()` (`run_turn`, `resume_turn`).
fn computer_tools(omnix_home: &Path, session_id: &str) -> Option<ComputerTools> {
    let cfg = Config::load(omnix_home).ok()?.computer;
    if !cfg.enabled {
        return None;
    }
    let apps = cfg
        .apps
        .into_iter()
        .filter_map(|(title, tier)| Tier::parse(&tier).map(|t| (title, t)));
    let backend = new_computer_backend()?;
    Some(ComputerTools::new(
        backend,
        apps,
        session_id.to_string(),
        omnix_home.join("computer.lock"),
    ))
}

/// The one platform backend this build ships (`docs/omnix.md` 4.16: the
/// backend is Windows only); `None` on every other target, so
/// `computer_tools` falls back to offering nothing rather than a backend
/// that cannot capture or click anything.
#[cfg(windows)]
fn new_computer_backend() -> Option<Box<dyn omnix::tools::computer::ComputerBackend>> {
    omnix::tools::computer::windows_backend::WindowsBackend::new()
        .ok()
        .map(|b| Box::new(b) as Box<dyn omnix::tools::computer::ComputerBackend>)
}

#[cfg(not(windows))]
fn new_computer_backend() -> Option<Box<dyn omnix::tools::computer::ComputerBackend>> {
    None
}

/// Whether `.claude/settings.json` or `.claude/settings.local.json` exists
/// anywhere `conventions::settings::load` would read one from: the same
/// three paths that function merges, checked here only to decide whether
/// there is a rule or hook worth a `Governed` wrapper at all (`docs/omnix.md`
/// 4.15). Skills are checked separately by the caller, since finding one is
/// enough on its own even with no settings file anywhere.
/// The managed file (`settings::managed_path`) counts too, so a managed
/// deny binds a session with no other settings file.
fn has_settings_files(cwd: &Path, home: &Path) -> bool {
    settings_files_exist(cwd, home, &settings::managed_path())
}

/// The managed drop-ins (`managed-settings.d/*.json`) count as well, so a
/// deployment of drop-ins alone governs too, and so does the `--settings`
/// file: every file the loader reads. The `--settings` file
/// counts whether or not it still exists: a session
/// governed by it stays governed, and its absence is the loader's refusal.
fn settings_files_exist(cwd: &Path, home: &Path, managed: &Path) -> bool {
    settings::files(cwd, home, managed)
        .into_iter()
        .any(|(p, scope)| scope == "flag" || p.is_file())
}

/// `has_settings_files` plus a skills check, the same "settings or skills"
/// test `assemble_tools` runs internally to compute its own returned
/// `has_conventions`, needed a second time, standalone, by
/// `with_session_handler`: it must know whether it will wrap
/// `Governed` around the stack BEFORE calling `assemble_tools`, so it can
/// pass that same yes/no through as `bypass_asking` (`Asking`'s own doc
/// comment). Runs `skills::discover` a second time (`assemble_tools` still
/// needs the actual list, not just whether it is empty, to build
/// `SkillTools`) rather than restructure the call order to share one
/// discovery: a duplicate directory walk once per turn setup, not a hot
/// loop.
fn cwd_has_conventions(cwd: &Path, home: &Path) -> bool {
    has_settings_files(cwd, home) || !skills::discover(cwd, home).is_empty()
}

/// Every tool a session can reach, before `Governed`: `LocalTools` and
/// `SpawnTools` behind `Asking`, `BrainTools`, `SkillTools`, `ComputerTools`
/// and `BrowserTools` folded in when the session has them (`docs/omnix.md`
/// 4.15, 4.16, ADR-47). Returns the assembled handler alongside whether this
/// `cwd` carries any conventions at all, since only `with_session_handler`
/// (a fresh turn) needs that to decide whether `Governed` is worth wrapping
/// around it; `resume_turn`'s direct dispatch calls this and stops here,
/// deliberately never reaching `Governed` (see its own doc comment).
/// `extra_allow_origin` widens `BrowserTools`' allowlist for this call alone,
/// beyond `remembered_origins` and `[browser] allow_origins`: the origin a
/// decision being resumed right now just allowed, whether or not it asked to
/// remember it (`resume_turn`).
///
/// `bypass_asking`, true only from `with_session_handler`'s own
/// conventions-or-mode branch (`Asking`'s own doc comment explains why): a
/// caller that wraps `Governed` around this stack passes `true` since
/// `Governed`'s `Rules::decide` is the real gate and `Asking`'s cruder
/// reader-or-remembered one underneath it must never re-ask about a call
/// `Rules::decide` already allowed. Every other caller (the bare
/// no-conventions branch, `resume_turn`, `resume_bridge_decision`) passes
/// `false`, keeping `Asking`'s own gate exactly as it always was.
///
/// `types` is the turn's `offered_agents` cut to its agent
/// (`agents::spawnable`), read once and handed to `Narrowed` too, so both
/// check a spawn against the same list, a hook's `updatedInput` included.
/// Every path that runs a call wraps its stack in `Narrowed` outermost (the
/// loop, a resumed decision, the bridge), so a refused call never reaches a
/// hook or parks an approval card first.
#[allow(clippy::too_many_arguments)]
fn assemble_tools(
    cwd: &Path,
    home: &Path,
    id: &str,
    allow_command: bool,
    brain_workspace: Option<&Path>,
    remembered: HashSet<String>,
    remembered_origins: HashSet<String>,
    omnix_home: &Path,
    spawner: AppSpawner,
    extra_allow_origin: Option<&str>,
    bypass_asking: bool,
    types: Vec<Agent>,
    escalation_approved: bool,
) -> (Combined, bool) {
    // `run_command` reads the session's Stop flag while
    // it runs and logs its `tool.delta` items and env notice to the session.
    let command = {
        let (sessions, key, dir) = (
            spawner.sessions.clone(),
            id.to_string(),
            omnix_home.join("runs").join(id),
        );
        omnix::tools::run_command::Context {
            stop: Some(spawner.sessions.stop_flag(id)),
            on_item: Some(Arc::new(move |kind: &str, data| {
                record(&dir, &sessions, &key, kind, data)
            })),
            session: Some(id.to_string()),
            // The session's policy, read again at every call.
            sandbox: Some(sandbox_source(&spawner.sessions, id, cwd)),
            // What the session's SessionStart hooks wrote to
            // `CLAUDE_ENV_FILE`, the top level session's, as its hooks
            // were given (`session_runner`). A worktree child shares it:
            // what its CwdChanged hooks write reaches its parent and
            // siblings too, one environment per session tree.
            env_file: Some(omnix::conventions::hooks::env_file(
                &omnix_home
                    .join("runs")
                    .join(hook_identity(omnix_home, id).0),
            )),
            // The mode a monitor started now wakes under.
            turn_mode: spawner.sessions.turn_pin(id).mode,
        }
    };
    // The session's MCP tools, under the same gate.
    let mcp = crate::mcp_routes::session_tools(&spawner.sessions, id, omnix_home);
    // An agent type a mod's `agent.offer` hook hides is neither
    // listed nor spawned.
    #[cfg(feature = "mods")]
    let types: Vec<Agent> = match mods_link(omnix_home, cwd, id) {
        Some(link) => types
            .into_iter()
            .filter(|a| link.host.offers_agent(&link.scope, &a.name, &a.description))
            .collect(),
        None => types,
    };
    // `session_search`, an op of the brain connector beside `recall`, offered
    // on every own loop turn behind the same gate as the tools above: a reader
    // of its own folder, one that asks for every project's
    // (`permissions::searches_every_project`); a child's is its own tree's, and
    // asks nothing (`OnCompact`).
    let search = crate::search::SearchTools {
        sessions: spawner.sessions.clone(),
        runs: omnix_home.join("runs"),
        id: id.to_string(),
    };
    let local_and_spawn = Combined::new(
        LocalTools {
            root: cwd.to_path_buf(),
            allow_command,
            command,
        },
        SpawnTools::new(spawner, types),
    );
    let local_and_spawn = Combined::new(local_and_spawn, mcp);
    let local_and_spawn = Combined::new(local_and_spawn, search);
    // The tools mods registered (`mcp__<mod>__<name>`), behind
    // the same gate.
    #[cfg(feature = "mods")]
    let local_and_spawn = Combined::new(
        local_and_spawn,
        omnix::mods::tools::ModTools(mods_link(omnix_home, cwd, id)),
    );
    // Plugin tools (`plugins.rs`) sit behind the same gate as the tools
    // above: a first use asks unless a rule, a mode or a decision allows it.
    let local_and_spawn = Combined::new(local_and_spawn, crate::plugins::session_tools(id, cwd));
    let asking = Asking {
        inner: Box::new(local_and_spawn),
        remembered,
        bypass: bypass_asking,
        escalation_approved,
    };
    let found_skills = skills::discover(cwd, home);
    let has_skills = !found_skills.is_empty();
    let has_conventions = has_settings_files(cwd, home) || has_skills;

    let with_brain = match brain_workspace {
        Some(ws) => Combined::new(asking, brain_tools(omnix_home, ws)),
        None => Combined::new(asking, Empty),
    };
    let with_skills = if has_skills {
        Combined::new(
            with_brain,
            SkillTools {
                skills: found_skills,
            },
        )
    } else {
        Combined::new(with_brain, Empty)
    };
    let with_computer = match computer_tools(omnix_home, id) {
        Some(ct) => Combined::new(with_skills, ct),
        None => Combined::new(with_skills, Empty),
    };

    // The browser tool set (`docs/omnix.md` 4.16, ADR-47), addressed to this
    // process's one shared sidecar (`browser_sidecar::shared`); config lives
    // under `omnix_home` (this app's own `~/.omnix`, distinct from `home`
    // above, the user's `~/.claude`), the same config file `with_computer`
    // above already reads for `[computer]`.
    let browser_cfg = crate::config::Config::load(omnix_home)
        .ok()
        .map(|c| c.browser);
    let with_browser = match browser_cfg.filter(|b| b.enabled) {
        Some(b) => {
            let backend = crate::browser_sidecar::shared(omnix_home, &b.node, true, b.idle_minutes);
            let mut origins = b.allow_origins;
            origins.extend(remembered_origins);
            if let Some(o) = extra_allow_origin {
                origins.push(o.to_string());
            }
            Combined::new(with_computer, BrowserTools::new_arc(backend, origins, true))
        }
        None => Combined::new(with_computer, Empty),
    };

    (with_browser, has_conventions)
}

/// Reads `id`'s sandbox policy in `cwd` at each call.
pub(crate) fn sandbox_source(
    sessions: &Sessions,
    id: &str,
    cwd: &Path,
) -> omnix::tools::run_command::PolicySource {
    let (sessions, id, cwd) = (sessions.clone(), id.to_string(), cwd.to_path_buf());
    Arc::new(move || sessions.sandbox_policy(&id, &cwd))
}

/// The agent types `spawn_agent` lists and takes from `cwd`, less any a
/// deny rule names (`Agent(scout)`, or `Agent(general-purpose)`, which also
/// refuses an untyped spawn), as Claude Code leaves them out of its list:
/// the loop's own tool and the MCP bridge's (`mcp.rs`) alike. Under
/// `bypassPermissions` only a rule denies, never the mode's fallback (plan
/// mode hides `spawn_agent` itself, through `Governed`).
pub(crate) fn offered_agents(cwd: &Path, home: &Path) -> Vec<Agent> {
    let rules =
        Rules::from_settings(&settings::load(cwd, home).permissions).with_mode("bypassPermissions");
    let mut types = agents::discover(cwd, home);
    types.retain(|a| {
        !matches!(
            rules.decide("spawn_agent", &json!({"subagent_type": a.name}), cwd),
            Decision::Deny(_)
        )
    });
    types
}

/// Threads a session's own resolved cwd and permission mode into the shared
/// `claude_code` provider, if one is configured, before this turn runs
/// (`docs/omnix.md` 4.3, ADR-46): `registry::build` constructs the provider
/// map once at server start and every session shares it, but the unmodified
/// `claude` binary must act in each session's own directory under that
/// session's own mode, the same mode `GET /sessions`' row already resolves
/// (`session.rs`'s `row`, `Rules::from_settings(&settings.permissions).mode()`).
/// A no-op when no `claude_code` provider is configured (`omnix setup
/// claude_code` never run) or when `settings::load` finds nothing to
/// resolve a mode from: `Rules::from_settings`'s own default already reads
/// as `"default"` (`PermissionMode::Default`) in that case, so this still
/// runs, it just configures the provider with the ordinary fallback rather
/// than skipping the call.
/// `mode_override` is this turn's own `POST /sessions/{id}/turns` `mode`
/// field, already validated by `serve.rs` against the known mode strings:
/// `Some` wins over the settings-resolved default for this turn alone, the
/// same way `TurnContext::model` wins over the router's own pick.
/// `items` is the session's log and `main` its agent file as the turn
/// loaded it, for its agent (`session_agent`) and whether it may spawn
/// (`tool_agent`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn configure_claude_code(
    providers: &BTreeMap<String, Box<dyn Provider>>,
    session_id: &str,
    cwd: &Path,
    home: &Path,
    mode_override: Option<&str>,
    loaded: &instructions::Instructions,
    items: &[Value],
    main: &MainAgent,
) {
    use omnix::providers::claude_code::{ClaudeCodeProvider, parse_omnix_mode};
    let Some(provider) = providers.get("claude_code") else {
        return;
    };
    let Some(cc) = provider.as_any().downcast_ref::<ClaudeCodeProvider>() else {
        return;
    };
    // The turn's own mode passes the same cap as the own loop's
    // (`Rules::with_mode`), so a refused settings file never reaches the
    // CLI as `--permission-mode bypassPermissions`.
    let permissions = settings::load(cwd, home).permissions;
    let mut rules = Rules::from_settings(&permissions);
    if let Some(mode) = mode_override {
        rules = rules.with_mode(mode);
    }
    // Under a refused settings file the CLI would still apply its own allow
    // rules, so it runs `dontAsk` with every built-in that is not a reader
    // refused (`REFUSED_CLI_TOOLS`) and `--strict-mcp-config` (the
    // `strict_mcp` line below), which loads no MCP server but the Omnix
    // bridge, an agent file's declared servers included; a bridge call
    // parks here. Only reads run.
    let mode = if permissions.refused {
        "dontAsk"
    } else {
        rules.mode()
    };
    let scope = session_scope(items);
    // The CLI reads an agent file itself whenever it can find it, so its
    // hooks, server-object `mcpServers` and `memory` apply as Claude Code
    // applies them; only one it cannot find goes inline. A cap that keeps
    // an MCP tool goes inline too, its scoped `tools` list the CLI's own
    // cut: the CLI lets an allow rule (`permissions.allow`, a "don't ask
    // again" answer, `--allowedTools`) or the file's `permissionMode`
    // through without asking, so Omnix's permission gate is no boundary,
    // and only the CLI's own tool list holds whatever its allow rules say.
    let cut = tool_agent(items, main);
    let (agent, inline) = cli_agent(items, main, cwd, home);
    let cli_reads = agent.is_some() && !inline;
    let is_main = main_thread(items);
    // An agent file's cut, its `tool_scope` included, or a capped child's,
    // reaches the CLI as its own restrictions (`CliCut`): `--tools` for the
    // built-in tools (none for an unreadable file), the MCP servers the cap
    // refuses disallowed, and the strict MCP config when it keeps none.
    // Under any cap the CLI's own Agent and Task are refused, since a CLI
    // subagent takes its tools from the session's pool and not from the
    // cut: a spawn goes through `mcp__omnix__spawn_agent`, which carries
    // the cap.
    let native_spawn = |name: &String| matches!(name.as_str(), "Agent" | "Task");
    let cli_cut = omnix::providers::claude_code::CliCut {
        tools: (is_main || scope.is_some())
            .then(|| cut.as_ref().and_then(Agent::cli_tools))
            .flatten()
            .map(|tools| match scope {
                Some(_) => tools.into_iter().filter(|t| !native_spawn(t)).collect(),
                None => tools,
            }),
        disallowed: match (&scope, &cut) {
            (Some(_), Some(cut)) => ["Agent", "Task"]
                .into_iter()
                .map(String::from)
                .chain(
                    cut.disallowed_tools
                        .iter()
                        .filter(|e| e.starts_with("mcp__"))
                        .cloned(),
                )
                .collect(),
            _ => Vec::new(),
        },
        strict_mcp: permissions.refused
            || scope
                .as_ref()
                .is_some_and(|scope| !agents::keeps_an_mcp_server(scope)),
    };
    let mut cli_cut = cli_cut;
    if permissions.refused {
        cli_cut
            .disallowed
            .extend(REFUSED_CLI_TOOLS.iter().map(|t| t.to_string()));
    }
    cc.configure_session(
        session_id,
        cwd.to_path_buf(),
        parse_omnix_mode(mode),
        loaded.text.clone(),
        loaded.agents_md.clone(),
        agent,
        cli_reads,
        cut.is_none_or(|a| match is_main {
            true => a.allows_main("spawn_agent"),
            false => a.allows("spawn_agent"),
        }),
        cli_cut,
    );
}

/// The `codex` route's share of a turn: the turn's
/// mode, capped as the own loop's is (`Rules::with_mode`, so a refused
/// settings file reads as `default`), and the session's sandbox mode, for
/// `codex.rs`'s `exec_mode_args`, and the session's folder, its `-C`. A
/// no-op with no `codex` provider.
pub(crate) fn configure_codex(
    providers: &BTreeMap<String, Box<dyn Provider>>,
    session_id: &str,
    cwd: &Path,
    home: &Path,
    mode_override: Option<&str>,
    sandbox_mode: &str,
) {
    use omnix::providers::codex::CodexProvider;
    let Some(codex) = providers
        .get("codex")
        .and_then(|p| p.as_any().downcast_ref::<CodexProvider>())
    else {
        return;
    };
    codex.configure_session(
        session_id,
        &capped_mode(cwd, home, mode_override),
        sandbox_mode,
        cwd.to_path_buf(),
    );
}

/// The mode a turn in `cwd` runs under: `mode_override` (a turn's own
/// `mode`, else the settings' `defaultMode`) through the own loop's cap
/// (`Rules::with_mode`), so a refused settings file, or
/// `disableBypassPermissionsMode` and `disableAutoMode`, reads as
/// `default`.
pub(crate) fn capped_mode(cwd: &Path, home: &Path, mode_override: Option<&str>) -> String {
    let mut rules = Rules::from_settings(&settings::load(cwd, home).permissions);
    if let Some(mode) = mode_override {
        rules = rules.with_mode(mode);
    }
    rules.mode().to_string()
}

/// Every `claude` built-in that is not a reader, refused under a refused
/// settings file (`configure_claude_code`): the one list, mirroring the
/// tools table of Claude Code's tools reference
/// (code.claude.com/docs/en/tools-reference), every tool
/// but its readers (`Read`, `Glob`, `Grep`, `LSP`, `ToolSearch`,
/// `AskUserQuestion`, `ListAgents`, the MCP resource readers, `CronList`,
/// `TaskGet`, `TaskList`, `TaskOutput`, `WaitForMcpServers`) and the ones
/// that only end or report (`EndConversation`, `ReportFindings`,
/// `SendFeedback`, `SubagentHandback`), plus the older names a CLI may
/// still answer to (`Task`, `MultiEdit`, `BashOutput`, `KillShell`,
/// `SlashCommand`). MCP tools are not listed: `--strict-mcp-config` under a
/// refused file loads no server but the Omnix bridge, an agent file's own
/// servers included, and a bridge call parks here.
const REFUSED_CLI_TOOLS: &[&str] = &[
    "Agent",
    "Task",
    "Artifact",
    "Bash",
    "BashOutput",
    "KillShell",
    "CronCreate",
    "CronDelete",
    "Edit",
    "MultiEdit",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "Monitor",
    "NotebookEdit",
    "PowerShell",
    "PushNotification",
    "RemoteTrigger",
    "ScheduleWakeup",
    "SendMessage",
    "SendUserFile",
    "ShareOnboardingGuide",
    "Skill",
    "SlashCommand",
    "TaskCreate",
    "TaskStop",
    "TaskUpdate",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
];

/// The prompt an untyped child's inline `general-purpose` definition
/// carries.
const GENERAL_PURPOSE_PROMPT: &str = "You are a general-purpose subagent of this session.";

/// The agent the `claude` CLI runs for a session and whether it goes
/// inline (`--agents`) rather than by `--agent` from the file. A cap that
/// keeps an MCP tool, or one whose cut offers `spawn_agent`, goes inline
/// with the cut itself, at every depth (a capped parent's typed child as
/// its type cut, an untyped one as `general-purpose` cut), its `Agent` and
/// `Task` turned into `mcp__omnix__spawn_agent` (`spawns_through_omnix`),
/// since the CLI's own are refused under any cap and its file-read line
/// never names Omnix's spawn tool. Otherwise the agent goes inline only
/// when the CLI cannot find its file. `configure_claude_code` and the turn
/// start's check on uncarried blocks both decide here.
fn cli_agent(items: &[Value], main: &MainAgent, cwd: &Path, home: &Path) -> (Option<Agent>, bool) {
    let scope = session_scope(items);
    let cut = tool_agent(items, main);
    let spawns = cut.as_ref().is_some_and(|a| match main_thread(items) {
        true => a.allows_main("spawn_agent"),
        false => a.allows("spawn_agent"),
    });
    let forced = scope
        .as_ref()
        .is_some_and(|scope| agents::keeps_an_mcp_server(scope) || spawns);
    let agent = match forced {
        true => cut.map(spawns_through_omnix),
        false => session_agent(items, main).map(|(a, _)| a),
    };
    let inline = agent
        .as_ref()
        .is_some_and(|a| forced || !agents::cli_reads(a, cwd, home));
    (agent, inline)
}

/// A capped agent as the CLI runs it inline: an `Agent` or `Task` entry
/// becomes `mcp__omnix__spawn_agent` and the child ops beside it,
/// `mcp__omnix__agent_wait`, `_send` and `_stop` (the CLI's
/// own Agent is refused under a cap, `configure_claude_code`), each once.
fn spawns_through_omnix(mut agent: Agent) -> Agent {
    // An untyped child's built-in type has no prompt of its own, and a CLI
    // before 2.1.281 refuses an inline agent with an empty one.
    if agent.is_builtin() && agent.prompt.is_empty() {
        agent.prompt = GENERAL_PURPOSE_PROMPT.to_string();
    }
    if let Some(tools) = agent.tools.take() {
        let mut out: Vec<String> = Vec::new();
        for entry in tools {
            let tool = entry.split('(').next().unwrap_or_default().trim();
            let entries = match tool {
                "Agent" | "Task" => omnix::providers::claude_code::BRIDGED_SPAWN_TOOLS
                    .iter()
                    .map(|t| t.to_string())
                    .collect(),
                _ => vec![entry],
            };
            for entry in entries {
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
        agent.tools = Some(out);
    }
    agent
}

/// Hands the `claude_code` provider this turn's steers, which it writes
/// into its CLI's stream-json input while the CLI runs.
fn configure_claude_steers(
    providers: &BTreeMap<String, Box<dyn Provider>>,
    session_id: &str,
    steers: Arc<dyn Steers>,
) {
    use omnix::providers::claude_code::ClaudeCodeProvider;
    if let Some(cc) = providers
        .get("claude_code")
        .and_then(|p| p.as_any().downcast_ref::<ClaudeCodeProvider>())
    {
        cc.configure_steers(session_id, steers);
    }
}

/// A session's steer queue (`Sessions::steer`) as the library reads it.
/// Nothing is handed out while an abort is pending, so the turn ends
/// without them and `finish_turn` drops them: the client takes them back.
struct SessionSteers {
    sessions: Sessions,
    id: String,
    stop: Arc<AtomicBool>,
    /// The session's log folder when `take` is asked only at the loop's
    /// step boundaries, which then also lands the hand backs waiting there
    /// (`land_handbacks`).
    handbacks: Option<PathBuf>,
}

impl Steers for SessionSteers {
    fn take(&self) -> Vec<Steer> {
        if let Some(dir) = &self.handbacks {
            land_handbacks(dir);
        }
        if self.stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Vec::new();
        }
        self.sessions.take_steers(&self.id)
    }

    fn put_back(&self, steers: Vec<Steer>) {
        self.sessions.put_back_steers(&self.id, steers);
    }
}

/// Assembles a session's handler the way `docs/omnix.md` 4.15 describes it:
/// `assemble_tools`'s stack wrapped in `Governed` when the conventions layer
/// finds settings or skills in `cwd`, since only then is there a rule, a
/// hook or a skill worth the wrapper; the same stack bare otherwise, so a
/// reader still always runs and everything else still parks on first use
/// exactly as `Asking` did before (kept "for tools no rule
/// mentions"). `f` receives the assembled handler as a plain `&dyn
/// ToolHandler`, since the two branches are different concrete types and
/// only ever need to be used once, right here, to drive one turn.
///
/// A plain folder with no `.claude/settings.json` and no skills takes the
/// bare, ungoverned branch below, unless a `mode_override` names a mode: an
/// operator picking Plan or Accept edits on such a cwd would otherwise get
/// the ordinary "a reader runs, everything else parks on first use"
/// behaviour, never the mode they chose. An explicit `mode_override` wraps
/// `Governed` around the stack even with no conventions found (empty
/// allow/ask/deny lists and no hooks, `settings::load` still returns a
/// value either way, just an empty one): `Rules::from_settings` plus
/// `with_mode` is exactly the fallback table `default_decision`'s own doc
/// comment gives per mode, with nothing to match against but that
/// fallback, so this is the "no rules, only a mode" case the table covers.
/// `mode_override: None` with no conventions takes the bare branch, so a
/// session that never named a mode runs the ordinary default.
///
/// See `Caller` for what the loop's stack adds over the bridge's.
#[allow(clippy::too_many_arguments)]
fn with_session_handler<R>(
    caller: Caller,
    cwd: &Path,
    home: &Path,
    id: &str,
    allow_command: bool,
    brain_workspace: Option<&Path>,
    remembered: HashSet<String>,
    remembered_origins: HashSet<String>,
    omnix_home: &Path,
    spawner: AppSpawner,
    mode_override: Option<&str>,
    agent: Option<&Agent>,
    main_thread: bool,
    f: impl FnOnce(&dyn ToolHandler) -> R,
) -> R {
    // Computed before `assemble_tools` runs (not read back from
    // its own returned `has_conventions`), since it decides `bypass_asking`,
    // one of `assemble_tools`' own inputs. See `Asking`'s and
    // `assemble_tools`' doc comments for why `Governed` and `Asking`'s gate
    // must never both run live on the same call.
    let governed = cwd_has_conventions(cwd, home) || mode_override.is_some();
    // A mod's `tool.call` or `tool.check` hook reaches a call
    // through `Governed`, conventions or not.
    #[cfg(feature = "mods")]
    let governed = governed
        || mods_link(omnix_home, cwd, id).is_some_and(|l| {
            ["tool.call", "tool.check", "ui.render"]
                .iter()
                .any(|event| l.host.hooks(event, &l.scope))
        });
    let types = agents::spawnable(offered_agents(cwd, home), agent);
    let sessions = spawner.sessions.clone();
    let child = sessions
        .row(id)
        .is_some_and(|row| row["parent"].is_string());
    let judge_parts = (
        spawner.router.clone(),
        spawner.providers.clone(),
        spawner.prices.clone(),
        spawner.capability.clone(),
    );
    let (assembled, _has_conventions) = assemble_tools(
        cwd,
        home,
        id,
        allow_command,
        brain_workspace,
        remembered,
        remembered_origins,
        omnix_home,
        spawner,
        None,
        governed,
        types.clone(),
        false,
    );
    let tools = Checkpointed {
        inner: &assembled,
        run_dir: omnix_home.join("runs").join(id),
        sessions: sessions.clone(),
        id,
    };
    let run = |handler: &dyn ToolHandler| {
        f(&OnCompact {
            inner: handler,
            session_start: matches!(
                caller,
                Caller::Loop {
                    session_start: true,
                    ..
                }
            ),
            omnix_home,
            cwd,
            home,
            id,
            mode: mode_override,
            trigger: "auto",
            post: true,
            child,
        })
    };
    let govern = |tools: &dyn ToolHandler| {
        if governed {
            let loaded = settings::load(cwd, home);
            let mut rules =
                crate::mcp_routes::govern(Rules::from_settings(&loaded.permissions), &sessions, id);
            if let Some(mode) = mode_override {
                rules = rules.with_mode(mode);
            }
            let bridged = match caller {
                Caller::Bridge(name) => Some(name),
                Caller::Loop { .. } => None,
            };
            let hooks = session_runner(omnix_home, cwd, home, id, mode_override, bridged)
                .with_stop_uncapped(bridged.is_none() && goal_turn(omnix_home, id));
            // The own loop's `auto` judges a call that
            // would park; a bridged call keeps its own gate, since the CLI's
            // classifier already passed it.
            let judge = (bridged.is_none() && rules.mode() == auto::MODE)
                .then(|| auto_judge(omnix_home, cwd, home, id, &sessions, &judge_parts));
            let mut governed = Governed::new(tools, rules, hooks, cwd.to_path_buf());
            if let Some(judge) = judge {
                governed = governed.with_auto(judge);
            }
            let gated = Escalations::new(governed, sandbox_source(&sessions, id, cwd));
            run(&Narrowed::new(gated, agent.cloned(), types.clone()).main_thread(main_thread))
        } else {
            let gated = Escalations::new(tools, sandbox_source(&sessions, id, cwd));
            run(&Narrowed::new(gated, agent.cloned(), types.clone()).main_thread(main_thread))
        }
    };
    match caller {
        Caller::Loop { sent, .. } => govern(&Nested::new(&tools, cwd, home, sent)),
        Caller::Bridge(_) => govern(&tools),
    }
}

/// What `auto_judge` takes from the turn's spawner: the router, providers,
/// prices and the session's capability.
type JudgeParts = (
    Arc<Mutex<Router>>,
    Arc<BTreeMap<String, Box<dyn Provider>>>,
    Arc<BTreeMap<String, Price>>,
    String,
);

/// Auto mode's classifier for one turn (`docs/omnix.md`
/// 4.8): `[routes.classify]` or the cheapest other candidate
/// (`auto::candidates`), `[permissions]`'s per turn limits, the session's
/// turn spend, its CLAUDE.md text, and `auto.decision` items written to its
/// log before the call runs, parks or is refused.
fn auto_judge(
    omnix_home: &Path,
    cwd: &Path,
    home: &Path,
    id: &str,
    sessions: &Sessions,
    (router, providers, prices, capability): &JudgeParts,
) -> auto::Judge {
    let cfg = Config::load(omnix_home)
        .map(|c| c.permissions)
        .unwrap_or_default();
    let candidates = auto::candidates(
        &router.lock().unwrap_or_else(|p| p.into_inner()),
        prices,
        capability,
    );
    let limits = auto::Limits {
        budget_usd: cfg.auto_budget_usd_per_turn,
        max_calls: cfg.auto_max_calls_per_turn,
    };
    let dir = omnix_home.join("runs").join(id);
    let (to, sessions_to, id_to) = (dir.clone(), sessions.clone(), id.to_string());
    // A child agent counts against its tree's root turn, so spawning never
    // buys more classifier calls; its own usage stays its own.
    auto::Judge::new(
        providers.clone(),
        candidates,
        prices.clone(),
        limits,
        sessions.auto_spend(&tree_root(omnix_home, id)),
        &instructions::load(cwd, home).text,
    )
    .with_report(sessions.auto_spend(id))
    .with_log(dir)
    .on_decision(move |data| record(&to, &sessions_to, &id_to, "auto.decision", data.clone()))
}

/// `checkpoint::around` every call the stack runs, beneath the
/// permission gate, so only a call really about to run is checkpointed.
/// The two paths that run an approved call directly (`resume_turn`,
/// `resume_bridge_decision`) wrap theirs the same way.
struct Checkpointed<'a> {
    inner: &'a dyn ToolHandler,
    run_dir: PathBuf,
    sessions: Sessions,
    id: &'a str,
}

impl ToolHandler for Checkpointed<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        crate::checkpoint::around(&self.run_dir, &self.sessions, self.id, name, args, || {
            self.inner.call(name, args)
        })
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }

    fn hooks(&self) -> Option<&Runner> {
        self.inner.hooks()
    }
}

/// Who runs a session's tools.
#[derive(Clone, Copy)]
enum Caller<'a> {
    /// Omnix's own loop. The stack sits inside `instructions::Nested`, so a
    /// folder's CLAUDE.md reaches the model on the loop's first read or edit
    /// under it (and an auto memory topic file can be opened); `sent` is
    /// every file the model has been sent (`sent_files`). `session_start`
    /// runs SessionStart again, source `compact`, whenever the loop compacts
    /// (a top level session's, never a child agent's).
    Loop {
        sent: &'a [PathBuf],
        session_start: bool,
    },
    /// The MCP bridge running the named tool for the `claude` CLI, which
    /// loads nested CLAUDE.md files itself and runs its own hooks against
    /// `mcp__omnix__<name>`.
    Bridge(&'a str),
}

/// The hooks a session's calls run. On the bridge (`bridged` the tool's
/// name), the `claude` CLI has already run every PostToolUse hook whose
/// matcher takes the call's own `mcp__omnix__<name>` (the user's `mcp__.*`
/// among them), so those are left out here, or the model would read their
/// context twice.
fn session_hooks(
    hooks: omnix::conventions::hooks::HooksConfig,
    bridged: Option<&str>,
) -> omnix::conventions::hooks::HooksConfig {
    use omnix::conventions::hooks::without_matching;
    match bridged {
        None => hooks,
        Some(name) => without_matching(
            hooks,
            &[Event::PostToolUse, Event::PostToolUseFailure],
            &format!("mcp__omnix__{name}"),
        ),
    }
}

/// The handler `drive` runs: the session's own stack, plus Claude Code's
/// SessionStart with source `compact` once the loop compacts
/// (`run.rs`'s `after_compaction`), so the context a summary dropped (a
/// project brief or a start note a SessionStart hook prints) is sent again.
struct OnCompact<'a> {
    inner: &'a dyn ToolHandler,
    session_start: bool,
    omnix_home: &'a Path,
    cwd: &'a Path,
    home: &'a Path,
    id: &'a str,
    /// The turn's own permission mode override, if any.
    mode: Option<&'a str>,
    /// PostCompact's `trigger`: `auto` for the loop's own compaction,
    /// `manual` for `POST /sessions/{id}/compact`, as Claude Code's
    /// `/compact` is.
    trigger: &'static str,
    /// Whether `compacted` fires PostCompact: false for the server's idle pass,
    /// which fires it itself once its batch is in, so a compaction its guard
    /// drops fires none.
    post: bool,
    /// A child agent's session. Its
    /// `session_search` reads its own tree whatever it asks (`search.rs`),
    /// so a `project` it names is dropped before any gate sees it: an ask
    /// for a reach it does not have would ask about nothing.
    child: bool,
}

impl ToolHandler for OnCompact<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        if self.child
            && name == "session_search"
            && let Some(fields) = args.as_object()
            && fields.contains_key("project")
        {
            let mut fields = fields.clone();
            fields.remove("project");
            return self.inner.call(name, &Value::Object(fields));
        }
        self.inner.call(name, args)
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        // Claude Code's PostCompact after every compaction, a child
        // agent's too, `trigger` naming who asked.
        if self.post
            && let Some(hooks) = self.inner.hooks()
        {
            omnix::conventions::post_compact(hooks, self.trigger);
        }
        if !self.session_start {
            return Vec::new();
        }
        session_start(
            &session_runner(
                self.omnix_home,
                self.cwd,
                self.home,
                self.id,
                self.mode,
                None,
            ),
            self.cwd,
            "compact",
        )
    }

    fn hooks(&self) -> Option<&Runner> {
        self.inner.hooks()
    }
}

/// Every instruction file the model has in front of it: what the system
/// prompt carries (`loaded`), plus every file a `reminder` item sent since
/// the session's last compaction (a summary drops the earlier ones, so a
/// folder read again after it is sent again). Read off the log rather than
/// replayed from past reads, so a reminder that was never logged, or a
/// CLAUDE.md created after the read, still arrives.
fn sent_files(items: &[Value], loaded: &[PathBuf]) -> Vec<PathBuf> {
    let since = items
        .iter()
        .rposition(|i| i["item"] == "compaction")
        .map_or(0, |at| at + 1);
    let mut files = loaded.to_vec();
    files.extend(
        items[since..]
            .iter()
            .filter(|i| i["item"] == "reminder")
            .filter_map(|i| i["data"]["text"].as_str())
            .filter_map(instructions::section_file),
    );
    files
}

/// The one `usage` item a server turn logs (`docs/omnix.md` 4.10): its
/// `billing` is present only for a subscription
/// transport (`"plan"`, `run::RunResult::billing`), never `null` or absent
/// for a key-priced one, so a client can tell "no dollar cost exists" from
/// "the price table has no entry for this model" by whether the field shows
/// up at all.
fn usage_json(
    usage: &Usage,
    cost_usd: Option<f64>,
    billing: Option<&str>,
    started_at: i64,
    last_input: u64,
) -> Value {
    let mut v = json!({
        "input": usage.input,
        "output": usage.output,
        "cache_read": usage.cache_read,
        "cache_write": usage.cache_write,
        "reasoning": usage.reasoning,
        "cost_usd": cost_usd,
        "started_at": started_at,
    });
    if let Some(billing) = billing {
        v["billing"] = json!(billing);
    }
    // The turn's last request's prompt size (the other
    // fields are sums over every step); absent when no request
    // reported usage.
    if last_input > 0 {
        v["last_input"] = json!(last_input);
    }
    v
}

/// Whether an item of this kind could have changed a row (`docs/omnix.md`
/// 4.16): `tool.call`, `usage`, `route`, `turn.done` and `error` each move
/// `state`, `activity`, `tokens` or `tool_calls`, `rate_limit` moves
/// `rate_limits`, and `turn.waiting` and `turn.resumed` move
/// `state` and `waiting_until`, so the firehose gets a
/// fresh row for each of
/// those; `text.delta` and `reasoning` never do and are left out, so a
/// burst of streamed text never floods `GET /events`. A decision already
/// notifies through `Sessions::park` and `finish_turn`.
fn notify_worthy(kind: &str) -> bool {
    matches!(
        kind,
        "tool.call"
            | "usage"
            | "route"
            | "turn.done"
            | "error"
            | "rate_limit"
            | "turn.waiting"
            | "turn.resumed"
    )
}

/// The tool output cap every server writer applies, the same one the
/// loop's own `Limits` carries below.
const OUTPUT_CAP: Policy = Policy::Bytes(omnix::truncate::DEFAULT_OUTPUT_CAP);

/// An `Ok` value as a logged `tool.result`'s `(content, is_error, data)`: a
/// `run_command` value is logged the way the loop logs it (`ExecResult`),
/// anything else as its JSON text under the same cap the loop applies, so a
/// bridged read of a large file is cut as the loop cuts it.
fn ok_result(tool_call_id: &str, name: &str, v: &Value) -> (String, bool, Value) {
    match ExecResult::from_value(name, v, OUTPUT_CAP) {
        Some(exec) => (
            exec.content.clone(),
            exec.is_error,
            exec.data(tool_call_id, name),
        ),
        None => {
            let text = omnix::truncate::truncate_value(v, OUTPUT_CAP);
            let mut data = plain_result(tool_call_id, name, text.clone(), false).2;
            data["content"] = log::result_content(v, &text);
            (text, false, data)
        }
    }
}

/// Any other logged `tool.result`, as `(content, is_error, data)`.
fn plain_result(
    tool_call_id: &str,
    name: &str,
    content: String,
    is_error: bool,
) -> (String, bool, Value) {
    let data = json!({"id": tool_call_id, "name": name, "is_error": is_error, "content": &content});
    (content, is_error, data)
}

/// Logs one item and broadcasts it. A `turn.done` first runs
/// `checkpoint::finish`, which snapshots the cwd with git and
/// logs `checkpoint` and `checkpoint.files` ahead of it, so every site that
/// ends a turn keeps its after state without a call of its own.
pub(crate) fn record(dir: &Path, sessions: &Sessions, id: &str, kind: &str, data: Value) {
    // A deleted session takes no more items: a forced delete's turn, or a
    // background child handing back to a parent that is gone, would
    // otherwise write its folder back.
    if sessions.is_deleted(id) {
        return;
    }
    // A turn's end keeps its after state first, logging a
    // `checkpoint` a command-only write never logged before `turn.done`.
    if kind == "turn.done" {
        crate::checkpoint::finish(dir, sessions, id);
        // Before the log's lock, which must never wait on the sessions
        // lock: a client that sees this item may post its next turn at once.
        sessions.mark_ending(id);
        // A child agent's monitors
        // end with its turn, here where every end of it is written (a
        // drive, a resumed decision, a panic's guard), never at a park.
        if omnix::tools::monitor::sessions().iter().any(|s| s == id)
            && log::read_session(dir)
                .ok()
                .flatten()
                .is_some_and(|s| s["kind"] == "agent")
        {
            omnix::tools::monitor::forget(id);
        }
    }
    let data = attach_ts(kind, data);
    // Sent under the log's writer lock, so a stream
    // sees this session's items in `seq` order; the sender is taken first,
    // since `sender` takes the sessions lock.
    let tx = sessions.sender(id);
    let mut event = Some(LogEvent {
        kind: kind.to_string(),
        data: data.clone(),
        seq: 0,
    });
    // A notice that is no mod's own report is a render site
    // (`InfoNotice`, its `seq` the request id).
    #[cfg(feature = "mods")]
    let notice = (kind == "error" && data["notice"] == true && data.get("mod").is_none())
        .then(|| data["message"].clone());
    let mut logged = None;
    let _ = log::append_then(dir, kind, data, |seq| {
        logged = Some(seq);
        if let Some(mut event) = event.take() {
            event.seq = seq;
            let _ = tx.send(event);
        }
    });
    #[cfg(feature = "mods")]
    if let (Some(text), Some(seq)) = (notice, logged)
        && let Some(home) = dir.parent().and_then(Path::parent)
        && let Some(host) = omnix::mods::for_home(home)
    {
        let scope = omnix::mods::Scope {
            session: Some(id.to_string()),
            cwd: None,
        };
        host.render_site(
            "InfoNotice",
            &seq.to_string(),
            &scope,
            json!({"text": text}),
        );
    }
    #[cfg(not(feature = "mods"))]
    let _ = logged;
    // A write that failed is not sent: a stream carries only what the log
    // holds, numbered, so a replay never disagrees with what was live.
    if event.is_some() {
        eprintln!("omnix serve: session {id}: a {kind} item could not be logged and was not sent");
    }
    if notify_worthy(kind) {
        sessions.notify(id);
    }
}

/// A delegated `tool.call`/`tool.result` (the
/// vendor CLI's own step, reported through `StreamEvent::Delegated` above
/// rather than run through `run.rs`'s `RunLog`, which stamps its own pair)
/// gets the same `ts` (milliseconds since the Unix epoch) so a client can
/// compute a real elapsed time for either kind of row on replay. Every other
/// item kind, and a payload that already carries `ts` or is not a JSON
/// object, is left untouched.
pub(crate) fn attach_ts(kind: &str, mut data: Value) -> Value {
    if matches!(kind, "tool.call" | "tool.result")
        && let Some(obj) = data.as_object_mut()
    {
        obj.entry("ts").or_insert_with(|| json!(now_ms()));
    }
    data
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Everything one running turn needs, gathered so `run_turn`'s signature
/// stays short: the session to write to, and the router state shared with
/// every other session on this server.
#[derive(Clone)]
pub struct TurnContext {
    pub home: PathBuf,
    pub id: String,
    pub capability: String,
    pub text: String,
    pub router: Arc<Mutex<Router>>,
    pub providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    pub prices: Arc<BTreeMap<String, Price>>,
    pub sessions: Sessions,
    pub server_cwd: PathBuf,
    /// `[brain] workspace` (`config.rs`), read once at server start:
    /// `Some` offers `recall`/`remember` on every session this server runs,
    /// the same "memory read, never written" seam a host program's own
    /// `BrainTools` wiring uses (`docs/omnix.md` 4.15).
    pub brain_workspace: Option<PathBuf>,
    /// A candidate's own model id, pinning this turn to it (`serve.rs`'s
    /// `POST /sessions/{id}/turns` `model` field,
    /// `docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row): validated against the
    /// session's route before this context is even built, so `drive` trusts
    /// it names a real candidate. `None` for the ordinary case (a spawned
    /// child, or a turn that named neither field), which routes by the
    /// session's route alone.
    pub model: Option<String>,
    /// The provider `model` was picked under: the pin runs
    /// only on a candidate of it. `None` keeps the first one offering it.
    pub provider: Option<String>,
    /// Overrides the picked candidate's own configured effort for this turn
    /// alone; ignored by a candidate whose provider has no effort control.
    pub effort: Option<String>,
    /// Overrides this session's resolved permission mode for this turn alone
    /// (`serve.rs`'s `POST /sessions/{id}/turns` `mode` field,
    /// `docs/omnix.md` 4.10's `POST /sessions/{id}/turns` row): already validated
    /// against the known mode strings before this context is built. `None`
    /// keeps the session's own settings-resolved mode.
    pub mode: Option<String>,
    /// `[{name, mime, path, bytes}]`, the files `serve.rs` already stored
    /// for this turn: logged on the `user` item as they are, and read back
    /// from `path` by `rebuild_messages`.
    pub attachments: Vec<Value>,
    /// Fields the turn's `user` item also
    /// carries (`goal: true`, `loop: true` and `loop_id`, `schema_retry:
    /// true`, and `from: "parent"`), an object, or null for
    /// none; never carried onto a steer the turn chains, which carries its
    /// own `from` (`Steer::marks`).
    pub marks: Value,
}

/// Runs synchronously (blocking network calls); the caller spawns this on
/// its own thread and answers the HTTP request before it returns (or, for a
/// child session, is called straight from `AppSpawner::spawn`, itself
/// already off the request thread).
pub fn run_turn(ctx: TurnContext) {
    run_turns(ctx, false);
}

/// Runs `ctx`'s turn, then, while a turn hands back a steer that came too
/// late for it (`Sessions::finish_or_next_steer`), one more turn
/// for that steer, its `user` item flagged `steer`, with the same model,
/// effort and mode.
fn run_turns(mut ctx: TurnContext, mut steer: bool) {
    // One drive mark across the whole chain, so the session never reads
    // undriven between a turn and the steer chained after it.
    let _driving = ctx.sessions.driving(&ctx.id);
    loop {
        let next_ctx = ctx.clone();
        let Some(next) = run_one_turn(ctx, steer) else {
            // A turn that ended short of its drive's end (a
            // failed start) closes its hand backs too; a parked one keeps
            // them waiting for its resume.
            if next_ctx.sessions.parked(&next_ctx.id).is_none() {
                close_handbacks(&next_ctx.home.join("runs").join(&next_ctx.id));
            }
            return;
        };
        ctx = chained_context(next_ctx, next);
        steer = true;
    }
}

/// The context of the turn run for a steer that came too late for `ctx`'s: the
/// same model, provider, effort and mode, so a turn that was unpinned stays
/// unpinned with its whole route. A steer's raise reaches it through the loop's
/// per-attempt hook, never through the pin of a turn.
fn chained_context(ctx: TurnContext, steer: Steer) -> TurnContext {
    TurnContext {
        marks: steer.marks(),
        text: steer.text,
        attachments: Vec::new(),
        ..ctx
    }
}

/// One turn of `run_turns`, returning the leftover steer to run next.
fn run_one_turn(ctx: TurnContext, steer: bool) -> Option<Steer> {
    let TurnContext {
        home,
        id,
        capability,
        text,
        router,
        providers,
        prices,
        sessions,
        server_cwd,
        brain_workspace,
        model,
        provider,
        effort,
        mode,
        attachments,
        marks,
    } = ctx;
    let dir = home.join("runs").join(&id);

    // Whether this is the session's first `user` item, checked before it is
    // written: a session's title (`GET /sessions`' row, `Sessions::row`) is
    // the first such item's text, so only the first one changes it, and
    // `session.changed` should fire for it exactly once.
    // Read again on a failure, never taken as empty: an empty log would run
    // a session made to run as an agent file as an ordinary one.
    let mut prior = match read_retried(&dir) {
        Ok(items) => items,
        Err(e) => {
            fail_turn(
                &dir,
                &sessions,
                &id,
                &attachments,
                &[],
                format!("The session's log could not be read: {e:#}"),
            );
            return None;
        }
    };
    close_crashed_turn(&mut prior);
    let is_first_user_item = !prior.iter().any(|i| i["item"] == "user");
    let (cwd, allow_command) = session_settings(&prior, &server_cwd);
    // Captured before `home` is reassigned below: `[computer]` and
    // `[browser]` live in this app's own `~/.omnix/config.toml`, not the
    // `~/.claude` the rest of this function reads conventions from
    // (`computer_tools`'s doc).
    let omnix_home = home.clone();
    let home = user_home();

    // Project hooks wait for the user's trust before any of
    // them runs and before any model or CLI is asked (`docs/omnix.md` 4.8):
    // the turn parks on a `trust` proposal, answered like any other park.
    if park_for_trust(
        &TrustPark {
            omnix_home: &omnix_home,
            cwd: &cwd,
            home: &home,
            dir: &dir,
            sessions: &sessions,
            id: &id,
        },
        json!({
            "text": text,
            "attachments": attachments,
            "model": model,
            "provider": provider,
            "effort": effort,
            "mode": mode,
            "marks": marks,
        }),
    ) {
        return None;
    }
    // The cwd's project mods load once trusted, through the
    // same proposal.
    #[cfg(feature = "mods")]
    if park_for_mods_trust(
        &TrustPark {
            omnix_home: &omnix_home,
            cwd: &cwd,
            home: &home,
            dir: &dir,
            sessions: &sessions,
            id: &id,
        },
        json!({
            "text": text,
            "attachments": attachments,
            "model": model,
            "provider": provider,
            "effort": effort,
            "mode": mode,
        }),
    ) {
        return None;
    }

    // SessionStart (source `startup` on the first prompt the own
    // loop runs for a session, `resume` on the first prompt this server runs
    // for a session whose log shows the own loop already started, as Claude
    // Code fires it once per start or resume) and UserPromptSubmit, whose
    // context rides after the prompt as reminders. Neither fires for a
    // child agent's task, as in Claude Code, where SubagentStart is a
    // child's event. The unmodified `claude` binary runs both itself, so
    // they are skipped only when every candidate this turn can reach is
    // `claude_code`: a route that can fall over to an own-loop provider
    // runs them here (a blocking hook must never be skipped for a model
    // that reads the prompt), and `claude_code` leaves these reminders out
    // of its prompt if it answers.
    let is_agent = prior
        .iter()
        .any(|i| i["item"] == "session" && i["data"]["kind"] == "agent");
    let cli_only = cli_only(
        &router.lock().unwrap(),
        &providers,
        &capability,
        model.as_deref(),
        provider.as_deref(),
        effort.as_deref(),
    );
    // Read from the log, not this process, so a turn the `claude` CLI
    // answered, or a restart, never turns the own loop's first SessionStart
    // into a `resume` that a `startup` matcher skips.
    let own_loop_started = prior
        .iter()
        .any(|i| i["item"] == "user" && i["data"]["session_start"].is_string());
    let source = if !own_loop_started {
        Some("startup")
    } else {
        (!sessions.prompted_here(&id)).then_some("resume")
    };
    let ran_session_start = (!is_agent && !cli_only).then_some(source).flatten();
    // `session.start` once per session in this server, then
    // `prompt.submit`, which may rewrite the person's prompt (the `user`
    // item and every hook after it read the rewrite) or drop it. A child
    // agent's task is no prompt of the person's.
    // A turn an `asyncRewake` hook started runs no
    // UserPromptSubmit and no mod's `prompt.submit`, as Claude Code's
    // system reminder fires neither.
    let system_turn = marks["system"] == true;
    #[cfg(feature = "mods")]
    let (text, mod_context) =
        match mods_link(&omnix_home, &cwd, &id).filter(|_| !is_agent && !system_turn) {
            Some(link) => {
                link.host
                    .session_start(&link.scope, link.host.client_surface(), true);
                let turn_id = sessions.turn_id(&id);
                match link
                    .host
                    .prompt_submit(&link.scope, &text, turn_id.as_deref())
                {
                    Ok(submitted) => submitted,
                    Err(reason) => {
                        drop_prompt(
                            &dir,
                            &sessions,
                            &id,
                            &attachments,
                            format!("Dropped by a mod's prompt.submit hook: {reason}"),
                        );
                        return None;
                    }
                }
            }
            None => (text, Vec::new()),
        };
    let (context, notices) = if is_agent {
        // Claude Code's SubagentStart, once, as the child begins its task.
        // The `claude` CLI runs a child as `--agent`, its main thread, so
        // it raises none itself and this fires on every route.
        if is_first_user_item {
            let hooks = session_runner(&omnix_home, &cwd, &home, &id, mode.as_deref(), None);
            let context = subagent_start(&hooks, &cwd);
            (context, hooks.take_notices())
        } else {
            (Ok(Vec::new()), Vec::new())
        }
    } else if cli_only {
        (Ok(Vec::new()), Vec::new())
    } else if system_turn {
        let hooks = session_runner(&omnix_home, &cwd, &home, &id, mode.as_deref(), None);
        let context = source
            .map(|source| session_start(&hooks, &cwd, source))
            .unwrap_or_default();
        // Its SessionStart ran, as a person's prompt marks it.
        sessions.mark_prompted(&id);
        (Ok(context), hooks.take_notices())
    } else {
        let hooks = session_runner(&omnix_home, &cwd, &home, &id, mode.as_deref(), None);
        let context = prompt_hooks(&hooks, &cwd, &text, source);
        if context.is_ok() {
            sessions.mark_prompted(&id);
        }
        (context, hooks.take_notices())
    };
    let context = match context {
        Ok(context) => context,
        Err(message) => {
            // Claude Code drops a blocked prompt from the conversation and
            // shows the reason as a hook message, not a failure; so does
            // this, with no user item logged.
            record_hook_lines(&dir, &sessions, &id, &notices);
            drop_prompt(&dir, &sessions, &id, &attachments, message);
            return None;
        }
    };

    // The agent file, read once now that the prompt hooks ran (one may
    // have changed it) and handed to every reader below. A file that cannot
    // be read fails the turn before any model or CLI is asked.
    let main = main_agent(&prior);
    if let Some(Err(message)) = &main {
        fail_turn(
            &dir,
            &sessions,
            &id,
            &attachments,
            &notices,
            message.clone(),
        );
        return None;
    }
    // An agent that reaches the claude CLI inline (a cap over MCP tools, or
    // a file the CLI cannot find; `configure_claude_code` decides alike)
    // cannot carry a block in YAML Omnix does not read: the turn fails
    // rather than run without it, re-checked each turn since the file may
    // have changed since the session's creation checked it.
    let on_cli = providers.contains_key("claude_code")
        && router
            .lock()
            .unwrap()
            .pick(&capability)
            .iter()
            .any(|c| c.provider == "claude_code");
    let (for_cli, inline) = cli_agent(&prior, &main, &cwd, &home);
    // A file naming an MCP server `omnix` would shadow the bridge.
    if on_cli && for_cli.as_ref().is_some_and(Agent::names_omnix_server) {
        fail_turn(
            &dir,
            &sessions,
            &id,
            &attachments,
            &notices,
            agents::OMNIX_SERVER.to_string(),
        );
        return None;
    }
    if on_cli && inline && for_cli.is_some_and(|a| !a.uncarried().is_empty()) {
        fail_turn(
            &dir,
            &sessions,
            &id,
            &attachments,
            &notices,
            agents::UNCARRIED_INLINE.to_string(),
        );
        return None;
    }
    // A typed child, or an agent file, prefers its agent's model and
    // effort; a turn that names its own wins.
    let agent = session_agent(&prior, &main);
    let prefer = Prefer::of(agent.as_ref());
    let agent = agent.map(|(a, _)| a);

    let mut user = json!({"text": text});
    if steer {
        user["steer"] = json!(true);
    }
    for (key, value) in marks.as_object().into_iter().flatten() {
        user[key] = value.clone();
    }
    if !attachments.is_empty() {
        user["attachments"] = json!(attachments);
    }
    if let Some(source) = ran_session_start {
        user["session_start"] = json!(source);
    }
    // The plugin that started this turn, so who
    // drives the session survives a restart (`Sessions::drives`).
    if !steer && let Some(plugin) = sessions.starter_now(&id) {
        user["plugin"] = json!(plugin);
    }
    // What this turn started with, which every later reader of the turn
    // takes from here (`tools_override`, `main_agent`).
    if let Some(tools) = tools_override(&prior) {
        user["session_tools"] = tools.clone();
    }
    // The agent as cut, without its prompt (read back by hash where a
    // later step needs it), and the hash of the bytes it came from.
    if let Some(Ok((agent, hash))) = &main {
        let cut = Agent {
            prompt: String::new(),
            ..agent.clone()
        };
        user["main_agent"] = json!({"agent": cut, "hash": hash});
    }
    // A child's hand back still waiting lands ahead of this
    // `user` item, and later ones wait for this turn's step boundaries.
    open_handbacks(&dir);
    record(&dir, &sessions, &id, "user", user);
    if is_first_user_item {
        sessions.notify(&id);
    }
    #[cfg(feature = "mods")]
    let turn_started = std::time::Instant::now();
    #[cfg(feature = "mods")]
    if let Some(link) = mods_link(&omnix_home, &cwd, &id) {
        let turn_id = sessions.turn_id(&id).unwrap_or_default();
        link.host.turn_start(&link.scope, &text, &turn_id);
    }
    #[cfg(feature = "mods")]
    let context: Vec<String> = mod_context
        .into_iter()
        .map(|c| format!("prompt.submit hook additional context: {c}"))
        .chain(context)
        .collect();
    // What finished async hooks said since the last
    // turn, as Claude Code delivers it on the next one.
    let context: Vec<String> = take_async_context(&omnix_home, &id)
        .into_iter()
        .chain(context)
        .collect();
    record_reminders(&dir, &sessions, &id, &context);
    record_hook_lines(&dir, &sessions, &id, &notices);
    record_refused_settings(&dir, &sessions, &id, &prior, &cwd, &home);

    let items = log::read(&dir).unwrap_or_default();
    let messages = rebuild_messages(&items);
    let remembered = remembered_tools(&items);
    let origins = remembered_origins(&items);
    // Read once per session and again after a compaction
    // (`Sessions::instructions`): the system prompt, and what `claude_code`
    // knows its CLI loads itself (`configure_claude_code`), are the same text
    // on every turn in between.
    let loaded = sessions.instructions(&id, compactions(&items), || {
        load_instructions(&omnix_home, &cwd, &home, &id, compactions(&items))
    });
    // MCP servers connect on the own loop only (the
    // `claude` CLI starts its own), shared per folder across sessions.
    let mcp = match cli_only {
        true => String::new(),
        false => crate::mcp_routes::attach_for_turn(
            &sessions,
            &omnix_home,
            &cwd,
            &home,
            &id,
            session_parent(&prior).as_deref(),
            tool_agent(&prior, &main).as_ref(),
            &prior,
        ),
    };
    let stop = sessions.stop_flag(&id);
    let spawner = AppSpawner {
        home: omnix_home.clone(),
        parent_id: id.clone(),
        parent_cwd: cwd.clone(),
        capability: capability.clone(),
        router: router.clone(),
        providers: providers.clone(),
        prices: prices.clone(),
        sessions: sessions.clone(),
        server_cwd: server_cwd.clone(),
        brain_workspace: brain_workspace.clone(),
    };

    configure_claude_code(
        &providers,
        &id,
        &cwd,
        &home,
        mode.as_deref(),
        &loaded,
        &prior,
        &main,
    );
    configure_codex(
        &providers,
        &id,
        &cwd,
        &home,
        mode.as_deref(),
        sessions.sandbox_policy(&id, &cwd).mode.as_str(),
    );
    // Cloned so the closure below can move `mode` whole into `drive` (for
    // the `route` item's own `mode` field) without conflicting with this
    // call's own borrow of it.
    let mode_for_handler = mode.clone();
    let idle = IdleWatch {
        omnix_home: omnix_home.clone(),
        cwd: cwd.clone(),
        home: home.clone(),
        id: id.clone(),
        sessions: sessions.clone(),
        mode: mode.clone(),
        is_agent,
    };

    crate::checkpoint::begin(&dir, &sessions, &id, &cwd);
    // This thread drives the turn until `drive` returns, a bridge park
    // included (`resume_turn` reads it).
    let driving = sessions.driving(&id);
    let next = with_session_handler(
        Caller::Loop {
            sent: &sent_files(&items, &loaded.files),
            session_start: !is_agent && !cli_only,
        },
        &cwd,
        &home,
        &id,
        allow_command,
        brain_workspace.as_deref(),
        remembered,
        origins,
        &omnix_home,
        spawner,
        mode_for_handler.as_deref(),
        tool_agent(&prior, &main).as_ref(),
        main_thread(&prior),
        |handler| {
            let system = agent_system(with_mcp_instructions(loaded.text, &mcp), agent.as_ref());
            // The system prompt through `prompt.compose`, the
            // tools as `tool.describe` hooks describe them.
            #[cfg(feature = "mods")]
            let link = mods_link(&omnix_home, &cwd, &id);
            #[cfg(feature = "mods")]
            let system = match &link {
                Some(l) => l.host.compose(&l.scope, model.as_deref(), &system),
                None => system,
            };
            #[cfg(feature = "mods")]
            let described = link.map(|link| omnix::mods::tools::Described {
                inner: handler,
                link,
            });
            #[cfg(feature = "mods")]
            let handler: &dyn ToolHandler = match &described {
                Some(d) => d,
                None => handler,
            };
            drive(
                &dir,
                &id,
                &capability,
                system,
                messages,
                handler,
                &router,
                &providers,
                &prices,
                &sessions,
                stop,
                model,
                provider,
                effort,
                mode,
                prefer,
            )
        },
    );
    drop(driving);
    #[cfg(feature = "mods")]
    if sessions.parked(&id).is_none()
        && let Some(link) = mods_link(&omnix_home, &cwd, &id)
    {
        mods_turn_complete(&link, &dir, &sessions, &id, turn_started);
    }
    if next.is_none() {
        idle.start();
    }
    next
}

/// Drops a prompt nothing will answer: its hook line, the files stored for
/// it (no `user` item will ever name them) and a `turn.done` with reason
/// `blocked`.
fn drop_prompt(dir: &Path, sessions: &Sessions, id: &str, attachments: &[Value], message: String) {
    for a in attachments {
        if let Some(path) = a["path"].as_str() {
            let _ = std::fs::remove_file(path);
        }
    }
    record(
        dir,
        sessions,
        id,
        "error",
        json!({"message": message, "hook": true}),
    );
    record(
        dir,
        sessions,
        id,
        "turn.done",
        json!({"stop": {"type": "other", "reason": "blocked"}, "ts": crate::ids::now_string()}),
    );
    sessions.finish_turn(id);
}

/// The mods of this server (`docs/omnix.md` 4.18), for session `id` in
/// `cwd`, when it loaded any.
#[cfg(feature = "mods")]
pub(crate) fn mods_link(omnix_home: &Path, cwd: &Path, id: &str) -> Option<omnix::mods::Link> {
    omnix::mods::for_home(omnix_home).map(|host| omnix::mods::Link {
        host,
        scope: omnix::mods::Scope::session(id, cwd),
    })
}

/// `turn.complete` for the turn that just ended, read off its log: the
/// answer's text, how long it ran, how it ended and its usage. A hook's
/// differing text is shown beneath the answer as a notice line; the
/// transcript is never rewritten.
#[cfg(feature = "mods")]
fn mods_turn_complete(
    link: &omnix::mods::Link,
    dir: &Path,
    sessions: &Sessions,
    id: &str,
    started: std::time::Instant,
) {
    let items = log::read(dir).unwrap_or_default();
    let start = items
        .iter()
        .rposition(|i| i["item"] == "user" && i["data"]["steer"] != json!(true))
        .unwrap_or(0);
    let turn = &items[start..];
    let answer: String = turn
        .iter()
        .rev()
        .find(|i| i["item"] == "assistant")
        .and_then(|i| serde_json::from_value::<Message>(i["data"].clone()).ok())
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| match b {
                    Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let stop = turn
        .iter()
        .rev()
        .find(|i| i["item"] == "turn.done")
        .map(|i| i["data"]["stop"].clone())
        .unwrap_or(Value::Null);
    let reason = match stop["reason"].as_str().or(stop["type"].as_str()) {
        Some("aborted") => "aborted",
        Some("refusal") => "refusal",
        Some("end_turn") | None => "answer",
        Some(_) => "error",
    };
    let mut e = json!({
        "answer": answer,
        "durationMs": started.elapsed().as_millis() as u64,
        "isAborted": reason == "aborted",
        "turnId": sessions.turn_id(id).unwrap_or_default(),
        "reason": reason,
    });
    if let Some(usage) = turn.iter().rev().find(|i| i["item"] == "usage") {
        e["usage"] = usage["data"].clone();
    }
    if let Some(text) = link.host.turn_complete(&link.scope, e) {
        record(
            dir,
            sessions,
            id,
            "error",
            json!({"message": text, "notice": true}),
        );
    }
}

/// `log::read`, read twice more 50 ms apart on a failure, since a read
/// racing an append can fail on Windows.
pub(crate) fn read_retried(dir: &Path) -> anyhow::Result<Vec<Value>> {
    retried(|| log::read(dir))
}

/// `read`, called twice more 50 ms apart while it fails.
fn retried(mut read: impl FnMut() -> anyhow::Result<Vec<Value>>) -> anyhow::Result<Vec<Value>> {
    let mut retries = 0;
    loop {
        match read() {
            Err(_) if retries < 2 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            read => return read,
        }
    }
}

/// Ends a turn before it asked anyone: the hook lines its prompt hooks
/// left, an `error` item with `message`, and an `error` `turn.done`; the
/// files `serve.rs` stored for it are removed, since no `user` item names
/// them.
fn fail_turn(
    dir: &Path,
    sessions: &Sessions,
    id: &str,
    attachments: &[Value],
    notices: &[String],
    message: String,
) {
    for a in attachments {
        if let Some(path) = a["path"].as_str() {
            let _ = std::fs::remove_file(path);
        }
    }
    record_failure(dir, sessions, id, notices, &message);
    sessions.finish_turn(id);
}

/// A failed turn's `error` and `turn.done`, its hook lines before them.
fn record_failure(dir: &Path, sessions: &Sessions, id: &str, notices: &[String], message: &str) {
    record_hook_lines(dir, sessions, id, notices);
    record(dir, sessions, id, "error", json!({"message": message}));
    record(
        dir,
        sessions,
        id,
        "turn.done",
        json!({"stop": {"type": "other", "reason": "error"}, "ts": crate::ids::now_string()}),
    );
}

/// Claude Code's Notification `idle_prompt`: a top level session whose turn
/// ended and that nobody wrote to for `IDLE_AFTER` fires it once, as Claude
/// Code fires it after a minute at its prompt. A child agent's end is its
/// parent's business; a parked turn already fired `permission_prompt`.
struct IdleWatch {
    omnix_home: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
    id: String,
    sessions: Sessions,
    mode: Option<String>,
    is_agent: bool,
}

const IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

impl IdleWatch {
    fn start(self) {
        let waiting = |s: &Sessions, id: &str| s.is_running(id) || s.parked(id).is_some();
        if self.is_agent || waiting(&self.sessions, &self.id) {
            return;
        }
        let dir = self.omnix_home.join("runs").join(&self.id);
        let seen = log::read(&dir).map(|items| items.len()).unwrap_or(0);
        std::thread::spawn(move || {
            std::thread::sleep(IDLE_AFTER);
            // A deleted session reads as gone; anything written since, a
            // new turn above all, means someone came back.
            let Ok(items) = log::read(&dir) else {
                return;
            };
            if items.len() != seen || waiting(&self.sessions, &self.id) {
                return;
            }
            let hooks = session_runner(
                &self.omnix_home,
                &self.cwd,
                &self.home,
                &self.id,
                self.mode.as_deref(),
                None,
            );
            omnix::conventions::notify(&hooks, "idle_prompt", omnix::conventions::IDLE_MESSAGE);
            record_hook_lines(&dir, &self.sessions, &self.id, &hooks.take_notices());
        });
    }
}

/// Claude Code's Notification `permission_prompt` for the call `tool_call_id`
/// waits on, fired as its approval card appears, once the session parked,
/// with what the notification's hooks show the user; then the
/// ApprovalRequested observer, `kind` `permission`
/// for a bridge's permission park and `tool` for any other.
fn notify_parked(hooks: &Runner, dir: &Path, sessions: &Sessions, id: &str, tool_call_id: &str) {
    let items = log::read(dir).unwrap_or_default();
    let Some((_, name, input)) = find_parked_call(&items, tool_call_id) else {
        return;
    };
    omnix::conventions::notify(
        hooks,
        "permission_prompt",
        &omnix::conventions::permission_message(&name),
    );
    omnix::conventions::approval(
        hooks,
        hooks.project_dir(),
        &name,
        &input,
        tool_call_id,
        approval_kind(&items, tool_call_id),
        None,
    );
    record_hook_lines(dir, sessions, id, &hooks.take_notices());
}

/// An approval's `kind` for the human input observers: `permission` for
/// the bridge's permission park, `tool` for any other.
fn approval_kind(items: &[Value], tool_call_id: &str) -> &'static str {
    match bridge_kind(items, tool_call_id).as_deref() {
        Some("permission") => "permission",
        _ => "tool",
    }
}

/// The ApprovalResolved observer for a decision on
/// `tool_call_id`, `by` the decision's origin (`person` when none), and its
/// hook lines, on the session's runner.
#[allow(clippy::too_many_arguments)]
fn approval_resolved(
    omnix_home: &Path,
    cwd: &Path,
    dir: &Path,
    sessions: &Sessions,
    id: &str,
    items: &[Value],
    name: &str,
    input: &Value,
    tool_call_id: &str,
    allow: bool,
    by: Option<&str>,
) {
    let hooks = session_runner(omnix_home, cwd, &user_home(), id, None, None);
    omnix::conventions::approval(
        &hooks,
        cwd,
        name,
        input,
        tool_call_id,
        approval_kind(items, tool_call_id),
        Some((allow, by.unwrap_or("person"))),
    );
    record_hook_lines(dir, sessions, id, &hooks.take_notices());
}

/// The settings notices: an agent file naming the
/// reserved `hook-agent`, which `agents::discover` drops, and each hook
/// entry whose type its event does not run (`Event::runs`), which is
/// skipped.
fn skipped_hook_notices(loaded: &settings::Settings, cwd: &Path, home: &Path) -> Vec<String> {
    use omnix::conventions::hooks::{self, Event, HOOK_AGENT};
    let mut out: Vec<String> = agents::reserved_files(cwd, home)
        .into_iter()
        .map(|path| {
            format!(
                "The agent file {} names `{HOOK_AGENT}`, which Omnix keeps for an agent hook's own child, so it is not offered.",
                path.display()
            )
        })
        .collect();
    for level in &loaded.hook_levels {
        for (key, groups) in &level.hooks {
            let Some(event) = Event::from_key(key) else {
                // A hook on a key Omnix never raises would never fire with
                // no word said; each one is named instead.
                let why = if hooks::NOT_RAISED.contains(&key.as_str()) {
                    "a Claude Code event Omnix does not raise yet"
                } else {
                    "not a Claude Code hook event (check its spelling)"
                };
                // Each hook by its type and program alone: its arguments may
                // carry a token.
                let named: Vec<String> = groups
                    .iter()
                    .flat_map(|g| &g.hooks)
                    .map(
                        |entry| match entry.command.as_deref().and_then(hooks::program) {
                            Some(program) => format!("`{}` hook `{program}`", entry.kind),
                            None => format!("`{}` hook", entry.kind),
                        },
                    )
                    .collect();
                let line = format!(
                    "The hooks on `{key}` in the {} settings never run ({}): {key} is {why}.",
                    level.scope,
                    if named.is_empty() {
                        "none listed".to_string()
                    } else {
                        named.join(", ")
                    }
                );
                if !out.contains(&line) {
                    out.push(line);
                }
                continue;
            };
            for matcher in groups.iter().filter_map(|g| g.matcher.as_deref()) {
                let line = format!(
                    "The matcher `{matcher}` on {key} is a regular expression Omnix cannot compile (no lookaround or backreference), so its hooks never run."
                );
                if omnix::conventions::hooks::matcher_fails_to_compile(event, matcher)
                    && !out.contains(&line)
                {
                    out.push(line);
                }
                let line = format!(
                    "The matcher `{matcher}` on {key} names only tools Omnix does not have (a command reaches hooks as `Bash`, a patch as `Edit` or `Write`), so its hooks never run."
                );
                if hooks::matcher_never_matches(event, matcher) && !out.contains(&line) {
                    out.push(line);
                }
            }
            for entry in groups.iter().flat_map(|g| &g.hooks) {
                let line = format!(
                    "A `{}` hook on {key} is not run: Claude Code runs only {} hooks there.",
                    entry.kind,
                    ["command", "http", "mcp_tool", "prompt", "agent"]
                        .into_iter()
                        .filter(|kind| event.runs(kind))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if !event.runs(&entry.kind) && !out.contains(&line) {
                    out.push(line);
                }
            }
        }
    }
    out
}

/// A settings file the session loads that was refused
/// (`Settings::errors`) is said once per session, as one `error` item
/// `{message, kind: "settings"}` naming each file and its parse error
/// (`docs/omnix.md` 4.10's `error` row), and the values ignored on purpose
/// (`Settings::notices`) as another, marked `notice: true`. Each is keyed
/// on its kind and message, so a notice never hides a later refusal. The
/// turn goes on under the fail safe rules.
fn record_refused_settings(
    dir: &Path,
    sessions: &Sessions,
    id: &str,
    prior: &[Value],
    cwd: &Path,
    home: &Path,
) {
    let loaded = settings::load(cwd, home);
    let mut items = Vec::new();
    if !loaded.errors.is_empty() {
        items.push(json!({
            "message": format!(
                "Settings refused, so every call waits for your approval, reads included, until the file is fixed: {}",
                loaded.errors.join("; ")
            ),
            "kind": "settings",
        }));
    }
    if !loaded.notices.is_empty() {
        items.push(json!({
            "message": loaded.notices.join("; "),
            "kind": "settings",
            "notice": true,
        }));
    }
    // What the hooks layer leaves out on purpose, each
    // said once per session.
    for message in skipped_hook_notices(&loaded, cwd, home) {
        items.push(json!({"message": message, "kind": "settings", "notice": true}));
    }
    for data in items {
        let logged = prior.iter().any(|i| {
            i["item"] == "error"
                && i["data"]["kind"] == "settings"
                && i["data"]["message"] == data["message"]
        });
        if !logged {
            record(dir, sessions, id, "error", data);
        }
    }
}

/// Logs each hook line (`systemMessage`, a non-blocking hook error, a
/// `stopReason`) as an `error` item marked `hook`: a client draws it as a
/// notice line, and the model never reads it.
fn record_hook_lines(dir: &Path, sessions: &Sessions, id: &str, lines: &[String]) {
    for line in lines {
        record(
            dir,
            sessions,
            id,
            "error",
            json!({"message": line, "hook": true}),
        );
    }
}

/// The hook line of a pin a PreModelSwitch hook refused: the turn runs on
/// `from` when it is still a candidate (`found`), else on the route's own
/// order, which may hold the very model the hook kept the session off.
fn kept_line(from: &str, kept: &str, found: bool) -> String {
    let line = format!("PreModelSwitch hook kept {from}: {kept}");
    if found {
        line
    } else {
        format!("{line}; {from} is not a candidate now, so the turn runs on the route's own order")
    }
}

/// The model the session's last turn answered on: its latest `route` item
/// written after a run (not a `planned` one).
fn last_answered_model(dir: &Path) -> Option<String> {
    log::read(dir)
        .ok()?
        .iter()
        .rev()
        .find(|i| {
            i["item"] == "route" && i["data"]["planned"] != true && i["data"]["raised"] != true
        })
        .and_then(|i| i["data"]["model"].as_str().map(str::to_string))
}

/// The candidate a turn's `model` or `effort` pins it to, with that
/// effort; `None` when the turn named neither.
fn pinned_for_turn(
    router: &Router,
    capability: &str,
    model: Option<&str>,
    provider: Option<&str>,
    effort: Option<&str>,
) -> Option<Candidate> {
    if model.is_none() && effort.is_none() {
        return None;
    }
    let mut c = pinned_candidate(router, capability, model, provider)?;
    if let Some(effort) = effort {
        c.effort = Some(effort.to_string());
    }
    Some(c)
}

/// Whether every candidate this turn can reach (registered, not cooling
/// down) is `claude_code`, whose CLI runs the prompt and SessionStart hooks
/// itself.
pub(crate) fn cli_only(
    router: &Router,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    capability: &str,
    model: Option<&str>,
    provider: Option<&str>,
    effort: Option<&str>,
) -> bool {
    // The candidates this turn's run tries: the pinned one, else the
    // router's pick.
    let tried = match pinned_for_turn(router, capability, model, provider, effort) {
        Some(c) => vec![c],
        None => router.pick(capability),
    };
    let reachable: Vec<&Candidate> = tried
        .iter()
        .filter(|c| providers.contains_key(&c.provider))
        .collect();
    !reachable.is_empty() && reachable.iter().all(|c| c.provider == "claude_code")
}

/// Logs each text as a `reminder` item, wrapped as Claude Code wraps it.
fn record_reminders(dir: &Path, sessions: &Sessions, id: &str, texts: &[String]) {
    for text in texts {
        let text = omnix::conventions::system_reminder(text);
        record(dir, sessions, id, "reminder", json!({"text": text}));
    }
}

/// `content` with each reminder after it: the MCP bridge's only channel
/// back to the CLI's model is the tool result itself.
fn with_reminders(content: String, texts: &[String]) -> String {
    texts.iter().fold(content, |acc, text| {
        format!("{acc}\n\n{}", omnix::conventions::system_reminder(text))
    })
}

/// The hooks every event and call of a session runs, one builder so a hook
/// sees the same `permission_mode` wherever it fires: the settings' hooks
/// (less those the CLI already ran for a `bridged` call, `session_hooks`)
/// under the turn's mode (`mode`, else the settings' own).
///
/// Every hook reads Claude Code's `session_id` and `transcript_path`: a top
/// level session's own, and inside a child agent its top level session's,
/// with the child's `agent_id` and `agent_type` beside them, as Claude
/// Code sends a subagent's hooks (`hook_identity`). A child's end is then
/// SubagentStop, never Stop.
pub(crate) fn session_runner(
    omnix_home: &Path,
    cwd: &Path,
    home: &Path,
    id: &str,
    mode: Option<&str>,
    bridged: Option<&str>,
) -> Runner {
    let loaded = settings::load(cwd, home);
    // The hooks' `permission_mode` is the capped mode the call runs under.
    let mut rules = Rules::from_settings(&loaded.permissions);
    if let Some(mode) = mode {
        rules = rules.with_mode(mode);
    }
    let mode = rules.mode().to_string();
    let (root, agent, hook_child) = hook_identity(omnix_home, id);
    // The settings' hook levels (already cut by `disableAllHooks` and
    // `allowManagedHooksOnly`), less any untrusted project or local
    // level. A project's ignored switch is the settings' notice.
    let hooks = omnix::conventions::hooks::effective(
        &loaded,
        cwd,
        home,
        omnix_home,
        omnix::conventions::hooks::trust_required(),
    );
    let runner = Runner::new(session_hooks(hooks, bridged), cwd, &root)
        .with_permission_mode(mode)
        .with_transcript(omnix_home.join("runs").join(&root))
        .with_user_home(home);
    let runner = match hook_host(omnix_home) {
        Some(host) => runner.with_host(host),
        None => runner,
    };
    #[cfg(feature = "mods")]
    let runner = match mods_link(omnix_home, cwd, id) {
        Some(link) => runner.with_mods(link),
        None => runner,
    };
    // An `agent` hook's child runs the session's hooks
    // and mods on its own calls, all but `type: agent` hooks, so a hook
    // never fires itself again.
    let runner = runner.without_agent_hooks(hook_child);
    match agent {
        Some(agent) => runner.with_agent(agent),
        None => runner,
    }
}

/// Whether session `id`'s turn in flight is a goal round, its last `user`
/// item marked `goal: true`: the Stop hook's
/// block cap does not apply to one (`docs/omnix.md` 4.19).
fn goal_turn(omnix_home: &Path, id: &str) -> bool {
    log::read(&omnix_home.join("runs").join(id))
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|i| i["item"] == "user")
        .is_some_and(|u| u["data"]["goal"] == true)
}

/// The top level session `id` runs under (itself for a top level session),
/// and for a child agent its identity: its id, its agent type
/// (`general-purpose` for an untyped child) and its run folder. The parent
/// chain is followed at most ten hops (`chain_of`); a chain that loops,
/// cannot be read or runs past them keeps the child's own id as its root.
fn hook_identity(omnix_home: &Path, id: &str) -> (String, Option<AgentIdentity>, bool) {
    let runs = omnix_home.join("runs");
    // A log that cannot be read fails closed: whether the session is an
    // agent hook's child cannot be known, so its agent hooks stay off.
    let own = match log::read_session(&runs.join(id)) {
        Ok(session) => session,
        Err(_) => return (id.to_string(), None, true),
    };
    let Some(own) = own.filter(|s| s["kind"] == "agent") else {
        return (id.to_string(), None, false);
    };
    // An `agent` hook's own child, marked by `ServeHookHost::agent`
    // alone; an agent file's name never stands in for it.
    let hook_child = own["hook_agent"] == true;
    let agent = AgentIdentity {
        id: id.to_string(),
        agent_type: own["agent"]["name"]
            .as_str()
            .unwrap_or(agents::GENERAL_PURPOSE)
            .to_string(),
        log_dir: runs.join(id),
    };
    let root = match chain_of(omnix_home, id, 10) {
        Chain::Root { ancestors } => ancestors.last().cloned(),
        _ => None,
    };
    (
        root.unwrap_or_else(|| id.to_string()),
        Some(agent),
        hook_child,
    )
}

/// Runs SessionStart for `source` (`startup`, `compact`), each hook's
/// context labelled `SessionStart:<source>` as Claude Code labels it.
fn session_start(hooks: &Runner, cwd: &Path, source: &str) -> Vec<String> {
    hooks
        .run(Event::SessionStart, source, HookContext::new(cwd))
        .additional_context
        .into_iter()
        .map(|c| format!("SessionStart:{source} hook additional context: {c}"))
        .collect()
}

/// Runs SubagentStart for a child agent's runner (`hook_identity`), matched
/// on its agent type: `Ok` with each hook's context, which the child reads
/// as a system reminder as Claude Code briefs a subagent, or `Err` with a
/// `continue: false` hook's `stopReason`.
fn subagent_start(hooks: &Runner, cwd: &Path) -> Result<Vec<String>, String> {
    let agent_type = hooks
        .agent()
        .map(|a| a.agent_type.clone())
        .unwrap_or_default();
    let r = hooks.run(Event::SubagentStart, &agent_type, HookContext::new(cwd));
    if let Some(reason) = hooks.take_halt() {
        return Err(reason);
    }
    Ok(r.additional_context
        .into_iter()
        .map(|c| format!("SubagentStart:{agent_type} hook additional context: {c}"))
        .collect())
}

/// Runs SessionStart (for its `source`, when one is given) and
/// UserPromptSubmit for one prompt: `Ok` with each hook's context, labelled
/// as Claude Code labels it, or `Err` with the hook line the user reads
/// when a UserPromptSubmit hook blocked the prompt, or either event's hook
/// answered `continue: false` (its `stopReason`).
pub(crate) fn prompt_hooks(
    hooks: &Runner,
    cwd: &Path,
    prompt: &str,
    source: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut out = match source {
        Some(source) => session_start(hooks, cwd, source),
        None => Vec::new(),
    };
    let r = hooks.run(
        Event::UserPromptSubmit,
        "",
        HookContext {
            prompt: Some(prompt),
            ..HookContext::new(cwd)
        },
    );
    if let Some(reason) = hooks.take_halt() {
        return Err(reason);
    }
    if let Some(reason) = r.blocked {
        return Err(format!("Blocked by a UserPromptSubmit hook: {reason}"));
    }
    out.extend(
        r.additional_context
            .into_iter()
            .map(|c| format!("UserPromptSubmit hook additional context: {c}")),
    );
    Ok(out)
}

/// A tool call or permission request the mcp bridge parked
/// (`bridge_tool_call`, `bridge_permission_decide`, `docs/omnix.md` 4.16),
/// keyed by `tool_call_id`: the `oneshot::Sender` a bridge HTTP route
/// (`serve.rs`'s two new routes) is blocked reading from, so
/// `resume_bridge_decision` can hand the operator's answer straight back to
/// that still-open request instead of restarting a model turn the way a
/// loop-raised approval's own resume does. Registered by the route *before*
/// it calls into the parking logic (so the `approval.needed` item naming
/// this `tool_call_id` cannot reach `POST .../decisions` before the waiter
/// exists to answer), removed by whichever side settles it first (a real
/// decision, or the route's own ten minute timeout).
pub type BridgeWaiters = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>;

/// The session's hooks and no tool, for `compact_session`: PreCompact and
/// SessionStart `compact` run as the loop runs them.
struct HooksOnly(Option<Runner>);

impl ToolHandler for HooksOnly {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn call(&self, name: &str, _args: &Value) -> ToolOutcome {
        ToolOutcome::Denied(format!("unknown tool `{name}`"))
    }

    fn hooks(&self) -> Option<&Runner> {
        self.0.as_ref()
    }
}

/// `POST /sessions/{id}/compact`: compacts the session's
/// rebuilt transcript out of turn (`run::compact_now`), every item it logs
/// recorded and broadcast as a turn's are. The caller holds the session
/// (`Sessions::hold`). True when a `compaction` item was logged.
pub fn compact_session(
    home: &Path,
    sessions: &Sessions,
    id: &str,
    router: &Arc<Mutex<Router>>,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    prices: &BTreeMap<String, Price>,
    server_cwd: &Path,
) -> anyhow::Result<bool> {
    compact_session_as(
        home, sessions, id, router, providers, prices, server_cwd, "manual", None,
    )
}

/// `compact_session` whose PreCompact and PostCompact hooks read `trigger`:
/// `auto` for the server's idle compaction. `cancel` is
/// that pass's own flag: set, it abandons the summary call and drops its
/// result, and the session's Stop flag is neither read nor cleared (the next
/// turn owns it by then); `None` is the route's pass, under the Stop flag.
#[allow(clippy::too_many_arguments)]
pub fn compact_session_as(
    home: &Path,
    sessions: &Sessions,
    id: &str,
    router: &Arc<Mutex<Router>>,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    prices: &BTreeMap<String, Price>,
    server_cwd: &Path,
    trigger: &'static str,
    cancel: Option<Arc<AtomicBool>>,
) -> anyhow::Result<bool> {
    let dir = home.join("runs").join(id);
    // The last item at the pass's start: the idle pass commits only while no
    // `user` item came after it (`commit_if` below).
    let began = omnix::log::last_seq(&dir);
    let items = read_retried(&dir)?;
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default");
    let (cwd, _) = session_settings(&items, server_cwd);
    let user = user_home();
    let governed = cwd_has_conventions(&cwd, &user);
    let hooks = HooksOnly(governed.then(|| session_runner(home, &cwd, &user, id, None, None)));
    let handler = OnCompact {
        inner: &hooks,
        session_start: governed,
        omnix_home: home,
        cwd: &cwd,
        home: &user,
        id,
        mode: None,
        trigger,
        post: cancel.is_none(),
        child: false,
    };
    let prefix = run::read_prefix(&dir).unwrap_or_default();
    let req = Request {
        messages: rebuild_messages(&items),
        // The system and tools the session's last step sent
        // (`run::read_prefix`): a compaction request carries the
        // conversation's own, or the kept turns' thinking stops verifying.
        system: prefix.0,
        tools: prefix.1,
        cache_key: Some(id.to_string()),
        ..Default::default()
    };
    let mut log = {
        let (sessions, id) = (sessions.clone(), id.to_string());
        RunLog::existing(dir.clone(), id.clone()).with_broadcast_seq(move |kind, data, seq| {
            let _ = sessions.sender(&id).send(LogEvent {
                kind: kind.to_string(),
                data: data.clone(),
                seq,
            });
        })
    };
    // A Stop (`POST .../abort`) ends the pass: a stale one from an earlier
    // turn is cleared first, as a turn's start clears it.
    let pass_flag = cancel.clone();
    let stop = cancel.unwrap_or_else(|| {
        let stop = sessions.stop_flag(id);
        stop.store(false, std::sync::atomic::Ordering::Relaxed);
        stop
    });
    // A copy of the live router, its cooldowns merged back after, as a
    // turn's (`drive`): no lock is held across a provider call.
    let local = router.lock().unwrap().clone();
    // The idle pass writes its `compaction` item and reminders in one batch
    // under the log's writer lock, only while its flag is clear and no
    // `user` item came since it began; the route's pass has no guard.
    let guard = pass_flag.map(|flag| {
        let dir = dir.clone();
        move || {
            !flag.load(std::sync::atomic::Ordering::Relaxed)
                && omnix::log::read(&dir).is_ok_and(|items| {
                    !items
                        .iter()
                        .any(|i| i["item"] == "user" && i["seq"].as_u64().unwrap_or(0) > began)
                })
        }
    });
    let compacted = omnix::providers::with_cancel(Some(stop), || {
        run::compact_now_as(
            &local,
            providers,
            prices,
            capability,
            &req,
            &handler,
            &mut log,
            trigger,
            guard.as_ref().map(|g| g as &dyn Fn() -> bool),
        )
    });
    router.lock().unwrap().cooldown.merge(&local.cooldown);
    // The idle pass's PostCompact fires once its batch is in, never for a
    // compaction its guard dropped; its hook lines are one more guarded
    // batch, so none lands in a turn that has started since. The compaction
    // is in by then: a failure to write those lines is reported as that,
    // never as a failed compaction.
    if let (Ok(true), Some(guard), Some(runner)) = (&compacted, guard.as_ref(), hooks.hooks()) {
        omnix::conventions::post_compact(runner, trigger);
        let notes = runner
            .take_notices()
            .into_iter()
            .map(|message| ("error", json!({"message": message, "hook": true})))
            .collect();
        if let Err(e) = log.commit_if(notes, guard) {
            eprintln!(
                "omnix: {id}: the idle compaction's PostCompact lines were not logged: {e:#}"
            );
        }
    }
    compacted
}

/// Everything a resumed decision needs, mirroring `TurnContext`: the
/// approval and whether it was allowed, plus what `run_turn` already had.
pub struct DecisionContext {
    pub home: PathBuf,
    pub id: String,
    pub tool_call_id: String,
    pub allow: bool,
    pub remember: bool,
    /// What the person told the model with the answer, kept on
    /// the `decision` item and, on a denial, in the call's result.
    pub note: Option<String>,
    /// `plugin:<id>` when a plugin answered through its `Host`, logged as the
    /// `decision` item's `origin`.
    pub decided_by: Option<String>,
    pub router: Arc<Mutex<Router>>,
    pub providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    pub prices: Arc<BTreeMap<String, Price>>,
    pub sessions: Sessions,
    pub server_cwd: PathBuf,
    pub brain_workspace: Option<PathBuf>,
    /// The server's one shared map (`serve.rs` constructs this field from
    /// `ServeState::bridge_waiters`); a loop-raised approval's own resume
    /// path never looks a `tool_call_id` up in it, so this is inert there.
    pub bridge_waiters: BridgeWaiters,
    /// Whether the decided park was a bridge park (`Parked::bridge`), whose
    /// turn's own thread may still drive its CLI.
    pub bridge_park: bool,
    /// The generation `Sessions::resume_parked` started the decision at:
    /// a bridge resume ends the turn against it when no thread drives it.
    pub generation: u64,
}

/// Resumes a parked run: executes the tool directly (an allow bypasses
/// whatever layer parked it, since the decision *is* the answer it was
/// waiting for) or builds an error result (a deny), appends that as the next
/// message, and calls `run::run` again with the same handler so a further
/// tool call in the same turn still goes through it, remembered tools aside.
///
/// An allowed call re-runs through `assemble_tools`' own stack directly,
/// generically, for any tool it offers: the same stack a fresh turn used,
/// minus `Governed` (whose `Rules::decide` is stateless and would only ask
/// about the very call an operator just answered all over again). Two tools
/// need a special case because the stack alone cannot regenerate their
/// state: `remember` commits through `BrainTools::commit_now` since a fresh
/// `BrainTools` never saw the dry run its own proposal made
/// (`find_parked_call`'s doc comment explains why); a `browser_navigate`'s
/// origin is threaded in as `assemble_tools`' `extra_allow_origin` so
/// `BrowserTools`, rebuilt fresh for this request same as `BrainTools`,
/// finds the origin already allowed instead of parking it again.
pub fn resume_turn(ctx: DecisionContext) {
    let DecisionContext {
        home,
        id,
        tool_call_id,
        allow,
        remember,
        note,
        decided_by,
        router,
        providers,
        prices,
        sessions,
        server_cwd,
        brain_workspace,
        bridge_waiters,
        bridge_park,
        generation,
    } = ctx;
    let dir = home.join("runs").join(&id);
    // Retried, then fail closed. A waiting bridge call is answered with the
    // refusal, so its CLI never hangs. Whether the turn ends here is the
    // user's to say, not the waiter's (one the 600 s bridge timeout already
    // removed leaves the CLI running): a turn some thread still drives (a
    // bridge park, its CLI alive) logs why and is told to stop, its own
    // thread writing the `aborted` end; only a turn no thread drives (a
    // loop park, which ended at the park) is ended here.
    let items = match read_retried(&dir) {
        Ok(items) => items,
        Err(e) => {
            let message =
                format!("The session's log could not be read, so the call was refused: {e:#}");
            let waiter = bridge_waiters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&tool_call_id);
            if let Some(tx) = waiter {
                let _ = tx.send(json!({"content": message, "is_error": true,
                    "allow": false, "reason": message}));
            }
            // A loop park's turn ended at the park, though its thread may
            // still be unwinding: only a bridge park's driver writes an end.
            // A bridge park's turn is ended here only while it is still the
            // one this decision resumed and no thread drives it.
            if !bridge_park {
                fail_turn(&dir, &sessions, &id, &[], &[], message);
                return;
            }
            match sessions.resume_state(&id, generation) {
                Some(true) => {
                    record(&dir, &sessions, &id, "error", json!({"message": message}));
                    stop_with_monitors(&sessions, &id);
                }
                // Ended here only when still running: a drive that already
                // ended it (its CLI died) wrote its own end.
                Some(false) if sessions.finish_resume(&id, generation) => {
                    record_failure(&dir, &sessions, &id, &[], &message);
                }
                Some(false) | None => {}
            }
            return;
        }
    };
    let Some((approval_id, name, input)) = find_parked_call(&items, &tool_call_id) else {
        if !bridge_park {
            sessions.finish_turn(&id);
            return;
        }
        // A bridge call the log never parked: its waiter is refused and the
        // turn is ended only when no thread drives it, never under a live
        // driver and its CLI.
        let reason = "the decided call is not parked in the session's log";
        let waiter = bridge_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tool_call_id);
        if let Some(tx) = waiter {
            let _ = tx.send(json!({"content": reason, "is_error": true,
                "allow": false, "reason": reason}));
        }
        sessions.finish_resume(&id, generation);
        return;
    };

    // A `trust` proposal's answer runs the turn it held back.
    if let Some(asked) = trust_park(&items, &tool_call_id) {
        let pending = &asked["turn"];
        let field = |key: &str| pending[key].as_str().map(str::to_string);
        let ctx = TurnContext {
            capability: items
                .first()
                .and_then(|h| h["capability"].as_str())
                .unwrap_or("default")
                .to_string(),
            text: field("text").unwrap_or_default(),
            model: field("model"),
            provider: field("provider"),
            effort: field("effort"),
            mode: field("mode"),
            attachments: pending["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            marks: pending["marks"].clone(),
            home,
            id,
            router,
            providers,
            prices,
            sessions,
            server_cwd,
            brain_workspace,
        };
        resume_trust(&asked, &tool_call_id, allow, note.as_deref(), ctx);
        return;
    }

    // The usage guard's proposal. A No ends the turn here; a Yes
    // goes on from the log through the shared continuation below, with no
    // tool to run.
    let guard = guard_park(&items, &tool_call_id);
    if guard && !allow {
        record(
            &dir,
            &sessions,
            &id,
            "decision",
            decision_item(&tool_call_id, "guard", false, false, None, note.as_deref()),
        );
        record(
            &dir,
            &sessions,
            &id,
            "turn.done",
            json!({"stop": {"type": "other", "reason": "usage_guard"}, "ts": crate::ids::now_string()}),
        );
        sessions.finish_turn(&id);
        return;
    }

    if let Some(kind) = bridge_kind(&items, &tool_call_id) {
        resume_bridge_decision(BridgeResumeArgs {
            home,
            id,
            tool_call_id,
            allow,
            remember,
            note,
            decided_by,
            name,
            input,
            kind,
            sessions,
            server_cwd,
            router,
            providers,
            prices,
            brain_workspace,
            bridge_waiters,
            generation,
        });
        return;
    }

    let (cwd, allow_command) = session_settings(&items, &server_cwd);
    // The turn's recorded agent, its prompt read back by hash; a file that
    // changed or cannot be read refuses the decided call and ends the turn.
    let main = main_agent_with_prompt(&items);
    if let Some(Err(message)) = &main {
        let (.., data) = plain_result(&tool_call_id, &name, message.clone(), true);
        record(&dir, &sessions, &id, "tool.result", data);
        fail_turn(&dir, &sessions, &id, &[], &[], message.clone());
        return;
    }
    let agent = session_agent(&items, &main);
    let prefer = Prefer::of(agent.as_ref());
    let agent = agent.map(|(a, _)| a);
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default")
        .to_string();
    // See the matching comment in `run_turn`: `home` here is still this
    // app's own home (`~/.omnix`) until this line shadows it, needed both
    // for the direct dispatch below and the continuation later.
    let omnix_home = home.clone();
    let home = user_home();

    // An escalation's approval is never remembered, nor one
    // the loop's own guards asked, nor a
    // search of every project, which would then run unasked.
    let remember = remember
        && !omnix::tools::sandbox::escalates(&name, &input)
        && !omnix::conventions::permissions::searches_every_project(&name, &input)
        && !guarded_park(&items, &tool_call_id)
        && !person_park(&items, &tool_call_id)
        && !guard;
    let origin = if name == "browser_navigate" {
        input
            .get("url")
            .and_then(Value::as_str)
            .and_then(url_origin)
    } else {
        None
    };

    record(
        &dir,
        &sessions,
        &id,
        "decision",
        decision_item(
            &tool_call_id,
            &name,
            allow,
            remember,
            decided_by.as_deref().or(origin.as_deref()),
            note.as_deref(),
        ),
    );
    approval_resolved(
        &omnix_home,
        &cwd,
        &dir,
        &sessions,
        &id,
        &items,
        &name,
        &input,
        &tool_call_id,
        allow,
        decided_by.as_deref(),
    );

    let loaded = sessions.instructions(&id, compactions(&items), || {
        load_instructions(&omnix_home, &cwd, &home, &id, compactions(&items))
    });
    // What the decided call brings into view: its PostToolUse context, then
    // any folder CLAUDE.md it reached, as `Governed(Nested(..))` orders them
    // on the loop's own path.
    let mut reminders = Vec::new();
    // What the decided call's PostToolUse shows the user, and its
    // `continue: false`, which ends the turn before the model reads the
    // result.
    let mut hook_lines = Vec::new();
    let mut halt = None;
    let (.., data) = if guard {
        // The guard's proposal has no tool to run, and logs no result.
        plain_result(&tool_call_id, &name, String::new(), false)
    } else if allow {
        if name == "remember" {
            let project = input.get("project").and_then(Value::as_str).unwrap_or("");
            let fact = input.get("fact").and_then(Value::as_str).unwrap_or("");
            match brain_workspace
                .as_deref()
                .map(|ws| brain_tools(&omnix_home, ws))
                .ok_or_else(|| "no `[brain] workspace` is configured for this server".to_string())
                .and_then(|b| b.commit_now(project, fact))
            {
                Ok(v) => plain_result(&tool_call_id, &name, v.to_string(), false),
                Err(reason) => plain_result(&tool_call_id, &name, reason, true),
            }
        } else {
            // This decision's own tool, forced through regardless of the
            // `remember` checkbox (which only controls whether a *future*
            // turn's `remembered_tools`/`remembered_origins` read from the
            // log still finds it, below): the decision itself is the one
            // approval this call needed.
            let mut remembered_now = remembered_tools(&items);
            remembered_now.insert(name.clone());
            let spawner = AppSpawner {
                home: omnix_home.clone(),
                parent_id: id.clone(),
                parent_cwd: cwd.clone(),
                capability: capability.clone(),
                router: router.clone(),
                providers: providers.clone(),
                prices: prices.clone(),
                sessions: sessions.clone(),
                server_cwd: server_cwd.clone(),
                brain_workspace: brain_workspace.clone(),
            };
            let narrow = tool_agent(&items, &main);
            let types = agents::spawnable(offered_agents(&cwd, &home), narrow.as_ref());
            let (tools, _has_conventions) = assemble_tools(
                &cwd,
                &home,
                &id,
                allow_command,
                brain_workspace.as_deref(),
                remembered_now,
                remembered_origins(&items),
                &omnix_home,
                spawner,
                origin.as_deref(),
                // Never `Governed`-wrapped (this function's own doc
                // comment): `Asking`'s real reader-or-remembered gate must
                // run so only the one just-approved call (`remembered_now`
                // above) gets through, not everything.
                false,
                types.clone(),
                // The decided call is this stack's one call: an escalation
                // the user just allowed runs.
                true,
            );
            let tools = Nested::new(
                Narrowed::new(tools, narrow, types).main_thread(main_thread(&items)),
                &cwd,
                &home,
                &sent_files(&items, &loaded.files),
            );
            let outcome = crate::checkpoint::around(&dir, &sessions, &id, &name, &input, || {
                tools.call(&name, &input)
            });
            // PostToolUse for a call run after its approval, outside
            // `Governed` (the decision was its one approval): the context
            // `Governed` would have queued, the tail `Governed::run_allowed`
            // runs for `omnix run --tools`, kept in step with it by hand.
            // The settings' mode: a resumed turn has no override yet.
            let hooks = session_runner(&omnix_home, &cwd, &home, &id, None, None);
            reminders = omnix::conventions::post_tool_use(
                &hooks,
                &cwd,
                &name,
                &input,
                Some(&tool_call_id),
                &outcome,
            );
            reminders.extend(tools.reminders());
            hook_lines = hooks.take_notices();
            halt = hooks.take_halt();
            match outcome {
                ToolOutcome::Ok(v) => ok_result(&tool_call_id, &name, &v),
                ToolOutcome::Denied(reason) | ToolOutcome::Crashed(reason) => {
                    plain_result(&tool_call_id, &name, reason, true)
                }
                ToolOutcome::Proposed(_) => plain_result(
                    &tool_call_id,
                    &name,
                    "the tool asked for another decision on resume, which is not supported yet"
                        .to_string(),
                    true,
                ),
            }
        }
    } else {
        // The person's No is a refusal before the
        // call ran, Claude Code's PermissionDenied.
        let hooks = session_runner(&omnix_home, &cwd, &home, &id, None, None);
        let content = omnix::conventions::permission_denied(
            &hooks,
            &cwd,
            &name,
            &input,
            Some(&tool_call_id),
            denied_content(&approval_id, note.as_deref()),
        );
        hook_lines = hooks.take_notices();
        plain_result(&tool_call_id, &name, content, true)
    };
    if !guard {
        record(&dir, &sessions, &id, "tool.result", data);
    }

    record_reminders(&dir, &sessions, &id, &reminders);
    record_hook_lines(&dir, &sessions, &id, &hook_lines);
    if let Some(reason) = halt {
        record_hook_lines(&dir, &sessions, &id, &[reason]);
        record(
            &dir,
            &sessions,
            &id,
            "turn.done",
            json!({"stop": {"type": "other", "reason": "hook"}, "ts": crate::ids::now_string()}),
        );
        sessions.finish_turn(&id);
        return;
    }
    // Rebuilt from the log, so the decided result joins the batch's earlier
    // results ahead of any reminder the batch logged before it parked; a
    // log that cannot be read ends the turn rather than run it on nothing.
    let items = match read_retried(&dir) {
        Ok(items) => items,
        Err(e) => {
            fail_turn(
                &dir,
                &sessions,
                &id,
                &[],
                &[],
                format!("The session's log could not be read: {e:#}"),
            );
            return;
        }
    };
    let mut messages = rebuild_messages(&items);
    // A guard resume continues the cut run, it never re-posts the person's
    // text: a CLI that already wrote a file or made a commit would do it
    // again. Where the log ends on results, the CLI provider words the
    // continuation itself.
    if guard
        && !messages.last().is_some_and(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
        })
    {
        messages.push(Message {
            role: Role::User,
            content: vec![Block::Text {
                text: omnix::providers::claude_code::GUARD_CONTINUE.to_string(),
            }],
        });
    }

    let mut remembered = remembered_tools(&items);
    if allow && remember {
        remembered.insert(name);
    }
    let mut origins = remembered_origins(&items);
    if allow
        && remember
        && let Some(o) = &origin
    {
        origins.insert(o.clone());
    }
    let stop = sessions.stop_flag(&id);
    let spawner = AppSpawner {
        home: omnix_home.clone(),
        parent_id: id.clone(),
        parent_cwd: cwd.clone(),
        capability: capability.clone(),
        router: router.clone(),
        providers: providers.clone(),
        prices: prices.clone(),
        sessions: sessions.clone(),
        server_cwd: server_cwd.clone(),
        brain_workspace: brain_workspace.clone(),
    };

    // The resumed half runs on the turn's own pin (model, provider, effort
    // and mode), kept by the session across the park, so a pinned turn on
    // a plan and API route never finishes on the other provider.
    let pin = sessions.turn_pin(&id);
    configure_claude_code(
        &providers,
        &id,
        &cwd,
        &home,
        pin.mode.as_deref(),
        &loaded,
        &items,
        &main,
    );
    configure_codex(
        &providers,
        &id,
        &cwd,
        &home,
        pin.mode.as_deref(),
        sessions.sandbox_policy(&id, &cwd).mode.as_str(),
    );

    let is_agent = items
        .iter()
        .any(|i| i["item"] == "session" && i["data"]["kind"] == "agent");
    let idle = IdleWatch {
        omnix_home: omnix_home.clone(),
        cwd: cwd.clone(),
        home: home.clone(),
        id: id.clone(),
        sessions: sessions.clone(),
        mode: pin.mode.clone(),
        is_agent,
    };
    // This thread drives the resumed turn until `drive` returns.
    let driving = sessions.driving(&id);
    let next = with_session_handler(
        Caller::Loop {
            sent: &sent_files(&items, &loaded.files),
            // As `run_turn` decides it: the CLI runs SessionStart itself.
            session_start: !is_agent
                && !cli_only(
                    &router.lock().unwrap(),
                    &providers,
                    &capability,
                    pin.model.as_deref(),
                    pin.provider.as_deref(),
                    pin.effort.as_deref(),
                ),
        },
        &cwd,
        &home,
        &id,
        allow_command,
        brain_workspace.as_deref(),
        remembered,
        origins,
        &omnix_home,
        spawner,
        pin.mode.as_deref(),
        tool_agent(&items, &main).as_ref(),
        main_thread(&items),
        |handler| {
            drive(
                &dir,
                &id,
                &capability,
                agent_system(
                    with_mcp_instructions(loaded.text, &sessions.mcp().instructions(&id)),
                    agent.as_ref(),
                ),
                messages,
                handler,
                &router,
                &providers,
                &prices,
                &sessions,
                stop,
                // The turn's own pin (`docs/omnix.md` 4.10): a
                // decision repins nothing, the resumed half keeps the pin.
                pin.model.clone(),
                pin.provider.clone(),
                pin.effort.clone(),
                pin.mode.clone(),
                // A typed child's preferences are its session's, not a pin.
                prefer,
            )
        },
    );
    // Held into a chained steer's `run_turns`, which takes its own mark
    // before this one drops, so the session never reads undriven between.
    if let Some(next) = next {
        // The resumed run itself never repins, but a steer it left over is
        // a turn of its own, run on the pins its turn was posted with.
        let pin = sessions.turn_pin(&id);
        run_turns(
            TurnContext {
                home: omnix_home,
                id,
                capability,
                marks: next.marks(),
                text: next.text,
                router,
                providers,
                prices,
                sessions,
                server_cwd,
                brain_workspace,
                model: pin.model,
                provider: pin.provider,
                effort: pin.effort,
                mode: pin.mode,
                attachments: Vec::new(),
            },
            true,
        );
        drop(driving);
    } else {
        drop(driving);
        idle.start();
    }
}

/// The last `approval.needed` item's own `bridge`/`bridge_kind` marker for
/// `tool_call_id`, if it was raised by `bridge_tool_call` or
/// `bridge_permission_decide` rather than by `run.rs`'s own loop: `"tool"`
/// for an Omnix tool call the CLI's own MCP client proposed,
/// `"permission"` for the CLI's own native tool, asked through `approve`.
/// `None` for a loop-raised approval, which carries no such marker.
fn bridge_kind(items: &[Value], tool_call_id: &str) -> Option<String> {
    items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .filter(|i| i["data"]["bridge"] == true)
        .map(|i| {
            i["data"]["bridge_kind"]
                .as_str()
                .unwrap_or("tool")
                .to_string()
        })
}

/// Everything `bridge_tool_call` and `bridge_permission_decide` need: the
/// same bundle `TurnContext` carries, minus the text a fresh turn starts
/// with, since neither ever starts one: both act on an already-running
/// session (`docs/omnix.md` 4.16: the session's own
/// `run_turn` thread is still blocked reading the `claude` child's stdout
/// for the whole outer turn while these run).
pub struct BridgeToolContext {
    pub home: PathBuf,
    pub id: String,
    pub router: Arc<Mutex<Router>>,
    pub providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    pub prices: Arc<BTreeMap<String, Price>>,
    pub sessions: Sessions,
    pub server_cwd: PathBuf,
    pub brain_workspace: Option<PathBuf>,
}

pub enum BridgeCallOutcome {
    Done { content: String, is_error: bool },
    Parked,
}

pub enum BridgePermissionOutcome {
    Allow,
    Deny(String),
    Parked,
}

/// A direct `tools/call` from the CLI's own MCP client (`omnix mcp`,
/// `docs/omnix.md` 4.16), forwarded here by `serve.rs`'s `POST
/// /sessions/{id}/tool`: executes against a freshly assembled handler the
/// same stack a fresh turn or a loop's own resumed decision uses, and parks
/// through the same `approval.needed`/`Sessions::park` machinery when the
/// call needs one, marked `"bridge": true`, `"bridge_kind": "tool"` so
/// `resume_turn` answers through `bridge_waiters` instead of restarting the
/// model loop the way a loop-raised approval's own resume does.
/// `tool_call_id` is generated by the caller (`serve.rs`), not here, so its
/// waiter can be registered in `bridge_waiters` before this call can
/// possibly park it; otherwise a decision landing between this call
/// returning `Parked` and the caller registering its waiter would have
/// nobody to answer.
pub fn bridge_tool_call(
    ctx: &BridgeToolContext,
    tool_call_id: &str,
    name: &str,
    input: &Value,
) -> BridgeCallOutcome {
    let dir = ctx.home.join("runs").join(&ctx.id);
    // Never read as empty: an empty log has no agent file and no cut.
    let items = match read_retried(&dir) {
        Ok(items) => items,
        Err(e) => {
            return BridgeCallOutcome::Done {
                content: format!(
                    "The session's log could not be read, so the call was refused: {e:#}"
                ),
                is_error: true,
            };
        }
    };
    let (cwd, allow_command) = session_settings(&items, &ctx.server_cwd);
    let agent = tool_agent(&items, &main_agent(&items));
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default")
        .to_string();
    let remembered = remembered_tools(&items);
    let origins = remembered_origins(&items);
    let omnix_home = ctx.home.clone();
    let home = user_home();
    let spawner = AppSpawner {
        home: omnix_home.clone(),
        parent_id: ctx.id.clone(),
        parent_cwd: cwd.clone(),
        capability,
        router: ctx.router.clone(),
        providers: ctx.providers.clone(),
        prices: ctx.prices.clone(),
        sessions: ctx.sessions.clone(),
        server_cwd: ctx.server_cwd.clone(),
        brain_workspace: ctx.brain_workspace.clone(),
    };
    record(
        &dir,
        &ctx.sessions,
        &ctx.id,
        "tool.call",
        json!({"id": tool_call_id, "name": name, "input": input}),
    );
    // No `Nested`: the CLI loads nested CLAUDE.md files itself. A
    // PostToolUse hook matched under the Claude Code name (`Bash` for
    // `run_command`) rides back inside the result; one whose matcher also
    // takes `mcp__omnix__<name>` already ran in the CLI and is skipped
    // (`session_hooks`).
    // A park's input is the call `Governed` parked on, a PreToolUse hook's
    // `updatedInput` applied (`model::take_parked`, read on this thread as
    // the own loop reads it), so the card shows and an allow runs that call.
    let (outcome, reminders, lines, halt, parked) = with_session_handler(
        Caller::Bridge(name),
        &cwd,
        &home,
        &ctx.id,
        allow_command,
        ctx.brain_workspace.as_deref(),
        remembered,
        origins,
        &omnix_home,
        spawner,
        None,
        agent.as_ref(),
        main_thread(&items),
        |handler| {
            let site = omnix::model::CallSite {
                index: 0,
                id: tool_call_id.to_string(),
            };
            let outcome = omnix::model::with_call_site(site, || handler.call(name, input));
            let parked = omnix::model::take_parked().map(|p| p.input);
            let hooks = handler.hooks();
            let lines = hooks.map(|h| h.take_notices()).unwrap_or_default();
            let halt = hooks.and_then(|h| h.take_halt());
            (outcome, handler.reminders(), lines, halt, parked)
        },
    );
    record_hook_lines(&dir, &ctx.sessions, &ctx.id, &lines);
    // A hook's `continue: false` on a bridged call stops the CLI's turn, as
    // Claude Code stops after it: the user reads the `stopReason`.
    if let Some(reason) = halt {
        record_hook_lines(&dir, &ctx.sessions, &ctx.id, &[reason]);
        stop_with_monitors(&ctx.sessions, &ctx.id);
    }
    match outcome {
        ToolOutcome::Ok(v) => {
            let (content, is_error, data) = ok_result(tool_call_id, name, &v);
            record(&dir, &ctx.sessions, &ctx.id, "tool.result", data);
            record_reminders(&dir, &ctx.sessions, &ctx.id, &reminders);
            BridgeCallOutcome::Done {
                content: with_reminders(content, &reminders),
                is_error,
            }
        }
        ToolOutcome::Denied(reason) | ToolOutcome::Crashed(reason) => {
            let (content, is_error, data) = plain_result(tool_call_id, name, reason, true);
            record(&dir, &ctx.sessions, &ctx.id, "tool.result", data);
            record_reminders(&dir, &ctx.sessions, &ctx.id, &reminders);
            BridgeCallOutcome::Done {
                content: with_reminders(content, &reminders),
                is_error,
            }
        }
        ToolOutcome::Proposed(approval_id) => {
            record(
                &dir,
                &ctx.sessions,
                &ctx.id,
                "approval.needed",
                json!({
                    "approval_id": approval_id,
                    "tool_call_id": tool_call_id,
                    "name": name,
                    "input": parked.as_ref().unwrap_or(input),
                    "bridge": true,
                    "bridge_kind": "tool",
                }),
            );
            let hooks = session_runner(&omnix_home, &cwd, &home, &ctx.id, None, None);
            // Parked before the Notification hook runs: the park pauses
            // the CLI's silence clock (`serve.rs`'s `stall`), and the
            // hook's time is the user's wait, never the CLI's silence.
            if !ctx.sessions.park_bridge(&ctx.id, tool_call_id) {
                return BridgeCallOutcome::Done {
                    content: "the session was deleted".to_string(),
                    is_error: true,
                };
            }
            notify_parked(&hooks, &dir, &ctx.sessions, &ctx.id, tool_call_id);
            if stopped_before_park(ctx, tool_call_id) {
                return BridgeCallOutcome::Done {
                    content: "aborted".to_string(),
                    is_error: true,
                };
            }
            BridgeCallOutcome::Parked
        }
    }
}

/// The session `ctx.id`'s spawner, the one its own loop's
/// `spawn_agent` uses.
#[cfg(feature = "mods")]
fn mod_spawner(ctx: &BridgeToolContext, items: &[Value], cwd: &Path) -> AppSpawner {
    AppSpawner {
        home: ctx.home.clone(),
        parent_id: ctx.id.clone(),
        parent_cwd: cwd.to_path_buf(),
        capability: items
            .first()
            .and_then(|h| h["capability"].as_str())
            .unwrap_or("default")
            .to_string(),
        router: ctx.router.clone(),
        providers: ctx.providers.clone(),
        prices: ctx.prices.clone(),
        sessions: ctx.sessions.clone(),
        server_cwd: ctx.server_cwd.clone(),
        brain_workspace: ctx.brain_workspace.clone(),
    }
}

/// `f` over the handler the session's own loop calls tools
/// through (the same gate, hooks and mods), outside any turn.
#[cfg(feature = "mods")]
fn with_mod_handler<R>(
    ctx: &BridgeToolContext,
    f: impl FnOnce(&dyn ToolHandler, &Path) -> R,
) -> Result<R, String> {
    let dir = ctx.home.join("runs").join(&ctx.id);
    let items =
        read_retried(&dir).map_err(|e| format!("the session's log could not be read: {e:#}"))?;
    let (cwd, allow_command) = session_settings(&items, &ctx.server_cwd);
    let agent = tool_agent(&items, &main_agent(&items));
    let spawner = mod_spawner(ctx, &items, &cwd);
    let (out, lines) = with_session_handler(
        Caller::Loop {
            sent: &[],
            session_start: false,
        },
        &cwd,
        &user_home(),
        &ctx.id,
        allow_command,
        ctx.brain_workspace.as_deref(),
        remembered_tools(&items),
        remembered_origins(&items),
        &ctx.home,
        spawner,
        None,
        agent.as_ref(),
        main_thread(&items),
        |handler| {
            let out = f(handler, &cwd);
            let lines = handler
                .hooks()
                .map(|h| h.take_notices())
                .unwrap_or_default();
            (out, lines)
        },
    );
    record_hook_lines(&dir, &ctx.sessions, &ctx.id, &lines);
    Ok(out)
}

/// `$.tool.call`'s core. The call runs through the session's
/// own gate (every mod's `tool.call` hook but the caller's, `PreToolUse`,
/// the rules, the tool, `PostToolUse`) and answers Claude Code's `{ref,
/// result, text, isError}`; it is not written to the transcript. A call the
/// person would have to decide rejects: a mod's call raises no card.
#[cfg(feature = "mods")]
pub(crate) fn mod_tool_call(ctx: &BridgeToolContext, input: &Value) -> Result<Value, String> {
    let (name, args) = omnix::mods::tools::omnix_call(input)?;
    let id = format!("mod-{}", crate::ids::new_run_id());
    with_mod_handler(ctx, |handler, cwd| {
        if !handler.specs().iter().any(|s| s.name == name) {
            return Err(format!("$.tool.call: {name} is not a tool of this session"));
        }
        let site = omnix::model::CallSite {
            index: 0,
            id: id.clone(),
        };
        let outcome = omnix::model::with_call_site(site, || handler.call(&name, &args));
        let _ = omnix::model::take_parked();
        match outcome {
            ToolOutcome::Proposed(_) => Err(format!(
                "$.tool.call: {name} needs the person's decision, and a mod's call raises no permission card"
            )),
            ToolOutcome::Denied(reason) => {
                Ok(json!({"ref": id, "result": null, "text": reason, "isError": true}))
            }
            other => Ok(omnix::mods::tools::result_of(&name, &other, &id, cwd)),
        }
    })?
}

/// `$.tool.list`, the session's tools in Claude Code's names.
#[cfg(feature = "mods")]
pub(crate) fn mod_tool_list(ctx: &BridgeToolContext) -> Result<Value, String> {
    with_mod_handler(ctx, |handler, _| {
        let tools: Vec<Value> = handler
            .specs()
            .iter()
            .map(|s| {
                json!({
                    "name": omnix::conventions::permissions::claude_name(&s.name),
                    "description": s.description,
                })
            })
            .collect();
        json!(tools)
    })
}

/// `$.agent.spawn`'s core, a background child of the session
/// through its own spawner (every mod's `agent.spawn` hook but the
/// caller's first): `{model, agentId}` once it starts.
#[cfg(feature = "mods")]
pub(crate) fn mod_agent_spawn(ctx: &BridgeToolContext, e: &Value) -> Result<Value, String> {
    let dir = ctx.home.join("runs").join(&ctx.id);
    let items =
        read_retried(&dir).map_err(|e| format!("the session's log could not be read: {e:#}"))?;
    let (cwd, _) = session_settings(&items, &ctx.server_cwd);
    let prompt = e["prompt"].as_str().ok_or("$.agent.spawn needs a prompt")?;
    // Resolved against the list the tool resolves against: the session's
    // own agent's limit and every mod's `agent.offer` hide apply.
    let link = mods_link(&ctx.home, &cwd, &ctx.id);
    let types = steerable_types(&items, &cwd, link.as_ref());
    let agent = match e["subagentType"].as_str() {
        None => None,
        Some(kind) => agents::resolve(&types, &json!({"subagent_type": kind}))
            .map_err(|_| format!("$.agent.spawn: no agent type {kind} is offered here"))?
            .cloned(),
    };
    // As the tool decides it (`tools::spawn::isolation_for`), refusing any
    // value but `worktree`; the call's `cwd` only where it lands inside the
    // session's folder, as `$.process.run`'s is.
    let asked = omnix::tools::spawn::isolation_asked(e.get("isolation"))
        .map_err(|r| format!("$.agent.spawn: {r}"))?;
    let isolation = omnix::tools::spawn::isolation_for(asked, agent.as_ref());
    let child_cwd = match e["cwd"].as_str() {
        None => None,
        Some(c) => Some(spawn_cwd(&cwd, c).map_err(|r| format!("$.agent.spawn: {r}"))?),
    };
    let spawner = mod_spawner(ctx, &items, &cwd);
    let outcome = spawner.spawn(SpawnRequest {
        task: prompt,
        description: e["description"].as_str(),
        capability: None,
        cwd: child_cwd.as_deref(),
        background: true,
        agent: agent.as_ref(),
        isolation,
        output_schema: None,
    })?;
    // The model the child runs: its agent's, else the one it inherits.
    let model = agent
        .as_ref()
        .and_then(|a| a.model.clone())
        .filter(|m| m != "inherit")
        .or_else(|| inherited_model(&items));
    Ok(json!({"model": model, "agentId": outcome.child_id}))
}

/// `$.agent.list`, the children the session spawned.
#[cfg(feature = "mods")]
pub(crate) fn mod_agent_list(ctx: &BridgeToolContext) -> Value {
    let rows: Vec<Value> = ctx
        .sessions
        .list_ids()
        .into_iter()
        .filter_map(|child| {
            let header = log::read_session(&ctx.home.join("runs").join(&child))
                .ok()
                .flatten()?;
            (header["parent"].as_str() == Some(ctx.id.as_str())).then(|| {
                let state = if ctx.sessions.is_running(&child) {
                    "running"
                } else if ctx.sessions.parked(&child).is_some() {
                    "waiting"
                } else {
                    "idle"
                };
                json!({
                    "id": child,
                    "description": header["title"].as_str().unwrap_or_default(),
                    "subagentType": header["agent"].as_str().unwrap_or(agents::GENERAL_PURPOSE),
                    "state": state,
                })
            })
        })
        .collect();
    json!(rows)
}

/// The CLI's own `--permission-prompt-tool` consult (`omnix mcp`'s
/// `approve`, forwarded by `serve.rs`'s `POST /sessions/{id}/permission`):
/// reached only when this session's mode is `"default"`, since every other
/// mode maps the CLI to a permission mode that decides on its own without
/// calling the prompt tool (`claude_code.rs`'s `map_permission_mode`).
/// Applies the same `Rules::decide` a Governed Omnix tool call already
/// uses, so a rule written once (`Bash(rm *)`, `Edit`) reads the same for
/// both harnesses; an `Ask` with no matching `remember: true` decision yet
/// parks the same way `bridge_tool_call` does, marked `"bridge_kind":
/// "permission"` so `resume_bridge_decision` answers with `{"allow": ..}`
/// instead of re-running a tool that was never an Omnix one to begin with.
pub fn bridge_permission_decide(
    ctx: &BridgeToolContext,
    tool_call_id: &str,
    tool: &str,
    input: &Value,
) -> BridgePermissionOutcome {
    let dir = ctx.home.join("runs").join(&ctx.id);
    let items = match read_retried(&dir) {
        Ok(items) => items,
        Err(e) => {
            return BridgePermissionOutcome::Deny(format!(
                "The session's log could not be read, so the call was refused: {e:#}"
            ));
        }
    };
    // The second gate a native CLI tool meets: whatever the cut or the cap
    // refuses is refused here too, so an MCP server the CLI was not told to
    // drop (`CliCut`) still never runs past a permission request.
    let main = main_agent(&items);
    if let Some(cut) = tool_agent(&items, &main)
        && !cut.allows_tool(tool, main_thread(&items))
    {
        return BridgePermissionOutcome::Deny(format!(
            "`{tool}` is outside this session's tools: its agent file and tool_scope do not allow it"
        ));
    }
    let (cwd, _allow_command) = session_settings(&items, &ctx.server_cwd);
    let home = user_home();
    let loaded = settings::load(&cwd, &home);
    let rules = Rules::from_settings(&loaded.permissions);
    match rules.decide(tool, input, &cwd) {
        Decision::Allow => BridgePermissionOutcome::Allow,
        Decision::Deny(reason) => BridgePermissionOutcome::Deny(reason),
        Decision::Ask(_) => {
            // A remembered allow is no answer under a refused settings
            // file: the call parks like every other.
            let remembered = remembered_tools(&items);
            if remembered.contains(tool) && !rules.refused() {
                return BridgePermissionOutcome::Allow;
            }
            let approval_id = crate::ids::new_run_id();
            record(
                &dir,
                &ctx.sessions,
                &ctx.id,
                "approval.needed",
                json!({
                    "approval_id": approval_id,
                    "tool_call_id": tool_call_id,
                    "name": tool,
                    "input": input,
                    "bridge": true,
                    "bridge_kind": "permission",
                }),
            );
            let hooks = session_runner(&ctx.home, &cwd, &home, &ctx.id, None, None);
            // Parked first, as for a bridge tool call above.
            if !ctx.sessions.park_bridge(&ctx.id, tool_call_id) {
                return BridgePermissionOutcome::Deny("the session was deleted".to_string());
            }
            notify_parked(&hooks, &dir, &ctx.sessions, &ctx.id, tool_call_id);
            if stopped_before_park(ctx, tool_call_id) {
                return BridgePermissionOutcome::Deny("aborted".to_string());
            }
            BridgePermissionOutcome::Parked
        }
    }
}

/// Whether a Stop landed before this bridge call parked, when `POST
/// .../abort` found nothing to take: the park is taken back and
/// closed, and the caller answers its own request, as the abort route
/// answers a waiter.
fn stopped_before_park(ctx: &BridgeToolContext, tool_call_id: &str) -> bool {
    let stopped = ctx
        .sessions
        .stop_flag(&ctx.id)
        .load(std::sync::atomic::Ordering::Relaxed)
        && ctx
            .sessions
            .take_parked(&ctx.id, Some(tool_call_id))
            .is_some();
    if stopped {
        let dir = ctx.home.join("runs").join(&ctx.id);
        close_bridge_park(&dir, &ctx.sessions, &ctx.id, tool_call_id);
    }
    stopped
}

/// Everything `resume_bridge_decision` needs, gathered so its own signature
/// stays short.
struct BridgeResumeArgs {
    home: PathBuf,
    id: String,
    tool_call_id: String,
    allow: bool,
    remember: bool,
    note: Option<String>,
    decided_by: Option<String>,
    name: String,
    input: Value,
    kind: String,
    sessions: Sessions,
    server_cwd: PathBuf,
    router: Arc<Mutex<Router>>,
    providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
    prices: Arc<BTreeMap<String, Price>>,
    brain_workspace: Option<PathBuf>,
    bridge_waiters: BridgeWaiters,
    generation: u64,
}

/// Where a bridge-raised approval resumes instead of `resume_turn`'s own
/// tail: records the `decision` item, then either answers a `"permission"`
/// kind directly (allow/deny, no tool to run: the CLI's own native tool
/// runs it, not Omnix) or re-executes a `"tool"` kind's Omnix tool call now
/// that the operator allowed it (the same direct dispatch `bridge_tool_call`
/// used the first time, `remembered` seeded with this call's own name so a
/// tool needing no further decision of its own does not park again calling
/// itself). Delivers the outcome through `bridge_waiters` to the HTTP
/// request still blocked on it, then returns without touching `running`:
/// the CLI's own subprocess, not `run.rs`'s loop, is what the operator's
/// answer lets continue, and that subprocess's own `run_turn` thread is what
/// finishes this turn once the CLI itself exits.
fn resume_bridge_decision(args: BridgeResumeArgs) {
    let BridgeResumeArgs {
        home,
        id,
        tool_call_id,
        allow,
        remember,
        note,
        decided_by,
        name,
        input,
        kind,
        sessions,
        server_cwd,
        router,
        providers,
        prices,
        brain_workspace,
        bridge_waiters,
        generation,
    } = args;
    let dir = home.join("runs").join(&id);
    // An escalation's approval is never remembered, nor a
    // search of every project.
    let remember = remember
        && !omnix::tools::sandbox::escalates(&name, &input)
        && !omnix::conventions::permissions::searches_every_project(&name, &input);
    record(
        &dir,
        &sessions,
        &id,
        "decision",
        decision_item(
            &tool_call_id,
            &name,
            allow,
            remember,
            decided_by.as_deref(),
            note.as_deref(),
        ),
    );
    // Read once, retried, never as empty: a log that cannot be read turns
    // the decision into a refusal, since its cut cannot be known.
    let read = read_retried(&dir);
    if let Ok(items) = &read {
        let (cwd, _) = session_settings(items, &server_cwd);
        approval_resolved(
            &home,
            &cwd,
            &dir,
            &sessions,
            &id,
            items,
            &name,
            &input,
            &tool_call_id,
            allow,
            decided_by.as_deref(),
        );
    }
    let (allow, denied_msg) = match &read {
        Ok(_) => (allow, denied_content(&tool_call_id, note.as_deref())),
        Err(e) => (
            false,
            format!("The session's log could not be read, so the call was refused: {e:#}"),
        ),
    };
    // The person's No on a bridge park is Claude
    // Code's PermissionDenied, as on the loop's own card.
    let denied_msg = match &read {
        Ok(items) if !allow => {
            let (cwd, _) = session_settings(items, &server_cwd);
            let hooks = session_runner(&home, &cwd, &user_home(), &id, None, None);
            let message = omnix::conventions::permission_denied(
                &hooks,
                &cwd,
                &name,
                &input,
                Some(&tool_call_id),
                denied_msg,
            );
            record_hook_lines(&dir, &sessions, &id, &hooks.take_notices());
            message
        }
        _ => denied_msg,
    };

    let outcome = if kind == "permission" {
        if allow {
            json!({"allow": true})
        } else {
            json!({"allow": false, "reason": denied_msg})
        }
    } else if !allow {
        record(
            &dir,
            &sessions,
            &id,
            "tool.result",
            json!({"id": tool_call_id, "name": name, "is_error": true, "content": &denied_msg}),
        );
        json!({"content": denied_msg, "is_error": true})
    } else {
        let omnix_home = home.clone();
        let user_home_dir = user_home();
        let items_now = read.unwrap_or_default();
        let (cwd, allow_command) = session_settings(&items_now, &server_cwd);
        let capability = items_now
            .first()
            .and_then(|h| h["capability"].as_str())
            .unwrap_or("default")
            .to_string();
        let mut remembered_now = remembered_tools(&items_now);
        remembered_now.insert(name.clone());
        let spawner = AppSpawner {
            home: omnix_home.clone(),
            parent_id: id.clone(),
            parent_cwd: cwd.clone(),
            capability,
            router: router.clone(),
            providers: providers.clone(),
            prices: prices.clone(),
            sessions: sessions.clone(),
            server_cwd: server_cwd.clone(),
            brain_workspace: brain_workspace.clone(),
        };
        // Direct dispatch through `assemble_tools`, never `with_session_handler`'s
        // `Governed` wrapper: this call's own decision, just recorded above, is
        // the one approval it needed. `Governed::call` re-runs `Rules::decide`
        // from scratch on every call with no memory of a prior decision, so
        // routing this allowed call back through it asked the operator a
        // second time for the same call under a rule that does not know
        // `remembered_now` exists, and turned that second `Proposed` into a
        // hard error (`docs/omnix.md` 4.16: one decision
        // per call, not two). `resume_turn`'s own allow branch already takes
        // this same shortcut for a loop-raised approval, for the same reason.
        let narrow = tool_agent(&items_now, &main_agent(&items_now));
        let types = agents::spawnable(offered_agents(&cwd, &user_home_dir), narrow.as_ref());
        let (tools, _has_conventions) = assemble_tools(
            &cwd,
            &user_home_dir,
            &id,
            allow_command,
            brain_workspace.as_deref(),
            remembered_now,
            remembered_origins(&items_now),
            &omnix_home,
            spawner,
            None,
            // Never `Governed`-wrapped, same reason as `resume_turn`'s own
            // call above: `remembered_now` is what lets this one call
            // through, and `Asking`'s real gate must stay live to do it.
            false,
            types.clone(),
            true,
        );
        let tools = Narrowed::new(tools, narrow, types).main_thread(main_thread(&items_now));
        let tool_outcome = crate::checkpoint::around(&dir, &sessions, &id, &name, &input, || {
            tools.call(&name, &input)
        });
        // The same PostToolUse, less the groups the CLI already ran: the
        // tail `Governed::run_allowed` runs, kept in step with it by hand.
        let hooks = session_runner(&omnix_home, &cwd, &user_home_dir, &id, None, Some(&name));
        let reminders = omnix::conventions::post_tool_use(
            &hooks,
            &cwd,
            &name,
            &input,
            Some(&tool_call_id),
            &tool_outcome,
        );
        record_hook_lines(&dir, &sessions, &id, &hooks.take_notices());
        if let Some(reason) = hooks.take_halt() {
            record_hook_lines(&dir, &sessions, &id, &[reason]);
            stop_with_monitors(&sessions, &id);
        }
        let (content, is_error, data) = match tool_outcome {
            ToolOutcome::Ok(v) => ok_result(&tool_call_id, &name, &v),
            ToolOutcome::Denied(reason) | ToolOutcome::Crashed(reason) => {
                plain_result(&tool_call_id, &name, reason, true)
            }
            ToolOutcome::Proposed(_) => plain_result(
                &tool_call_id,
                &name,
                "the tool asked for another decision on resume, which is not supported yet"
                    .to_string(),
                true,
            ),
        };
        record(&dir, &sessions, &id, "tool.result", data);
        record_reminders(&dir, &sessions, &id, &reminders);
        json!({"content": with_reminders(content, &reminders), "is_error": is_error})
    };

    if let Some(tx) = bridge_waiters
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&tool_call_id)
    {
        let _ = tx.send(outcome);
    }
    // A CLI that ended while this decision ran leaves no thread to end the
    // turn the decision started: end it here, unless a newer one began.
    sessions.finish_resume(&id, generation);
}

/// The candidate `model` names on `capability`'s route (or `default`'s, the
/// same fallback `Router::pick` uses), or the route's first candidate when
/// `model` is `None` (an `effort` with no `model`), which on a typed
/// child's route, reordered by `Prefer::apply`, is its hinted one: `None`
/// when the route has no candidates at all, which `drive`'s caller cannot
/// actually reach once `serve.rs` has validated a named `model` up front,
/// but is still handled here rather than panicking on an empty route.
pub(crate) fn pinned_candidate(
    router: &Router,
    capability: &str,
    model: Option<&str>,
    provider: Option<&str>,
) -> Option<Candidate> {
    let route = router
        .routes
        .get(capability)
        .or_else(|| router.routes.get("default"))?;
    let of_provider = |c: &&Candidate| provider.is_none_or(|p| c.provider == p);
    match model {
        Some(m) => route
            .candidates
            .iter()
            .filter(of_provider)
            .find(|c| c.model == m)
            .cloned()
            .or_else(|| catalog_candidate(route, m, provider)),
        None => route.candidates.iter().find(of_provider).cloned(),
    }
}

/// A catalog model that is no candidate runs on the route's
/// first candidate of a provider whose catalog offers it, keeping that
/// candidate's effort only when the model takes it. `serve.rs` already
/// checked the model against the catalog, the local server's cached list
/// included, so a model no static catalog names is a local one.
fn catalog_candidate(
    route: &omnix::router::Route,
    model: &str,
    provider: Option<&str>,
) -> Option<Candidate> {
    use omnix::providers::catalog;
    let mut of_provider = route
        .candidates
        .iter()
        .filter(|c| provider.is_none_or(|p| c.provider == p));
    let (base, efforts) = of_provider
        .clone()
        .find_map(|c| catalog::efforts(&c.provider, model, &[]).map(|e| (c, e)))
        .or_else(|| {
            of_provider
                .find(|c| c.provider == "local")
                .map(|c| (c, Vec::new()))
        })?;
    let mut c = base.clone();
    c.model = model.to_string();
    c.effort = c.effort.filter(|e| efforts.contains(e));
    Some(c)
}

/// The tail both a fresh turn and a resumed decision share: build the
/// request, stream through a sink that fans text and reasoning live, run
/// the loop, and record `route`, the aggregate `usage` and `turn.done` (or
/// leave the session parked for `RunStatus::Parked`, which `run.rs` has
/// already logged and broadcast as `approval.needed` through `RunLog`'s own
/// callback). Returns a steer that came too late for this turn, which the
/// caller runs as the next one; `None` once the session stopped running.
/// A run every candidate's limit failed waits for the
/// soonest reset, opted in (`limit_until`, `wait_for_reset`), and goes on
/// from its log, at most `MAX_LIMIT_WAITS` times.
#[allow(clippy::too_many_arguments)]
fn drive(
    dir: &Path,
    id: &str,
    capability: &str,
    system: String,
    messages: Vec<Message>,
    handler: &dyn ToolHandler,
    router: &Arc<Mutex<Router>>,
    providers: &Arc<BTreeMap<String, Box<dyn Provider>>>,
    prices: &Arc<BTreeMap<String, Price>>,
    sessions: &Sessions,
    stop: Arc<AtomicBool>,
    model: Option<String>,
    provider: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    prefer: Prefer,
) -> Option<Steer> {
    let req = Request {
        model: String::new(),
        system,
        messages,
        output_schema: None,
        effort: None,
        max_output_tokens: None,
        tools: Vec::new(),
        timeout_secs: 0,
        cache_key: Some(id.to_string()),
        max_budget_usd: 0.0,
        context_window: 0,
        last_input_tokens: 0,
    };

    // The route's tool profile (`[tools.profiles]`), read
    // from the home this session's folder sits in; `minimal` offers only
    // `run_command` and `apply_patch`.
    let cfg = dir
        .parent()
        .and_then(Path::parent)
        .and_then(|home| crate::config::Config::load(home).ok());
    let profile = cfg
        .as_ref()
        .and_then(|cfg| cfg.tools.profile(capability).ok())
        .unwrap_or_default();
    // `[server] wait_for_limits`, read as the profile is.
    let wait_for_limits = cfg.as_ref().is_some_and(|cfg| cfg.server.wait_for_limits);
    // `[server] usage_guard`, absent by default.
    let tripped: Arc<Mutex<Option<(crate::guard::Trip, u64)>>> = Arc::default();
    let mut usage_guard = cfg
        .as_ref()
        .and_then(|cfg| cfg.server.usage_guard)
        .map(crate::guard::Guard::new);
    let halt = stop.clone();
    let last_reply = Arc::new(AtomicBool::new(false));
    let deltas = Deltas::start(dir, sessions, id);
    // The latest request's (input, cache_read), kept
    // apart from the turn's sums for the `usage` item's `last_input`.
    let last_step: Arc<Mutex<(u64, u64, u64)>> = Arc::default();
    // Each provider's latest hit limit's reset in this
    // turn, which a CLI's own rate limit failure waits for.
    let held: Arc<Mutex<BTreeMap<String, i64>>> = Arc::default();
    let mut sink = {
        let dir = dir.to_path_buf();
        let sessions = sessions.clone();
        let id = id.to_string();
        let deltas = deltas.clone();
        let held = held.clone();
        let tripped = tripped.clone();
        let last_reply = last_reply.clone();
        let last_step = last_step.clone();
        let mut last_limits: BTreeMap<String, Value> = BTreeMap::new();
        move |ev: StreamEvent| match ev {
            StreamEvent::TextDelta(t) => deltas.push("text.delta", &t),
            // The block itself is opaque provider data and never sent to a
            // client (`docs/omnix.md` 4.10); only that a reasoning block happened
            // is worth an event.
            StreamEvent::Reasoning(_) => deltas.push("reasoning", ""),
            // Any other event ends a run of deltas first, so they stay
            // ahead of it on the log.
            ev => {
                deltas.flush();
                match ev {
                    StreamEvent::TextDelta(_) | StreamEvent::Reasoning(_) => {}
                    // A tool call is taken whole from the finished item: the loop
                    // logs every call in a batch as `tool.call` before any of them
                    // starts (`run.rs`), and that write is broadcast through
                    // `run_log` below, so writing it here as well put two `tool.call`
                    // items on the log for one call.
                    StreamEvent::ToolUse { .. } => {}
                    // A reply that ends the turn after a trip: nothing is left
                    // to stop (`drive` keeps its `Done`).
                    StreamEvent::Stop(stop) => {
                        if halt.load(std::sync::atomic::Ordering::Relaxed)
                            && matches!(stop, omnix::model::Stop::EndTurn)
                        {
                            last_reply.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    StreamEvent::Usage(u) => {
                        *last_step.lock().unwrap_or_else(|p| p.into_inner()) =
                            (u.input, u.cache_read, u.cache_write);
                        if let Some(g) = usage_guard.as_mut() {
                            g.tokens(u.input + u.output + u.cache_read + u.cache_write);
                        }
                    }
                    // The router retries a reply that broke after its text
                    // began: a client drops the partial text it drew.
                    StreamEvent::Reset => {
                        record(&dir, &sessions, &id, "reset", json!({}));
                    }
                    // A provider's rate-limit signal, already carrying the
                    // answering provider: the row keeps the latest per provider. One
                    // a client shows the same as that provider's last logged one in
                    // this turn is dropped (`limits::same_shown`), so an own-loop
                    // turn of many requests logs only what a reader would see move.
                    StreamEvent::RateLimit(data) => {
                        let provider = data["provider"].as_str().unwrap_or_default().to_string();
                        if data["status"] == "rejected"
                            && let Some(at) = data["resets_at"].as_i64()
                        {
                            held.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(provider.clone(), at);
                        }
                        // A jump in a plan window while this turn
                        // runs logs `turn.guard` once and ends the run at its
                        // next boundary; `drive` parks it on an approval. Every
                        // plan reading is noted for the next turn's gate.
                        if let Some(g) = usage_guard.as_mut() {
                            for (window, percent) in crate::guard::plan_shares(&data) {
                                let resets = (data["window"] == window.as_str())
                                    .then(|| data["resets_at"].as_i64())
                                    .flatten();
                                sessions.note_plan(&provider, &window, percent, resets);
                            }
                            if !halt.load(std::sync::atomic::Ordering::Relaxed)
                                && let Some(trip) =
                                    g.reading(omnix::providers::limits::now_secs(), &data)
                            {
                                record(&dir, &sessions, &id, "turn.guard", trip.data());
                                let stops = sessions.stop_count(&id);
                                *tripped.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some((trip, stops));
                                halt.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        let shown = last_limits
                            .get(&provider)
                            .is_some_and(|last| omnix::providers::limits::same_shown(last, &data));
                        if !shown {
                            last_limits.insert(provider, data.clone());
                            record(&dir, &sessions, &id, "rate_limit", data);
                        }
                    }
                    // A step the vendor CLI took on its own (its Read, Edit or Bash
                    // use): the loop never sees this as an Omnix tool call, so it is
                    // logged here, not through `run.rs`'s `tool.call`/`tool.result`
                    // pair, with `"delegated": true` so the transcript renders it as
                    // a tool row without the loop ever believing it can replay or
                    // deny it (`docs/omnix.md` 4.10).
                    // The CLI took a steer into its run: logged where it
                    // landed, as the own loop logs one.
                    StreamEvent::Delegated { item, data } if item == "steer" => {
                        record(&dir, &sessions, &id, "user", data);
                    }
                    // A line the CLI provider says about its own run (a lost CLI
                    // session started again): a notice, never a failure.
                    StreamEvent::Delegated { item, mut data } if item == "notice" => {
                        data["notice"] = json!(true);
                        record(&dir, &sessions, &id, "error", data);
                    }
                    StreamEvent::Delegated { item, data } => {
                        let mut data = data;
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("delegated".into(), json!(true));
                            // The CLI's reply to a park a Stop answered is the
                            // server's close, as the kill's would be.
                            let answered = item == "result"
                                && obj
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|call| sessions.take_stop_answered(&id, call));
                            if answered {
                                obj.insert("is_error".into(), json!(true));
                                obj.insert("closed".into(), json!("aborted"));
                            }
                        }
                        let kind = match item.as_str() {
                            "result" => "tool.result",
                            _ => "tool.call",
                        };
                        crate::checkpoint::delegated(&dir, &sessions, &id, kind, &data);
                        record(&dir, &sessions, &id, kind, data);
                    }
                }
            }
        }
    };

    let steers: Arc<dyn Steers> = Arc::new(SessionSteers {
        sessions: sessions.clone(),
        id: id.to_string(),
        stop: stop.clone(),
        handbacks: None,
    });
    configure_claude_steers(providers, id, steers);
    // The loop asks its own copy only at a step boundary, so that copy also
    // lands the children's waiting hand backs; the CLI's
    // copy is asked mid run and lands none.
    let loop_steers: Arc<dyn Steers> = Arc::new(SessionSteers {
        sessions: sessions.clone(),
        id: id.to_string(),
        stop: stop.clone(),
        handbacks: Some(dir.to_path_buf()),
    });
    let mut run_log = {
        let dir = dir.to_path_buf();
        let sessions = sessions.clone();
        let id = id.to_string();
        // Taken once: the callback below runs under the log's writer
        // lock, where taking the sessions lock could deadlock against a
        // plugin writing this log under the tombstone lock.
        let tx = sessions.sender(&id);
        RunLog::existing(dir.clone(), id.clone())
            .with_steers(loop_steers)
            .with_broadcast_seq(move |kind, data, seq| {
                let _ = tx.send(LogEvent {
                    kind: kind.to_string(),
                    data: data.clone(),
                    seq,
                });
            })
            .with_broadcast(move |kind, _| {
                // `tool.call` and `approval.needed` arrive here, not through
                // `record` (`run.rs` owns writing them): a row's `tool_calls`
                // and `activity` need the same firehose notify every other
                // row-moving item already gets (`notify_worthy`'s doc comment).
                if notify_worthy(kind) {
                    sessions.notify(&id);
                }
            })
    };

    let aborted = stop;
    let limits = || Limits {
        max_turns: 20,
        max_budget_usd: 0.0,
        output_cap_bytes: OUTPUT_CAP.byte_budget(),
        should_stop: Some(aborted.clone()),
        output_policy: None,
    };

    // A `model` (with an optional `effort`) pins this turn to one candidate
    // of the session's own route (`serve.rs`'s `POST /sessions/{id}/turns`,
    // `docs/omnix.md` 4.10): built as a one-route, one-candidate
    // stand-in for the shared router rather than mutating it, since the
    // shared `Router` is `Arc`'d across every session on this server and
    // `serve.rs` already validated the model names a real candidate before
    // this thread ever started. A candidate is chosen by matching `model`,
    // or the route's first candidate when only `effort` was given (the same
    // "pin the first candidate" rule `commands.rs`'s own `--model` uses).
    // Falls back to the shared router untouched when neither was given.
    // A pinned turn with no effort of its own still takes the agent's, at
    // the level the candidate's provider takes (`provider_effort`, as
    // `Prefer::apply` sets it on an unpinned route): a provider that takes
    // none keeps its own. The pin reads the typed child's reordered copy
    // below, so a turn naming only an effort still runs on the hinted
    // candidate; only a turn's own `model` wins over the hint.
    //
    // A copy, not the shared router under its lock: a turn can run for
    // minutes and may start a child turn that needs the router too (a
    // foreground spawn_agent once deadlocked every session on this
    // server). The copy's cooldown observations are merged back after. A
    // typed child's preferences reorder the copy alone.
    let mut local = router.lock().unwrap().clone();
    prefer.apply(&mut local, capability);
    let pinned = pinned_for_turn(
        &local,
        capability,
        model.as_deref(),
        provider.as_deref(),
        effort.as_deref(),
    )
    .map(|mut c| {
        if effort.is_none()
            && let Some(level) = prefer
                .effort
                .as_deref()
                .and_then(|e| provider_effort(&c.provider, &c.model, e))
        {
            c.effort = Some(level);
        }
        c
    });
    // A pin that moves the session off the model its
    // last turn answered on runs PreModelSwitch first, whose block runs the
    // turn on that model instead, then PostModelSwitch, whose context
    // reaches the model with this turn's request.
    let mut req = req;
    let pinned = match (pinned, last_answered_model(dir), handler.hooks()) {
        (Some(c), Some(from), Some(hooks)) if c.model != from => {
            let switched = omnix::conventions::model_switch(
                hooks,
                &from,
                &c.model,
                "pin",
                "sdk",
                model.as_deref(),
            );
            let pinned = match switched {
                Ok(context) => {
                    record_reminders(dir, sessions, id, &context);
                    for text in &context {
                        let block = Block::Text {
                            text: omnix::conventions::system_reminder(text),
                        };
                        match req.messages.last_mut() {
                            Some(m) if m.role == Role::User => m.content.push(block),
                            _ => req.messages.push(Message {
                                role: Role::User,
                                content: vec![block],
                            }),
                        }
                    }
                    Some(c)
                }
                Err(kept) => {
                    let back =
                        pinned_for_turn(&local, capability, Some(&from), None, effort.as_deref());
                    hooks.notice(kept_line(&from, &kept, back.is_some()));
                    back
                }
            };
            record_hook_lines(dir, sessions, id, &hooks.take_notices());
            pinned
        }
        (pinned, ..) => pinned,
    };
    // The candidate this turn will try first, written before the run as a
    // `route` item with `planned: true`: a subscription transport runs for
    // the whole turn before the outcome's own route item lands, and the
    // status line read "no route yet" all that time. The final route item
    // still follows with what actually answered.
    let planned = pinned
        .clone()
        .or_else(|| local.pick(capability).into_iter().next());
    if let Some(c) = &planned {
        let mut data = json!({"provider": c.provider, "model": c.model, "effort": c.effort, "mode": &mode, "skipped": [], "planned": true});
        if pinned.is_some() {
            data["pinned"] = json!(true);
        }
        record(dir, sessions, id, "route", data);
    }
    let profiled = omnix::tools::Profiled {
        inner: handler,
        profile,
    };
    let handler: &dyn ToolHandler = &profiled;
    // The turn's UTC start, logged on its `usage` item for a replay's price.
    let started_at = omnix::providers::limits::now_secs();
    let mut pinned_router = pinned.map(|candidate| {
        let mut routes = BTreeMap::new();
        routes.insert(
            capability.to_string(),
            Route {
                candidates: vec![candidate],
                floor: None,
                budget_usd: router
                    .lock()
                    .unwrap()
                    .routes
                    .get(capability)
                    .map_or(1.0, |r| r.budget_usd),
            },
        );
        Router::new(routes, 300)
    });
    // A steer that raised this turn's effort
    // (`Sessions::raise_effort`) lands on the next request of either router.
    let (raise, applied) = effort_hook(sessions, dir, id, mode.clone());
    local.effort_raise = Some(raise.clone());
    if let Some(pinned) = pinned_router.as_mut() {
        pinned.effort_raise = Some(raise);
    }
    // A new turn asks first once a plan window of the provider its
    // route tries first is at the hold share, and asks harder at the refuse
    // share. A failover candidate that is hot does not hold a turn the first
    // one will serve.
    let route_providers = gate_providers(&local, capability);
    let pinned_providers: Vec<String> = pinned_router
        .as_ref()
        .map(|r| {
            r.routes
                .values()
                .flat_map(|r| r.candidates.iter().map(|c| c.provider.clone()))
                .collect()
        })
        .unwrap_or(route_providers);
    if let Some(gate) = cfg
        .as_ref()
        .and_then(|cfg| cfg.server.usage_guard)
        .and_then(|gc| plan_gate(dir, sessions, &gc, &pinned_providers))
    {
        deltas.stop();
        let Gate { input, reason } = gate;
        let approval_id = crate::ids::new_run_id();
        let tool_call_id = format!("guard-{}", crate::ids::new_run_id());
        record(
            dir,
            sessions,
            id,
            "approval.needed",
            json!({
                "approval_id": approval_id,
                "tool_call_id": tool_call_id,
                "name": "guard",
                "kind": "guard",
                "input": input,
                "reason": reason,
            }),
        );
        if let Some(hooks) = handler.hooks() {
            notify_parked(hooks, dir, sessions, id, &tool_call_id);
        }
        sessions.park(id, &tool_call_id);
        if aborted.load(std::sync::atomic::Ordering::Relaxed)
            && sessions.take_parked(id, Some(&tool_call_id)).is_some()
        {
            cancel_parked(dir, sessions, id, &tool_call_id);
        }
        return None;
    }
    // A run that every candidate's limit failed waits for
    // the soonest reset, opted in, and goes on from its log, at most
    // `MAX_LIMIT_WAITS` times; what each part spent adds up in the turn's
    // one `usage` item.
    let mut carried = Usage::default();
    let mut carried_cost: Option<f64> = None;
    let mut waits = 0;
    let shared = pinned_router.is_none();
    let result = loop {
        let runner = pinned_router.as_mut().unwrap_or(&mut local);
        let result = run::run(
            runner,
            providers,
            capability,
            req.clone(),
            handler,
            &mut run_log,
            prices,
            limits(),
            Some(&mut sink),
        );
        // Each part's limits reach every other session at once, never only
        // after a wait that may last hours.
        if shared {
            router.lock().unwrap().cooldown.merge(&runner.cooldown);
        }
        let until = match &result {
            Ok(outcome) if wait_for_limits && waits < MAX_LIMIT_WAITS => limit_until(
                runner,
                capability,
                outcome,
                &held.lock().unwrap_or_else(|p| p.into_inner()),
            ),
            _ => None,
        };
        let (until, mut outcome) = match (until, result) {
            (Some(until), Ok(outcome)) => (until, outcome),
            (_, result) => break result,
        };
        waits += 1;
        deltas.flush();
        record(
            dir,
            sessions,
            id,
            "turn.waiting",
            json!({"until": until, "reason": "usage_limit"}),
        );
        sessions.begin_wait(id, until);
        let by = wait_for_reset(sessions, id, until, &aborted);
        sessions.end_wait(id);
        let Some(by) = by else {
            // A Stop ends the wait: the turn ends `aborted`, as a Stop
            // between two steps ends it.
            outcome.status = RunStatus::Error("aborted".into());
            break Ok(outcome);
        };
        carried.add(&outcome.usage);
        if let Some(cost) = outcome.cost_usd {
            carried_cost = Some(carried_cost.unwrap_or(0.0) + cost);
        }
        record(dir, sessions, id, "turn.resumed", json!({"by": by}));
        if by == "continue" {
            let providers: Vec<String> = runner
                .routes
                .values()
                .flat_map(|r| r.candidates.iter().map(|c| c.provider.clone()))
                .collect();
            runner.cooldown.lift_limits(&providers);
            // The user asked to try now: every session may.
            router.lock().unwrap().cooldown.lift_limits(&providers);
        }
        req.messages = rebuild_messages(&read_retried(dir).unwrap_or_default());
    };
    // A reply cut off with deltas still held logs them before its end.
    deltas.stop();
    // The flag a trip set is the guard's own, cleared for the
    // resumed half unless a Stop landed since: that one is the person's and
    // stays set.
    let trip = tripped.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some((_, at)) = &trip
        && sessions.stop_count(id) == *at
    {
        aborted.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    match result {
        Ok(mut outcome) => {
            if let Some(candidate) = &outcome.candidate {
                record(
                    dir,
                    sessions,
                    id,
                    "route",
                    json!({"provider": candidate.provider, "model": candidate.model, "effort": applied_effort(&applied, candidate), "mode": &mode, "skipped": [], "context_window": outcome.context_window}),
                );
            }
            // Auto mode's classifier calls count in the turn's
            // usage, its dollars beside the loop's own.
            let (auto_usage, auto_cost) = sessions
                .auto_spend(id)
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take_usage();
            let mut usage = outcome.usage;
            usage.add(&auto_usage);
            usage.add(&carried);
            let cost_usd = match outcome.cost_usd {
                Some(cost) => Some(cost + auto_cost),
                None if auto_cost > 0.0 => Some(auto_cost),
                None => None,
            };
            let cost_usd = match (cost_usd, carried_cost) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            };
            record(
                dir,
                sessions,
                id,
                "usage",
                usage_json(
                    &usage,
                    cost_usd,
                    outcome.billing.map(run::Billing::as_str),
                    started_at,
                    outcome.candidate.as_ref().map_or(0, |c| {
                        let (input, cache_read, cache_write) =
                            *last_step.lock().unwrap_or_else(|p| p.into_inner());
                        omnix::compact::prompt_size(&c.provider, input, cache_read, cache_write)
                    }),
                ),
            );

            // A tripped usage guard parks a run its flag cut short
            // (`aborted`). A run that ended on its own, in the reply that
            // tripped it, has nothing left to stop: the notice stands. The
            // loop reports every error under a raised Stop flag as `aborted`
            // (`run.rs`), so a run that failed by itself in that instant is
            // parked too and its error does not survive.
            if let Some((trip, at)) = &trip
                && matches!(&outcome.status, RunStatus::Error(_))
            {
                // Cut short: by the flag (the loop reports `aborted`) or by
                // the CLI the flag killed (its own error).
                if sessions.stop_count(id) != *at {
                    // A Stop the person sent meanwhile: the turn ends
                    // aborted, with no question.
                    outcome.status = RunStatus::Error("aborted".into());
                } else if last_reply.load(std::sync::atomic::Ordering::Relaxed) {
                    outcome.status = RunStatus::Done;
                } else {
                    outcome.status = park_guard(dir, sessions, id, trip);
                }
            }
            match outcome.status {
                RunStatus::Parked { tool_call_id, .. } => {
                    if let Some(hooks) = handler.hooks() {
                        notify_parked(hooks, dir, sessions, id, &tool_call_id);
                    }
                    sessions.park(id, &tool_call_id);
                    // A Stop that landed before the park found nothing to
                    // take (`POST .../abort`), so the park takes it back.
                    if aborted.load(std::sync::atomic::Ordering::Relaxed)
                        && sessions.take_parked(id, Some(&tool_call_id)).is_some()
                    {
                        cancel_parked(dir, sessions, id, &tool_call_id);
                    }
                    return None;
                }
                // A hook's `continue: false`: its `stopReason` is already on
                // the log as a hook line.
                RunStatus::Halted(_) => {
                    // A hook's halt
                    // ends the session's monitors too.
                    omnix::tools::monitor::forget(id);
                    record(
                        dir,
                        sessions,
                        id,
                        "turn.done",
                        json!({"stop": {"type": "other", "reason": "hook"}, "ts": crate::ids::now_string()}),
                    );
                    sessions.finish_turn(id);
                }
                RunStatus::Done => {
                    record(
                        dir,
                        sessions,
                        id,
                        "turn.done",
                        json!({"stop": {"type": "end_turn"}, "ts": crate::ids::now_string()}),
                    );
                }
                RunStatus::MaxTurns => {
                    record(
                        dir,
                        sessions,
                        id,
                        "turn.done",
                        json!({"stop": {"type": "other", "reason": "max_turns"}, "ts": crate::ids::now_string()}),
                    );
                }
                RunStatus::Budget => {
                    record(
                        dir,
                        sessions,
                        id,
                        "turn.done",
                        json!({"stop": {"type": "other", "reason": "budget"}, "ts": crate::ids::now_string()}),
                    );
                }
                RunStatus::Stuck(reason) => {
                    record(
                        dir,
                        sessions,
                        id,
                        "turn.done",
                        json!({"stop": {"type": "other", "reason": format!("stuck: {reason}")}, "ts": crate::ids::now_string()}),
                    );
                }
                RunStatus::Error(message) => {
                    // The abort flag surfaces as `RunStatus::Error("aborted")`
                    // (`run.rs`'s doc comment on `Limits::should_stop`), the
                    // one case here that is not really an error: the operator
                    // asked for it, so no `error` event, only `turn.done`.
                    if message == "aborted" {
                        record(
                            dir,
                            sessions,
                            id,
                            "turn.done",
                            json!({"stop": {"type": "other", "reason": "aborted"}, "ts": crate::ids::now_string()}),
                        );
                    } else if omnix::run::is_refused(&message) {
                        // A refused reply is a failed turn
                        // with its own kind and reason.
                        record(
                            dir,
                            sessions,
                            id,
                            "error",
                            json!({"message": message, "kind": "refusal"}),
                        );
                        record(
                            dir,
                            sessions,
                            id,
                            "turn.done",
                            json!({"stop": {"type": "other", "reason": "refusal"}, "ts": crate::ids::now_string()}),
                        );
                    } else {
                        if outcome
                            .candidate
                            .as_ref()
                            .is_none_or(|c| c.provider != "claude_code")
                        {
                            stop_failure(handler.hooks(), &message);
                        }
                        // A subscription CLI's own failure names its kind, so a
                        // client draws an expired login with its fix line.
                        let mut error = json!({"message": message});
                        if let Some(kind) = outcome.error_kind {
                            // A login the CLI no longer has: `GET /account`
                            // asks again rather than say it still has one.
                            if kind == "auth" {
                                crate::account::invalidate();
                            }
                            error["kind"] = json!(kind);
                        }
                        record(dir, sessions, id, "error", error);
                        record(
                            dir,
                            sessions,
                            id,
                            "turn.done",
                            json!({"stop": {"type": "other", "reason": "error"}, "ts": crate::ids::now_string()}),
                        );
                    }
                }
            }
        }
        Err(e) => {
            stop_failure(handler.hooks(), &e.to_string());
            record(
                dir,
                sessions,
                id,
                "error",
                json!({"message": e.to_string()}),
            );
            record(
                dir,
                sessions,
                id,
                "turn.done",
                json!({"stop": {"type": "other", "reason": "error"}, "ts": crate::ids::now_string()}),
            );
        }
    }
    // Hand backs still waiting land after the `turn.done`.
    close_handbacks(dir);
    // A stop asked for drops every steer the turn never took, even when
    // the turn ended on its own first: the client takes them back.
    if aborted.load(std::sync::atomic::Ordering::Relaxed) {
        sessions.finish_turn(id);
        return None;
    }
    sessions.finish_or_next_steer(id)
}

/// How many times one turn waits out a usage limit before its error ends
/// it: a limit that never lifts never holds a turn for
/// good.
const MAX_LIMIT_WAITS: usize = 10;

/// The furthest reset a turn waits for: a weekly window's
/// days away fail the turn rather than hold it.
const MAX_LIMIT_WAIT_SECS: i64 = 4 * 3600;

/// When a run that failed may go on: the soonest end of
/// the limits holding every candidate of its route, in unix seconds, a
/// provider parked on a 429 or a spent quota, or the candidate whose CLI
/// failed on a rate limit after the turn logged a hit limit for it with a
/// reset ahead (`held`). `None` when the run did not fail, a Stop or a
/// refusal ended it, any candidate is free or held by something else, or
/// the soonest reset is more than `MAX_LIMIT_WAIT_SECS` away.
fn limit_until(
    router: &Router,
    capability: &str,
    outcome: &run::RunResult,
    held: &BTreeMap<String, i64>,
) -> Option<i64> {
    match &outcome.status {
        RunStatus::Error(m) if m != "aborted" && !omnix::run::is_refused(m) => {}
        _ => return None,
    }
    let route = router
        .routes
        .get(capability)
        .or_else(|| router.routes.get("default"))?;
    let now = omnix::providers::limits::now_secs();
    let cli_limited = outcome.error_kind == Some("rate_limit");
    let mut soonest: Option<i64> = None;
    for c in &route.candidates {
        let failed_here = cli_limited
            && outcome
                .candidate
                .as_ref()
                .is_some_and(|x| x.provider == c.provider);
        let until = router.cooldown.limit_reopens(&c.provider).or_else(|| {
            failed_here
                .then(|| held.get(&c.provider).copied())
                .flatten()
                .filter(|at| *at > now)
        })?;
        soonest = Some(soonest.map_or(until, |s| s.min(until)));
    }
    soonest.filter(|until| *until - now <= MAX_LIMIT_WAIT_SECS)
}

/// Sleeps until `until` (unix seconds), a `continue`, or a Stop:
/// `Some("reset")`, `Some("continue")`, or `None` for a Stop (or a delete,
/// whose tombstone sets the same flag).
fn wait_for_reset(
    sessions: &Sessions,
    id: &str,
    until: i64,
    stop: &AtomicBool,
) -> Option<&'static str> {
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) || sessions.is_deleted(id) {
            return None;
        }
        if sessions.take_continue(id) {
            return Some("continue");
        }
        if omnix::providers::limits::now_secs() >= until {
            return Some("reset");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Where a turn that may park on the user's trust runs.
struct TrustPark<'a> {
    omnix_home: &'a Path,
    cwd: &'a Path,
    home: &'a Path,
    dir: &'a Path,
    sessions: &'a Sessions,
    id: &'a str,
}

/// Hooks (`docs/omnix.md` 4.8): when this server holds project hooks
/// back (`hooks::require_trust`) and the cwd has some the user has not
/// trusted at their present hash, parks the turn on a proposal of kind
/// `trust`: an `approval.needed` named `trust` whose input lists the hooks
/// by hash, carrying the turn it holds back (`pending`: its text,
/// attachments, model, effort and mode) for `resume_trust`. True when the
/// turn parked (or a Stop that landed first ended it), so it runs no
/// further. Skipped when no hook would run anyway (`disableAllHooks`,
/// `allowManagedHooksOnly`).
fn park_for_trust(at: &TrustPark, pending: Value) -> bool {
    use omnix::conventions::hooks;
    if !hooks::trust_required() {
        return false;
    }
    // `settings::load`'s levels are already cut by `disableAllHooks` and
    // `allowManagedHooksOnly`, so no project hook to ask about under them.
    let loaded = settings::load(at.cwd, at.home);
    let Some(project) = hooks::project_hooks(&loaded, at.cwd, at.home) else {
        return false;
    };
    if hooks::is_trusted(at.omnix_home, &project) {
        return false;
    }
    park_trust(
        at,
        json!({"root": project.root, "hooks_hash": project.hash, "hooks": project.hooks}),
        pending,
    )
}

/// When this server holds project trust back and the cwd has
/// project mods (`<cwd>/.claude/mods/<name>/`) the user has not trusted at
/// their present hash, parks the turn on a `trust` proposal of kind `mods`;
/// once they are trusted, loads them (or reloads one whose files changed).
#[cfg(feature = "mods")]
fn park_for_mods_trust(at: &TrustPark, pending: Value) -> bool {
    use omnix::conventions::hooks;
    let Some(host) = omnix::mods::for_home(at.omnix_home) else {
        return false;
    };
    let Some(project) = omnix::mods::project_mods(at.cwd) else {
        return false;
    };
    let trusted = !hooks::trust_required()
        || hooks::is_mods_trusted(at.omnix_home, &project.root, &project.hash);
    if trusted {
        host.load_project(at.cwd);
        return false;
    }
    park_trust(
        at,
        json!({"root": project.root, "kind": "mods", "mods_hash": project.hash, "mods": project.mods}),
        pending,
    )
}

/// Parks the turn on a `trust` proposal for `input`, the turn `pending`
/// held back with it.
fn park_trust(at: &TrustPark, input: Value, pending: Value) -> bool {
    let tool_call_id = format!("trust-{}", crate::ids::new_run_id());
    record(
        at.dir,
        at.sessions,
        at.id,
        "approval.needed",
        json!({
            "approval_id": crate::ids::new_run_id(),
            "tool_call_id": tool_call_id,
            "name": "trust",
            "kind": "trust",
            "input": input,
            "turn": pending,
        }),
    );
    if !at.sessions.park(at.id, &tool_call_id) {
        return true;
    }
    // A Stop that landed before the park found nothing to take, so the
    // park takes it back, as `drive` does.
    if at
        .sessions
        .stop_flag(at.id)
        .load(std::sync::atomic::Ordering::Relaxed)
        && at
            .sessions
            .take_parked(at.id, Some(&tool_call_id))
            .is_some()
    {
        cancel_parked(at.dir, at.sessions, at.id, &tool_call_id);
    }
    true
}

/// The provider the gate reads for a turn on `capability`: the one the
/// router will try first, past a candidate cooling down. With every
/// candidate cooling down (a turn that will wait for a limit) the route's
/// first as configured, so that turn is asked about first too.
fn gate_providers(router: &Router, capability: &str) -> Vec<String> {
    let picked = router.pick(capability);
    let first = picked.first().or_else(|| {
        router
            .routes
            .get(capability)
            .or_else(|| router.routes.get("default"))
            .and_then(|r| r.candidates.first())
    });
    first.map(|c| c.provider.clone()).into_iter().collect()
}

/// The question a new turn is held on.
struct Gate {
    input: Value,
    reason: String,
}

/// The gate of a turn about to make its first request, read from
/// the fullest plan window of `providers` (the ones its route can call) any
/// session has seen (`Sessions::plan_peak`). At `hold_percent` it asks, at
/// `refuse_percent` it asks harder; a yes in the turn's own log lets the
/// turn start, so a window days from its reset never shuts every turn out.
/// A turn already running (a usage item after its last user item) is never
/// gated again.
fn plan_gate(
    dir: &Path,
    sessions: &Sessions,
    gc: &crate::config::UsageGuardConfig,
    providers: &[String],
) -> Option<Gate> {
    let items = log::read(dir).ok()?;
    let turn = &items[items.iter().rposition(|i| i["item"] == "user")?..];
    if turn.iter().any(|i| i["item"] == "usage") {
        return None;
    }
    let (provider, window, percent) =
        sessions.plan_peak(omnix::providers::limits::now_secs(), providers)?;
    if percent < gc.hold_percent
        || turn.iter().any(|i| {
            i["item"] == "decision" && i["data"]["name"] == "guard" && i["data"]["allow"] == true
        })
    {
        return None;
    }
    // Floored, so 94.99 never reads as "at 95" without the harder wording.
    let shown = percent.floor();
    let reason = if percent >= gc.refuse_percent {
        format!(
            "{provider}'s {window} window is at {shown} percent, past the {} percent line; start this turn anyway?",
            gc.refuse_percent
        )
    } else {
        format!("{provider}'s {window} window is at {shown} percent; start this turn?")
    };
    Some(Gate {
        input: json!({"provider": provider, "window": window, "percent": percent, "hold": true}),
        reason,
    })
}

/// Whether `tool_call_id` names the usage guard's proposal (`park_guard`).
fn guard_park(items: &[Value], tool_call_id: &str) -> bool {
    items.iter().rev().any(|i| {
        i["item"] == "approval.needed"
            && i["data"]["tool_call_id"] == tool_call_id
            && i["data"]["kind"] == "guard"
    })
}

/// Logs the usage guard's proposal for `trip` and returns the
/// status that parks the turn on it. The park is the shared one
/// (`sessions.park`, `decide`), and `resume_turn` goes on from the log.
fn park_guard(dir: &Path, sessions: &Sessions, id: &str, trip: &crate::guard::Trip) -> RunStatus {
    let approval_id = crate::ids::new_run_id();
    let tool_call_id = format!("guard-{}", crate::ids::new_run_id());
    record(
        dir,
        sessions,
        id,
        "approval.needed",
        json!({
            "approval_id": approval_id,
            "tool_call_id": tool_call_id,
            "name": "guard",
            "kind": "guard",
            "input": trip.data(),
            "reason": trip.reason(),
        }),
    );
    RunStatus::Parked {
        approval_id,
        tool_call_id,
    }
}

/// The `approval.needed` data of `tool_call_id` when it is a `trust`
/// proposal (`park_for_trust`).
fn trust_park(items: &[Value], tool_call_id: &str) -> Option<Value> {
    items
        .iter()
        .rev()
        .find(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == tool_call_id)
        .filter(|i| i["data"]["kind"] == "trust")
        .map(|i| i["data"].clone())
}

/// Whether `tool_call_id` names a `trust` proposal in `dir`'s log.
pub(crate) fn is_trust_park(dir: &Path, tool_call_id: &str) -> bool {
    log::read(dir)
        .ok()
        .is_some_and(|items| trust_park(&items, tool_call_id).is_some())
}

/// Removes the files stored for a turn a trust park held back and that
/// will never run, since no `user` item names them.
fn drop_pending_attachments(asked: &Value) {
    for a in asked["turn"]["attachments"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(path) = a["path"].as_str() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The user's answer to a `trust` proposal (`POST .../decisions`): an
/// allow writes the trust store as `POST /trust` does, logs the `decision`
/// and `trust.decided`, then runs the turn the park held back; a denial
/// logs them, an `error` of kind `untrusted` and `turn.done` `untrusted`.
fn resume_trust(
    asked: &Value,
    tool_call_id: &str,
    allow: bool,
    note: Option<&str>,
    ctx: TurnContext,
) {
    let dir = ctx.home.join("runs").join(&ctx.id);
    let input = &asked["input"];
    let root = input["root"].as_str().unwrap_or_default();
    // A proposal of kind `mods` trusts the project's mods.
    let mods = input["kind"] == "mods";
    let (hash_key, what) = if mods {
        ("mods_hash", "mods")
    } else {
        ("hooks_hash", "hooks")
    };
    let hash = input[hash_key].as_str().unwrap_or_default();
    let set = if mods {
        omnix::conventions::hooks::set_mods_trust
    } else {
        omnix::conventions::hooks::set_trust
    };
    let written = allow && set(&ctx.home, root, hash, true).is_ok();
    record(
        &dir,
        &ctx.sessions,
        &ctx.id,
        "decision",
        decision_item(tool_call_id, "trust", allow, false, None, note),
    );
    record(
        &dir,
        &ctx.sessions,
        &ctx.id,
        "trust.decided",
        if mods {
            json!({"root": root, "kind": "mods", "mods_hash": hash, "trusted": written})
        } else {
            json!({"root": root, "hooks_hash": hash, "trusted": written})
        },
    );
    if written {
        run_turn(ctx);
        return;
    }
    drop_pending_attachments(asked);
    let message = if allow {
        format!(
            "The trust store could not be written, so {root}'s {what} stay untrusted and the turn did not run."
        )
    } else {
        format!(
            "This project's {what} were not trusted, so the turn did not run. Trust them to run a turn in {root}."
        )
    };
    record(
        &dir,
        &ctx.sessions,
        &ctx.id,
        "error",
        json!({"message": message, "kind": "untrusted"}),
    );
    record(
        &dir,
        &ctx.sessions,
        &ctx.id,
        "turn.done",
        json!({"stop": {"type": "other", "reason": "untrusted"}, "ts": crate::ids::now_string()}),
    );
    ctx.sessions.finish_turn(&ctx.id);
}

/// `instructions::load` for a session, as `Sessions::instructions` asks for
/// it (once per session start or resume, again after each compaction), and
/// Claude Code's InstructionsLoaded once per file it read, `load_reason`
/// `session_start`, or `compact` after a compaction, with its `file_path`
/// and `memory_type` (`User` under `~/.claude`, `Local` for a
/// CLAUDE.local.md, `Project` otherwise). An AGENTS.md read on its own is
/// left out, as Claude Code fires none for it. The hooks run off the turn's
/// thread, as Claude Code runs them asynchronously, and decide nothing.
fn load_instructions(
    omnix_home: &Path,
    cwd: &Path,
    home: &Path,
    id: &str,
    compactions: usize,
) -> instructions::Instructions {
    let loaded = instructions::load(cwd, home);
    let reason = if compactions == 0 {
        "session_start"
    } else {
        "compact"
    };
    let user_dir = home.join(".claude");
    let files: Vec<Value> = loaded
        .files
        .iter()
        .filter(|f| f.file_name().is_some_and(|n| n != "AGENTS.md"))
        .map(|f| {
            let memory_type = if f.starts_with(&user_dir) {
                "User"
            } else if f.file_name().is_some_and(|n| n == "CLAUDE.local.md") {
                "Local"
            } else {
                "Project"
            };
            json!({"file_path": f.display().to_string(), "memory_type": memory_type})
        })
        .collect();
    if !files.is_empty() {
        let hooks = session_runner(omnix_home, cwd, home, id, None, None);
        let cwd = cwd.to_path_buf();
        std::thread::spawn(move || {
            for fields in files {
                hooks.run_with(
                    Event::InstructionsLoaded,
                    reason,
                    HookContext::new(&cwd),
                    &fields,
                );
            }
        });
    }
    loaded
}

/// Claude Code's StopFailure: a turn that ended on an API error, matched on
/// its `error_type`, read from the error's text; its output is ignored. The
/// server's turns and `omnix run` fire it through here.
pub(crate) fn stop_failure(hooks: Option<&Runner>, message: &str) {
    let Some(hooks) = hooks else {
        return;
    };
    hooks.run(
        Event::StopFailure,
        error_type(message),
        HookContext {
            error: Some(message),
            ..HookContext::new(hooks.project_dir())
        },
    );
    hooks.take_notices();
}

/// How often held deltas are logged at most.
const DELTA_WINDOW: Duration = Duration::from_millis(16);
/// The most text one coalesced `text.delta` holds.
const DELTA_MAX: usize = 4096;

/// A reply's consecutive `text.delta` (or `reasoning`)
/// events held and logged as one item, a `text.delta` with the longer
/// text, every `DELTA_WINDOW`, at `DELTA_MAX` bytes, or as soon as any
/// other event arrives, whichever is first. One provider token per log row
/// made a long reply tens of thousands of rows, each a line to parse on
/// every open and a frame to every subscriber; the item's shape is
/// unchanged, so no client reads it differently.
#[derive(Clone)]
struct Deltas(Arc<DeltasInner>);

struct DeltasInner {
    held: Mutex<Held>,
    dir: PathBuf,
    sessions: Sessions,
    id: String,
    done: AtomicBool,
    ticker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct Held {
    kind: Option<&'static str>,
    text: String,
}

impl Deltas {
    /// Holds deltas for `id`, logging them from a ticker every window.
    fn start(dir: &Path, sessions: &Sessions, id: &str) -> Deltas {
        let deltas = Deltas(Arc::new(DeltasInner {
            held: Mutex::new(Held::default()),
            dir: dir.to_path_buf(),
            sessions: sessions.clone(),
            id: id.to_string(),
            done: AtomicBool::new(false),
            ticker: Mutex::new(None),
        }));
        let ticking = deltas.clone();
        let ticker = std::thread::spawn(move || {
            // Ends at `stop`, or once nothing else holds the deltas.
            while !ticking.0.done.load(std::sync::atomic::Ordering::SeqCst)
                && Arc::strong_count(&ticking.0) > 1
            {
                std::thread::sleep(DELTA_WINDOW);
                ticking.flush();
            }
        });
        *deltas.0.ticker.lock().unwrap() = Some(ticker);
        deltas
    }

    fn push(&self, kind: &'static str, text: &str) {
        let mut held = self.0.held.lock().unwrap_or_else(|p| p.into_inner());
        if held.kind.is_some_and(|k| k != kind) {
            self.log(&mut held);
        }
        held.kind = Some(kind);
        held.text.push_str(text);
        if held.text.len() >= DELTA_MAX {
            self.log(&mut held);
        }
    }

    /// Logs what is held now, if anything.
    fn flush(&self) {
        let mut held = self.0.held.lock().unwrap_or_else(|p| p.into_inner());
        self.log(&mut held);
    }

    /// Logs what is held and stops the ticker.
    fn stop(&self) {
        self.flush();
        self.0.done.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(ticker) = self.0.ticker.lock().unwrap().take() {
            let _ = ticker.join();
        }
    }

    /// Logged under the held lock, so the ticker and the provider's thread
    /// never log one run of deltas out of order.
    fn log(&self, held: &mut Held) {
        let Some(kind) = held.kind.take() else {
            return;
        };
        let text = std::mem::take(&mut held.text);
        let data = if kind == "text.delta" {
            json!({"text": text})
        } else {
            json!({})
        };
        let inner = &self.0;
        record(&inner.dir, &inner.sessions, &inner.id, kind, data);
    }
}

/// StopFailure's `error_type` for a failed turn's message.
fn error_type(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["429", "rate limit", "rate_limit"]) {
        "rate_limit"
    } else if has(&["529", "overloaded"]) {
        "overloaded"
    } else if has(&["401", "authentication"]) {
        "authentication_failed"
    } else if has(&["402", "billing"]) {
        "billing_error"
    } else if has(&["404"]) && lower.contains("model") {
        "model_not_found"
    } else if has(&["400", "invalid request", "invalid_request"]) {
        "invalid_request"
    } else if has(&["500", "502", "503", "504"]) {
        "server_error"
    } else if has(&["max_tokens", "max output"]) {
        "max_output_tokens"
    } else {
        "unknown"
    }
}

/// Claude Code's SessionEnd for `id` with `reason`: fired on a delete and
/// on the server's clean shutdown, for a top level session whose own loop
/// started (its SessionStart ran, a `user` item's `session_start`), the
/// pair Claude Code fires; the `claude` CLI fires its own for its runs.
/// Blocks nothing, and nothing is logged, since the session is going.
pub(crate) fn session_end(omnix_home: &Path, server_cwd: &Path, id: &str, reason: &str) {
    // Its async hooks are killed with everything they
    // started, and its FileChanged watches forgotten, whatever else runs.
    omnix::conventions::hooks::end_async(Some(omnix_home), id);
    omnix::conventions::hooks::unwatch(Some(omnix_home), id);
    take_async_context(omnix_home, id);
    // An ended session is no longer one a reload starts again.
    #[cfg(feature = "mods")]
    let host = omnix::mods::for_home(omnix_home);
    let Ok(items) = log::read(&omnix_home.join("runs").join(id)) else {
        #[cfg(feature = "mods")]
        if let Some(host) = host {
            host.session_end(id);
        }
        return;
    };
    // `session.end` for every session, then it is forgotten.
    #[cfg(feature = "mods")]
    if let Some(host) = host {
        let (cwd, _) = session_settings(&items, server_cwd);
        host.session_ended(&omnix::mods::Scope::session(id, &cwd), reason);
    }
    let is_agent = items
        .iter()
        .any(|i| i["item"] == "session" && i["data"]["kind"] == "agent");
    let started = items
        .iter()
        .any(|i| i["item"] == "user" && i["data"]["session_start"].is_string());
    if is_agent || !started {
        return;
    }
    let (cwd, _) = session_settings(&items, server_cwd);
    let hooks = session_runner(omnix_home, &cwd, &user_home(), id, None, None);
    hooks.run(Event::SessionEnd, reason, HookContext::new(&cwd));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session keeps the 20 newest finished async hooks' texts.
    #[test]
    fn a_sessions_async_context_keeps_its_twenty_newest() {
        let mut list = Vec::new();
        keep_newest(&mut list, (0..15).map(|i| i.to_string()).collect());
        keep_newest(&mut list, (15..30).map(|i| i.to_string()).collect());
        assert_eq!(list.len(), MAX_PENDING);
        assert_eq!(list.first().map(String::as_str), Some("10"));
        assert_eq!(list.last().map(String::as_str), Some("29"));
    }

    /// A refused pin's hook line says when the kept model is no longer a
    /// candidate, as the turn then runs on the route's own order.
    #[test]
    fn a_refused_pin_says_when_the_kept_model_is_gone() {
        assert_eq!(
            kept_line("m1", "STAY", true),
            "PreModelSwitch hook kept m1: STAY"
        );
        assert_eq!(
            kept_line("m1", "STAY", false),
            "PreModelSwitch hook kept m1: STAY; m1 is not a candidate now, so the turn runs on the route's own order"
        );
    }

    /// A matcher naming only `PowerShell`, which no hook here ever reads as
    /// its tool, is named; `Bash|PowerShell` fires on a command and is not.
    #[test]
    fn a_powershell_only_matcher_is_named_in_a_settings_notice() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = serde_json::from_value(json!({
            "PreToolUse": [
                {"matcher": "PowerShell", "hooks": [{"type": "command", "command": "guard.ps1"}]},
                {"matcher": "Bash|PowerShell", "hooks": [{"type": "command", "command": "guard.sh"}]},
            ],
        }))
        .unwrap();
        let loaded = settings::Settings {
            hook_levels: vec![settings::HookLevel {
                scope: "user",
                hooks,
            }],
            ..Default::default()
        };
        assert_eq!(
            skipped_hook_notices(&loaded, dir.path(), dir.path()),
            [
                "The matcher `PowerShell` on PreToolUse names only tools Omnix does not have (a command reaches hooks as `Bash`, a patch as `Edit` or `Write`), so its hooks never run."
            ]
        );
    }

    /// A regular expression that matches only tools Omnix lacks is named as
    /// the exact list is, and one Rust's engine cannot compile is named with
    /// its pattern.
    #[test]
    fn a_regex_matcher_that_cannot_fire_or_compile_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = serde_json::from_value(json!({
            "PreToolUse": [
                {"matcher": "^PowerShell$", "hooks": [{"type": "command", "command": "guard.ps1"}]},
                {"matcher": "(?=Bash)", "hooks": [{"type": "command", "command": "guard.sh"}]},
            ],
        }))
        .unwrap();
        let loaded = settings::Settings {
            hook_levels: vec![settings::HookLevel {
                scope: "user",
                hooks,
            }],
            ..Default::default()
        };
        assert_eq!(
            skipped_hook_notices(&loaded, dir.path(), dir.path()),
            [
                "The matcher `^PowerShell$` on PreToolUse names only tools Omnix does not have (a command reaches hooks as `Bash`, a patch as `Edit` or `Write`), so its hooks never run.",
                "The matcher `(?=Bash)` on PreToolUse is a regular expression Omnix cannot compile (no lookaround or backreference), so its hooks never run.",
            ]
        );
    }

    /// A hook under a key Omnix never raises is named, never skipped in
    /// silence: a Claude Code event Omnix does not raise and a misspelt key each
    /// say which, the hook by its program alone; a raised event says nothing.
    #[test]
    fn skipped_hook_notices_name_unraised_and_unknown_events() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = serde_json::from_value(json!({
            "WorktreeCreate": [{"hooks": [{"type": "command", "command": "python make.py TOKEN=x"}]}],
            "PretoolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.sh"}]}],
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.sh"}]}],
        }))
        .unwrap();
        let loaded = settings::Settings {
            hook_levels: vec![settings::HookLevel {
                scope: "project",
                hooks,
            }],
            ..Default::default()
        };
        let notices = skipped_hook_notices(&loaded, dir.path(), dir.path());
        assert_eq!(
            notices,
            [
                "The hooks on `PretoolUse` in the project settings never run (`command` hook `guard.sh`): PretoolUse is not a Claude Code hook event (check its spelling).",
                "The hooks on `WorktreeCreate` in the project settings never run (`command` hook `python`): WorktreeCreate is a Claude Code event Omnix does not raise yet.",
            ]
        );
    }

    // A delegated `tool.call`/`tool.result`
    // (`record`'s own path for `StreamEvent::Delegated`, apart from
    // `run.rs`'s `RunLog`, which stamps the ordinary pair) gets the same
    // `ts` field; every other item kind stays exactly as it was.
    #[test]
    fn attach_ts_stamps_only_tool_call_and_result() {
        let call = attach_ts("tool.call", json!({"id": "c1", "name": "Bash"}));
        let result = attach_ts("tool.result", json!({"id": "c1", "is_error": false}));
        let text = attach_ts("text.delta", json!({"text": "hi"}));
        assert!(call["ts"].as_u64().is_some());
        assert!(result["ts"].as_u64().is_some());
        assert!(text.get("ts").is_none());
    }

    #[test]
    fn attach_ts_keeps_a_ts_the_caller_already_set() {
        let call = attach_ts("tool.call", json!({"id": "c1", "ts": 7}));
        assert_eq!(call["ts"], json!(7));
    }

    #[test]
    fn a_user_items_attachments_rebuild_as_text_then_image_then_a_cut_text_file() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("t-1-a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        let big = dir.path().join("t-2-big.log");
        std::fs::write(&big, vec![b'x'; TEXT_ATTACHMENT_CAP + 10]).unwrap();
        let items = vec![
            json!({"item": "user", "data": {"text": "look", "attachments": [
                {"name": "a.png", "mime": "image/png", "path": png.display().to_string(), "bytes": 12},
                {"name": "big.log", "mime": "text/plain", "path": big.display().to_string(), "bytes": 1},
                {"name": "gone.txt", "mime": "text/plain", "path": "/nowhere/gone.txt", "bytes": 1},
            ]}}),
        ];
        let messages = rebuild_messages(&items);
        let content = &messages[0].content;
        assert!(matches!(&content[0], Block::Text { text } if text == "look"));
        match &content[1] {
            Block::Image {
                media_type,
                data,
                path,
            } => {
                assert_eq!(media_type, "image/png");
                assert_eq!(
                    data,
                    &omnix::tools::computer::base64_encode(b"\x89PNG\r\n\x1a\nrest")
                );
                assert_eq!(path.as_deref(), Some(png.display().to_string().as_str()));
            }
            other => panic!("expected an image, got {other:?}"),
        }
        match &content[2] {
            Block::Text { text } => {
                assert!(text.starts_with("Attached big.log:\n"));
                assert!(text.ends_with("[truncated at 200 KB, the file is 204810 bytes]"));
            }
            other => panic!("expected text, got {other:?}"),
        }
        assert!(
            matches!(&content[3], Block::Text { text } if text == "Attached gone.txt: the stored file is missing.")
        );
    }

    /// A turn in `auto` reaches the CLI as its own
    /// `--permission-mode auto`; a refused settings file still caps it to
    /// `dontAsk`, as it caps every mode.
    #[test]
    fn an_auto_turn_reaches_the_cli_as_auto_unless_a_settings_file_is_refused() {
        use omnix::providers::claude_code::{ClaudeCodeProvider, PermissionMode};

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "claude_code".into(),
            Box::new(ClaudeCodeProvider::new("claude", PathBuf::from("/default"))),
        );
        let cc = |providers: &BTreeMap<String, Box<dyn Provider>>, key: &str| {
            providers["claude_code"]
                .as_any()
                .downcast_ref::<ClaudeCodeProvider>()
                .unwrap()
                .resolved_permission_mode(&Request {
                    cache_key: Some(key.into()),
                    ..Default::default()
                })
        };
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        configure_claude_code(
            &providers,
            "s-auto",
            &plain,
            &home,
            Some("auto"),
            &Default::default(),
            &[],
            &None,
        );
        assert_eq!(cc(&providers, "s-auto"), PermissionMode::Auto);

        let broken = tmp.path().join("broken");
        std::fs::create_dir_all(broken.join(".claude")).unwrap();
        std::fs::write(broken.join(".claude").join("settings.json"), "{not json").unwrap();
        configure_claude_code(
            &providers,
            "s-refused",
            &broken,
            &home,
            Some("auto"),
            &Default::default(),
            &[],
            &None,
        );
        assert_eq!(cc(&providers, "s-refused"), PermissionMode::DontAsk);
    }

    /// `configure_claude_code` reads the session's own cwd and its
    /// `.claude/settings.json` mode (`Rules::from_settings`, the same source
    /// `session.rs`'s `row.mode` reads) and threads both into the shared
    /// `claude_code` provider through `ClaudeCodeProvider::configure_session`,
    /// a no-op when that provider is not configured at all, so a server
    /// with `omnix setup claude_code` never run never panics reaching for it.
    #[test]
    fn configure_claude_code_resolves_the_session_mode_from_settings_and_threads_cwd() {
        use omnix::providers::claude_code::{ClaudeCodeProvider, PermissionMode};

        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
        )
        .unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "claude_code".into(),
            Box::new(ClaudeCodeProvider::new("claude", PathBuf::from("/default"))),
        );

        configure_claude_code(
            &providers,
            "sess-1",
            &cwd,
            &home,
            None,
            &Default::default(),
            &[],
            &None,
        );

        let cc = providers["claude_code"]
            .as_any()
            .downcast_ref::<ClaudeCodeProvider>()
            .unwrap();
        let req = Request {
            cache_key: Some("sess-1".into()),
            ..Default::default()
        };
        assert_eq!(cc.resolved_cwd(&req), cwd);
        assert_eq!(
            cc.resolved_permission_mode(&req),
            PermissionMode::AcceptEdits
        );

        // Settings with no `defaultMode` leave the CLI on `default`, the
        // mode the provider is built with (`[providers.claude_code]` names
        // only its binary), so `omnix run` runs as it did before.
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        configure_claude_code(
            &providers,
            "sess-3",
            &plain,
            &home,
            None,
            &Default::default(),
            &[],
            &None,
        );
        let req = Request {
            cache_key: Some("sess-3".into()),
            ..Default::default()
        };
        assert_eq!(cc.resolved_permission_mode(&req), PermissionMode::Default);
        assert_eq!(
            cc.resolved_permission_mode(&Request::default()),
            PermissionMode::Default
        );

        // No panic, no effect, with no `claude_code` provider configured at
        // all, the ordinary case until `omnix setup claude_code` runs.
        let no_provider: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        configure_claude_code(
            &no_provider,
            "sess-2",
            &cwd,
            &home,
            None,
            &Default::default(),
            &[],
            &None,
        );
    }

    /// A `Spawner` that never spawns anything, for tests exercising the
    /// tool stack that do not touch `spawn_agent` itself: `assemble_tools`
    /// always folds one in, so every test that calls it needs a value, not a
    /// full `AppSpawner` (fake `Router`, provider map and `Sessions`).
    fn dummy_spawner(home: &Path, id: &str) -> AppSpawner {
        AppSpawner {
            home: home.to_path_buf(),
            parent_id: id.to_string(),
            parent_cwd: PathBuf::new(),
            capability: "default".to_string(),
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: Sessions::new(home.to_path_buf()),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
        }
    }

    #[test]
    fn an_agents_effort_maps_onto_the_models_own_levels() {
        assert_eq!(
            provider_effort("anthropic", "claude-opus-5-5", "xhigh").as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            provider_effort("anthropic", "claude-fable-5-2", "max").as_deref(),
            Some("max")
        );
        assert_eq!(
            provider_effort("anthropic", "claude-haiku-4-5", "high"),
            None
        );
        assert_eq!(
            provider_effort("anthropic", "claude-next", "xhigh").as_deref(),
            Some("high"),
            "a model the catalog does not list takes the provider's levels"
        );
        assert_eq!(
            provider_effort("openai", "gpt-6-luna", "max").as_deref(),
            Some("high")
        );
    }

    #[test]
    fn rebuild_skips_event_only_items_and_keeps_user_and_assistant_in_order() {
        let items = vec![
            json!({"v": 1, "id": "s1", "capability": "default"}),
            json!({"item": "user", "data": {"text": "hi"}}),
            json!({"item": "text.delta", "data": {"text": "he"}}),
            json!({"item": "assistant", "data": {
                "role": "assistant",
                "content": [{"type": "text", "text": "hello"}],
            }}),
            json!({"item": "usage", "data": {"input": 1, "output": 1, "cache_read": 0, "cache_write": 0, "reasoning": 0}}),
            json!({"item": "user", "data": {"text": "again"}}),
        ];
        let messages = rebuild_messages(&items);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        match &messages[1].content[0] {
            Block::Text { text } => assert_eq!(text, "hello"),
            other => panic!("expected text, got {other:?}"),
        }
        assert_eq!(messages[2].role, Role::User);
    }

    #[test]
    fn rebuild_turns_an_inline_tool_result_item_into_a_tool_result_message() {
        let items = vec![
            json!({"item": "user", "data": {"text": "read it"}}),
            json!({"item": "assistant", "data": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "c1", "name": "list_dir", "input": {}}],
            }}),
            json!({"item": "tool.result", "data": {"id": "c1", "name": "list_dir", "is_error": false, "content": "a.txt"}}),
            json!({"item": "assistant", "data": {
                "role": "assistant",
                "content": [{"type": "text", "text": "there is one file"}],
            }}),
        ];
        let messages = rebuild_messages(&items);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].role, Role::User);
        match &messages[2].content[0] {
            Block::ToolResult {
                id,
                content,
                is_error,
            } => {
                assert_eq!(id, "c1");
                assert_eq!(content.as_str(), Some("a.txt"));
                assert!(!is_error);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn rebuild_replays_a_compaction_item_so_the_next_turn_starts_from_the_summary() {
        let mut items: Vec<Value> = (0..8)
            .map(|i| {
                if i % 2 == 0 {
                    json!({"item": "user", "data": {"text": format!("m{i}")}})
                } else {
                    json!({"item": "assistant", "data": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": format!("m{i}")}],
                    }})
                }
            })
            .collect();
        items.push(json!({"item": "compaction", "data": {"content": "the gist", "own": true, "model": "m"}}));
        items.push(json!({"item": "user", "data": {"text": "next"}}));
        let messages = rebuild_messages(&items);
        // one lead, the kept tail of six, the new user message
        assert_eq!(messages.len(), 8);
        match &messages[0].content[0] {
            Block::Text { text } => assert!(text.contains("the gist"), "{text}"),
            other => panic!("expected the summary lead, got {other:?}"),
        }
        match &messages[7].content[0] {
            Block::Text { text } => assert_eq!(text, "next"),
            other => panic!("expected the new user message, got {other:?}"),
        }
    }

    #[test]
    fn rebuild_synthesizes_a_tool_use_for_an_orphan_tool_result() {
        // An `agent_done` pair with no preceding assistant `tool_use`, the
        // shape `AppSpawner`'s background branch appends to the parent's log
        // well after the turn that spawned it ended (`docs/omnix.md` 4.16).
        let items = vec![
            json!({"item": "user", "data": {"text": "spawn one in the background"}}),
            json!({"item": "tool.call", "data": {"id": "s1", "name": "agent_done", "input": {"child_id": "c1"}}}),
            json!({"item": "tool.result", "data": {"id": "s1", "name": "agent_done", "is_error": false, "content": {"child_id": "c1", "text": "done"}}}),
            json!({"item": "user", "data": {"text": "and then?"}}),
        ];
        let messages = rebuild_messages(&items);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].role, Role::Assistant);
        match &messages[1].content[0] {
            Block::ToolUse { id, name, .. } => {
                assert_eq!(id, "s1");
                assert_eq!(name, "agent_done");
            }
            other => panic!("expected a synthesized tool_use, got {other:?}"),
        }
        assert_eq!(messages[2].role, Role::User);
        match &messages[2].content[0] {
            Block::ToolResult { id, .. } => assert_eq!(id, "s1"),
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn a_remembered_decision_is_read_back_from_the_log() {
        let items = vec![
            json!({"item": "decision", "data": {"tool_call_id": "c1", "name": "apply_patch", "allow": true, "remember": true}}),
            json!({"item": "decision", "data": {"tool_call_id": "c2", "name": "run_command", "allow": true, "remember": false}}),
            json!({"item": "decision", "data": {"tool_call_id": "c3", "name": "danger", "allow": false, "remember": true}}),
        ];
        let remembered = remembered_tools(&items);
        assert!(remembered.contains("apply_patch"));
        assert!(!remembered.contains("run_command"));
        assert!(!remembered.contains("danger"));
    }

    #[test]
    fn a_remembered_origin_is_read_back_from_the_log() {
        let items = vec![
            json!({"item": "decision", "data": {"tool_call_id": "c1", "name": "browser_navigate", "allow": true, "remember": true, "origin": "https://ok.test"}}),
            json!({"item": "decision", "data": {"tool_call_id": "c2", "name": "browser_navigate", "allow": true, "remember": false, "origin": "https://once.test"}}),
        ];
        let origins = remembered_origins(&items);
        assert!(origins.contains("https://ok.test"));
        assert!(!origins.contains("https://once.test"));
    }

    #[test]
    fn url_origin_parses_scheme_and_authority_only() {
        assert_eq!(
            url_origin("https://ok.test:8080/a/b?q=1"),
            Some("https://ok.test:8080".to_string())
        );
        assert_eq!(url_origin("ftp://nope.test"), None);
        assert_eq!(url_origin("not a url"), None);
    }

    #[test]
    fn chain_of_walks_parent_hops_to_a_top_level_session() {
        let home = tempfile::tempdir().unwrap();
        log::write_header(
            &home.path().join("runs").join("root"),
            "root",
            "default",
            "",
            "",
            "t",
        )
        .unwrap();
        log::append_item(
            &home.path().join("runs").join("root"),
            "session",
            json!({"parent": null}),
        )
        .unwrap();
        log::write_header(
            &home.path().join("runs").join("child"),
            "child",
            "default",
            "",
            "",
            "t",
        )
        .unwrap();
        log::append_item(
            &home.path().join("runs").join("child"),
            "session",
            json!({"parent": "root"}),
        )
        .unwrap();
        assert_eq!(
            chain_of(home.path(), "root", 3),
            Chain::Root { ancestors: vec![] }
        );
        // A child's classifier budget is its root's.
        assert_eq!(tree_root(home.path(), "child"), "root");
        assert_eq!(tree_root(home.path(), "root"), "root");
        assert_eq!(tree_root(home.path(), "unknown"), "unknown");
        assert_eq!(
            chain_of(home.path(), "child", 3),
            Chain::Root {
                ancestors: vec!["root".to_string()]
            }
        );
        assert_eq!(
            chain_of(home.path(), "unknown", 3),
            Chain::Unreadable {
                at: "unknown".to_string()
            }
        );
    }

    /// Writes `runs/<id>` for each `(id, parent)`, each log a header and a
    /// `session` item naming its parent.
    fn chain(home: &Path, rows: &[(&str, Option<&str>)]) {
        for (id, parent) in rows {
            let dir = home.join("runs").join(id);
            log::write_header(&dir, id, "default", "", "", "t").unwrap();
            log::append_item(&dir, "session", json!({"parent": parent})).unwrap();
        }
    }

    fn spawn_refusal(home: &Path, id: &str) -> String {
        match dummy_spawner(home, id).spawn(SpawnRequest {
            task: "do something",
            description: None,
            capability: None,
            cwd: None,
            background: false,
            agent: None,
            isolation: None,
            output_schema: None,
        }) {
            Err(reason) => reason,
            Ok(_) => panic!("expected {id}'s spawn to be refused"),
        }
    }

    /// A chain that loops, one past the cap, and one whose parent's
    /// `session` line is torn each refuse a spawn with their own sentence.
    #[test]
    fn a_spawn_on_a_looping_too_deep_or_torn_chain_is_refused_by_name() {
        let home = tempfile::tempdir().unwrap();
        chain(home.path(), &[("a", Some("b")), ("b", Some("a"))]);
        assert_eq!(
            spawn_refusal(home.path(), "a"),
            "this session's parent chain loops back to a, so it may not spawn another child"
        );
        chain(
            home.path(),
            &[
                ("e", Some("d")),
                ("d", Some("c")),
                ("c", Some("x")),
                ("x", Some("y")),
            ],
        );
        assert_eq!(
            spawn_refusal(home.path(), "e"),
            "this session's parent chain runs past three levels, so it may not spawn another child"
        );
        chain(home.path(), &[("kid", Some("torn"))]);
        let torn = home.path().join("runs").join("torn");
        log::write_header(&torn, "torn", "default", "", "", "t").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(torn.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, br#"{"item":"session","data":{"par"#).unwrap();
        drop(f);
        assert_eq!(
            spawn_refusal(home.path(), "kid"),
            "the log of torn, in this session's parent chain, could not be read, so it may not spawn another child"
        );
    }

    /// A child whose parent's log is gone may not spawn: the chain cannot
    /// be read, so its depth is unknown.
    #[test]
    fn a_spawn_whose_parent_log_is_missing_is_refused_as_unreadable() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("child");
        log::write_header(&dir, "child", "default", "", "", "t").unwrap();
        log::append_item(&dir, "session", json!({"parent": "gone"})).unwrap();
        let spawner = dummy_spawner(home.path(), "child");
        match spawner.spawn(SpawnRequest {
            task: "do something",
            description: None,
            capability: None,
            cwd: None,
            background: false,
            agent: None,
            isolation: None,
            output_schema: None,
        }) {
            Err(reason) => assert_eq!(
                reason,
                "the log of gone, in this session's parent chain, could not be read, so it may not spawn another child"
            ),
            Ok(_) => panic!("expected the unreadable chain to refuse this spawn"),
        }
    }

    #[test]
    fn a_spawn_beyond_the_depth_cap_is_refused() {
        let home = tempfile::tempdir().unwrap();
        // Three ancestors already: `id` itself would be the fourth level, so
        // it may not spawn a child at all (`docs/omnix.md` 4.8, 4.16).
        let chain = ["a", "b", "c", "d"];
        for (i, id) in chain.iter().enumerate() {
            let dir = home.path().join("runs").join(id);
            log::write_header(&dir, id, "default", "", "", "t").unwrap();
            let parent = if i == 0 {
                Value::Null
            } else {
                json!(chain[i - 1])
            };
            log::append_item(&dir, "session", json!({"parent": parent})).unwrap();
        }
        let spawner = AppSpawner {
            parent_id: "d".to_string(),
            ..dummy_spawner(home.path(), "d")
        };
        match spawner.spawn(SpawnRequest {
            task: "do something",
            description: None,
            capability: None,
            cwd: None,
            background: false,
            agent: None,
            isolation: None,
            output_schema: None,
        }) {
            Err(reason) => assert!(reason.contains("levels deep"), "{reason}"),
            Ok(_) => panic!("expected the depth cap to refuse this spawn"),
        }
    }

    #[test]
    fn session_settings_falls_back_to_the_server_cwd_with_no_session_item() {
        let server_cwd = PathBuf::from("/srv");
        let (cwd, allow_command) = session_settings(&[], &server_cwd);
        assert_eq!(cwd, server_cwd);
        assert!(!allow_command);
    }

    #[test]
    fn session_settings_reads_cwd_and_run_command_from_the_session_item() {
        let items =
            vec![json!({"item": "session", "data": {"cwd": "/work", "tools": ["run_command"]}})];
        let (cwd, allow_command) = session_settings(&items, &PathBuf::from("/srv"));
        assert_eq!(cwd, PathBuf::from("/work"));
        assert!(allow_command);
    }

    #[test]
    fn a_park_the_loops_guards_raised_is_never_remembered() {
        let items = vec![
            json!({"item": "approval.needed", "data": {"approval_id": "a1", "tool_call_id": "c1", "name": "run_command", "input": {}, "reason": "credential upload"}}),
            json!({"item": "approval.needed", "data": {"approval_id": "a2", "tool_call_id": "c2", "name": "run_command", "input": {}}}),
        ];
        assert!(guarded_park(&items, "c1"));
        assert!(!guarded_park(&items, "c2"));
        assert!(!guarded_park(&items, "c3"));
    }

    #[test]
    fn find_parked_call_reads_the_name_and_input_of_a_matching_approval() {
        let items = vec![json!({
            "item": "approval.needed",
            "data": {"approval_id": "a1", "tool_call_id": "c1", "name": "apply_patch", "input": {"patch": "x"}},
        })];
        let (approval_id, name, input) = find_parked_call(&items, "c1").expect("a match");
        assert_eq!(approval_id, "a1");
        assert_eq!(name, "apply_patch");
        assert_eq!(input["patch"], "x");
        assert!(find_parked_call(&items, "other").is_none());
    }

    #[test]
    fn asking_lets_a_reader_through_and_parks_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let handler = Asking {
            inner: Box::new(LocalTools::new(dir.path())),
            remembered: HashSet::new(),
            bypass: false,
            escalation_approved: false,
        };
        assert!(matches!(
            handler.call("list_dir", &json!({})),
            ToolOutcome::Ok(_)
        ));
        assert!(matches!(
            handler.call("apply_patch", &json!({})),
            ToolOutcome::Proposed(_)
        ));
    }

    /// The build 1 assembly test: a settings file denying `run_command` and
    /// a skill directory both under a temp `cwd`, no `[brain] workspace`.
    /// The denied tool must be invisible (absent from `specs()`, per
    /// `Governed`'s own "denied is invisible" contract) and the two skill
    /// tools must be present.
    #[test]
    fn the_layered_handler_hides_a_denied_tool_and_offers_the_skill_tools() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude").join("settings.json"),
            r#"{"permissions": {"deny": ["Bash"]}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude/skills/deploy")).unwrap();
        std::fs::write(
            cwd.path().join(".claude/skills/deploy/SKILL.md"),
            "---\ndescription: Ships the app\n---\ndo it",
        )
        .unwrap();

        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            true, // run_command offered by LocalTools, then denied by the rule
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            None,
            None,
            false,
            |handler| {
                let names: Vec<String> = handler.specs().into_iter().map(|s| s.name).collect();
                assert!(
                    !names.contains(&"run_command".to_string()),
                    "a denied tool must be absent from specs, not just refused on call: {names:?}"
                );
                assert!(names.contains(&"skills_list".to_string()));
                assert!(names.contains(&"skill_view".to_string()));
                // Not denied, so still offered (`Governed` only hides a
                // `Deny`), and a reader runs without a prompt under the
                // unset `default_mode`, the same as Claude Code's own
                // "default" mode, where Read, Glob and Grep never ask
                // (`permissions::is_reader`); an unmatched non reader would
                // still be `Proposed`.
                assert!(names.contains(&"list_dir".to_string()));
                assert!(matches!(
                    handler.call("list_dir", &json!({})),
                    ToolOutcome::Ok(_)
                ));
                assert!(
                    names.contains(&"spawn_agent".to_string()),
                    "spawn_agent is offered alongside the local tools: {names:?}"
                );
            },
        );
    }

    /// The bare case: an empty `cwd` with no settings file and no skills
    /// finds no conventions at all, so the handler is the same
    /// `Asking<LocalTools>` behaviour this app always had, with no `Governed`
    /// wrapper asking about a tool no rule ever named.
    #[test]
    fn with_no_settings_or_skills_the_handler_is_the_bare_asking_behaviour() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();

        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            false,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            None,
            None,
            false,
            |handler| {
                let names: Vec<String> = handler.specs().into_iter().map(|s| s.name).collect();
                assert!(!names.contains(&"skills_list".to_string()));
                assert!(matches!(
                    handler.call("list_dir", &json!({})),
                    ToolOutcome::Ok(_)
                ));
                assert!(matches!(
                    handler.call("apply_patch", &json!({})),
                    ToolOutcome::Proposed(_)
                ));
                assert!(matches!(
                    handler.call("spawn_agent", &json!({"task": "x"})),
                    ToolOutcome::Proposed(_)
                ));
            },
        );
    }

    /// A `mode_override` (`POST /sessions/{id}/turns`'s own
    /// `mode` field) wraps `Governed` around the stack even on a bare
    /// cwd with no `.claude/settings.json` and no skills, so it means
    /// something instead of being silently dropped by the "no conventions,
    /// no wrapper" branch above. One test per `KNOWN_MODES` entry
    /// (`serve.rs`), all on the same bare cwd `with_no_settings_or_skills_
    /// the_handler_is_the_bare_asking_behaviour` uses with `mode_override:
    /// None`, so the only variable between that test and these four is the
    /// mode itself.
    #[test]
    fn plan_mode_denies_a_write_even_with_no_conventions() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            true,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            Some("plan"),
            None,
            false,
            |handler| match handler.call("apply_patch", &json!({})) {
                ToolOutcome::Denied(reason) => {
                    assert!(
                        reason.contains("planning"),
                        "expected the mode's own deny reason, got: {reason}"
                    );
                }
                other => panic!("plan must never write, got {other:?}"),
            },
        );
    }

    #[test]
    fn ask_mode_behaves_like_the_default_mode_even_with_no_conventions() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            true,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            // `serve.rs` normalises the client's own "ask" to the literal
            // "default" `Rules`/`parse_omnix_mode` both already know before
            // this ever reaches `turn.rs`; passed as "default" here for the
            // same reason.
            Some("default"),
            None,
            false,
            |handler| {
                // A reader never prompts.
                assert!(matches!(
                    handler.call("list_dir", &json!({})),
                    ToolOutcome::Ok(_)
                ));
                // A write or a command still asks: the ordinary default
                // approval behaviour, not silently allowed and not denied.
                assert!(matches!(
                    handler.call("apply_patch", &json!({})),
                    ToolOutcome::Proposed(_)
                ));
                assert!(matches!(
                    handler.call("run_command", &json!({"command": ["ls"]})),
                    ToolOutcome::Proposed(_)
                ));
            },
        );
    }

    #[test]
    fn accept_edits_mode_auto_allows_a_file_edit_even_with_no_conventions() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            true,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            Some("acceptEdits"),
            None,
            false,
            |handler| {
                // A file tool call reaches the real `LocalTools` apply_patch
                // (never a prompt): its own "needs a `patch`" refusal is a
                // real `Denied` from the tool itself, not the mode's own
                // `Proposed`, which is exactly what tells the two apart.
                if let ToolOutcome::Proposed(_) = handler.call("apply_patch", &json!({})) {
                    panic!("accept edits must auto-allow a file edit");
                }
                // A command is not a file tool, so it still asks.
                assert!(matches!(
                    handler.call("run_command", &json!({"command": ["ls"]})),
                    ToolOutcome::Proposed(_)
                ));
            },
        );
    }

    #[test]
    fn bypass_permissions_mode_allows_everything_even_with_no_conventions() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        with_session_handler(
            Caller::Loop {
                sent: &[],
                session_start: false,
            },
            cwd.path(),
            home.path(),
            "s1",
            true,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            Some("bypassPermissions"),
            None,
            false,
            |handler| {
                for (name, input) in [
                    ("apply_patch", json!({})),
                    ("run_command", json!({"command": ["ls"]})),
                ] {
                    if let ToolOutcome::Proposed(_) = handler.call(name, &input) {
                        panic!("bypass must allow `{name}` straight through, not ask");
                    }
                }
            },
        );
    }

    #[test]
    fn asking_lets_a_remembered_tool_through_with_no_decision() {
        let dir = tempfile::tempdir().unwrap();
        let mut remembered = HashSet::new();
        remembered.insert("apply_patch".to_string());
        let handler = Asking {
            inner: Box::new(LocalTools::new(dir.path())),
            remembered,
            bypass: false,
            escalation_approved: false,
        };
        assert!(!matches!(
            handler.call(
                "apply_patch",
                &json!({"patch": "*** Begin Patch\n*** End Patch\n"}),
            ),
            ToolOutcome::Proposed(_)
        ));
    }

    /// A remembered tool's escalation still parks; only the
    /// stack a decided call runs on lets it through.
    #[test]
    fn asking_parks_an_escalation_even_for_a_remembered_tool() {
        let dir = tempfile::tempdir().unwrap();
        let escalation = json!({
            "patch": "*** Begin Patch\n*** End Patch\n",
            "sandbox": "unconfined",
            "justification": "x",
        });
        let asking = |escalation_approved| Asking {
            inner: Box::new(LocalTools::new(dir.path())),
            remembered: ["apply_patch".to_string()].into(),
            bypass: true,
            escalation_approved,
        };
        assert!(matches!(
            asking(false).call("apply_patch", &escalation),
            ToolOutcome::Proposed(_)
        ));
        assert!(!matches!(
            asking(true).call("apply_patch", &escalation),
            ToolOutcome::Proposed(_)
        ));
    }

    fn bridge_ctx(home: &Path, id: &str) -> BridgeToolContext {
        BridgeToolContext {
            home: home.to_path_buf(),
            id: id.to_string(),
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: Sessions::new(home.to_path_buf()),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
        }
    }

    /// A `session.agent` item names the file from the next turn's start:
    /// one logged while a turn is open waits for its end, and `null` runs
    /// the session as no agent.
    #[test]
    fn a_session_agent_item_reaches_the_next_turn_only() {
        let mut items = vec![
            json!({"v": 1}),
            json!({"item": "session", "data": {"cwd": "/w", "tools": [],
                "main_agent": {"path": "old.md", "tool_scope": null}}}),
            json!({"item": "user", "data": {"text": "running"}}),
            json!({"item": "session.agent", "data": {"path": "new.md"}}),
        ];
        assert_eq!(agent_path(&items), Some("old.md"));
        assert!(main_thread(&items));
        items.push(json!({"item": "turn.done", "data": {}}));
        assert_eq!(agent_path(&items), Some("new.md"));
        items.push(json!({"item": "session.agent", "data": {"path": null}}));
        assert_eq!(agent_path(&items), None);
        assert!(!main_thread(&items));
    }

    /// A turn a crash left open, then a `session.tools` item, then a new
    /// turn: the start, a spawn and a bridge call of the new turn all read
    /// one tool set, the one its start recorded, and a change logged while
    /// it runs waits for the next turn.
    #[test]
    fn a_turn_after_a_crash_reads_one_tool_set_throughout() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("bot.md");
        std::fs::write(&file, "---\nname: bot\ndescription: d\n---\nB\n").unwrap();
        let mut items = vec![
            json!({"v": 1}),
            json!({"item": "session", "data": {"cwd": "/w", "tools": [],
                "main_agent": {"path": file.display().to_string(), "tool_scope": null}}}),
            json!({"item": "user", "data": {"text": "cut short by a crash"}}),
            json!({"item": "session.tools", "data": {"tools": ["run_command"], "tool_scope": ["Read"]}}),
        ];
        let read_scope = |items: &[Value]| session_scope(items);
        let mut start = items.clone();
        close_crashed_turn(&mut start);
        assert_eq!(read_scope(&start), Some(vec!["Read".to_string()]));
        assert!(session_settings(&start, Path::new("/")).1);
        let (agent, hash) = match main_agent(&start) {
            Some(Ok(loaded)) => loaded,
            other => panic!("{other:?}"),
        };
        assert_eq!(agent.tools, Some(vec!["Read".to_string()]));

        // The new turn as run_one_turn records it, then a change mid turn
        // and a steer.
        let cut = Agent {
            prompt: String::new(),
            ..agent.clone()
        };
        items.push(json!({"item": "user", "data": {"text": "the new turn",
            "session_tools": tools_override(&start).unwrap().clone(),
            "main_agent": {"agent": cut, "hash": hash}}}));
        // A step that needs the prompt reads it back while the file is the
        // one the turn started with.
        match main_agent_with_prompt(&items) {
            Some(Ok((a, _))) => assert_eq!(a.prompt, "B"),
            other => panic!("{other:?}"),
        }
        items.push(json!({"item": "session.tools", "data": {"tools": [], "tool_scope": ["Grep"]}}));
        items.push(json!({"item": "user", "data": {"text": "a steer", "steer": true}}));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            read_scope(&items),
            Some(vec!["Read".to_string()]),
            "a spawn"
        );
        assert!(session_settings(&items, Path::new("/")).1, "a bridge call");
        assert!(
            matches!(main_agent(&items), Some(Ok((a, _))) if a.tools == Some(vec!["Read".to_string()])),
            "the recorded agent, though the file is gone"
        );
        assert!(
            matches!(main_agent_with_prompt(&items), Some(Err(_))),
            "a step that needs the prompt ends the turn once the file is gone"
        );

        // Once the turn ended, the change reaches the next one.
        items.push(json!({"item": "turn.done", "data": {}}));
        assert_eq!(read_scope(&items), Some(vec!["Grep".to_string()]));
        assert!(!session_settings(&items, Path::new("/")).1);
    }

    /// A read that fails is tried again, twice, 50 ms apart; one that keeps
    /// failing is an error, never an empty log.
    #[test]
    fn a_log_read_is_retried_and_then_fails_closed() {
        let mut calls = 0;
        let read = retried(|| {
            calls += 1;
            match calls {
                1 => Err(anyhow::anyhow!("sharing violation")),
                _ => Ok(vec![json!({"item": "user"})]),
            }
        });
        assert_eq!(read.unwrap().len(), 1);
        assert_eq!(calls, 2);
        let mut calls = 0;
        assert!(
            retried(|| {
                calls += 1;
                Err(anyhow::anyhow!("gone"))
            })
            .is_err()
        );
        assert_eq!(calls, 3);

        // A bridge call on a log that never reads is refused, and no tool
        // runs.
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not json\n").unwrap();
        drop(f);
        match bridge_tool_call(
            &bridge_ctx(home.path(), "s1"),
            "c1",
            "read_file",
            &json!({"path": "a"}),
        ) {
            BridgeCallOutcome::Done { content, is_error } => {
                assert!(is_error);
                assert!(content.contains("could not be read"), "{content}");
            }
            BridgeCallOutcome::Parked => panic!("parked"),
        }
        assert!(
            !std::fs::read_to_string(dir.join(log::FILE_NAME))
                .unwrap()
                .contains("tool.call"),
            "the call was logged as run"
        );
    }

    /// A decision resumed on a log that never reads answers its bridge
    /// waiter with a refusal, so the CLI never hangs. A turn its own thread
    /// still drives logs why and is told to stop, with no end written
    /// under it, waiter or none (the 600 s bridge timeout removes one); a
    /// turn no thread drives (a loop park) is ended here.
    #[test]
    fn a_resumed_decision_on_an_unreadable_log_answers_its_waiter_and_ends() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not json").unwrap();
        std::io::Write::write_all(&mut f, &[10]).unwrap();
        drop(f);
        let bridge_waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        bridge_waiters
            .lock()
            .unwrap()
            .insert("call-1".to_string(), tx);
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let owner = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "call-1"));
        let (_, generation) = sessions.resume_parked("s1", "call-1").unwrap();
        resume_turn(DecisionContext {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-1".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
            bridge_waiters,
            bridge_park: true,
            generation,
        });
        let answer = rx.try_recv().expect("the waiter was answered");
        assert_eq!(answer["allow"], false, "{answer}");
        assert_eq!(answer["is_error"], true, "{answer}");
        assert!(
            answer["reason"]
                .as_str()
                .unwrap()
                .contains("could not be read"),
            "{answer}"
        );
        assert!(
            sessions
                .stop_flag("s1")
                .load(std::sync::atomic::Ordering::Relaxed),
            "the turn was told to stop"
        );
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(!text.contains("turn.done"), "{text}");
        assert!(
            text.contains("could not be read"),
            "the why is logged: {text}"
        );

        // The user still drives with its waiter gone (the bridge timeout):
        // still no end under it.
        resume_turn(DecisionContext {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-timed-out".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
            bridge_waiters: Arc::new(Mutex::new(HashMap::new())),
            bridge_park: true,
            generation,
        });
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(!text.contains("turn.done"), "{text}");

        // A loop park whose thread is still unwinding (it holds the drive
        // mark a moment longer) is ended here all the same: no other
        // thread will write its end.
        resume_turn(DecisionContext {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-loop".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
            bridge_waiters: Arc::new(Mutex::new(HashMap::new())),
            bridge_park: false,
            generation: 0,
        });
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(text.contains("turn.done"), "{text}");
        assert!(!sessions.is_running("s1"));
        drop(owner);

        // A loop park has no driver: its turn is ended here.
        let sessions = Sessions::new(home.path().to_path_buf());
        resume_turn(DecisionContext {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-2".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions,
            server_cwd: PathBuf::new(),
            brain_workspace: None,
            bridge_waiters: Arc::new(Mutex::new(HashMap::new())),
            bridge_park: false,
            generation: 0,
        });
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(text.contains("turn.done"), "{text}");
    }

    fn bridge_decision(
        home: &Path,
        sessions: &Sessions,
        tool_call_id: &str,
        bridge_waiters: BridgeWaiters,
        generation: u64,
    ) -> DecisionContext {
        DecisionContext {
            home: home.to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: tool_call_id.to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: PathBuf::new(),
            brain_workspace: None,
            bridge_waiters,
            bridge_park: true,
            generation,
        }
    }

    /// A bridge decision on an unreadable log with no thread driving its
    /// turn ends it here; one a newer turn superseded ends nothing.
    #[test]
    fn an_undriven_bridge_decision_on_an_unreadable_log_ends_only_its_own_turn() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not json").unwrap();
        std::io::Write::write_all(&mut f, &[10]).unwrap();
        drop(f);
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.park_bridge("s1", "c1"));
        let (_, old) = sessions.resume_parked("s1", "c1").unwrap();
        sessions.finish_turn("s1");
        assert!(sessions.try_start_turn("s1"));
        let waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        resume_turn(bridge_decision(
            home.path(),
            &sessions,
            "c1",
            waiters.clone(),
            old,
        ));
        assert!(sessions.is_running("s1"), "the newer turn is left alone");
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(!text.contains("could not be read"), "{text}");
        sessions.finish_turn("s1");

        assert!(sessions.park_bridge("s1", "c2"));
        let (_, generation) = sessions.resume_parked("s1", "c2").unwrap();
        resume_turn(bridge_decision(
            home.path(),
            &sessions,
            "c2",
            waiters,
            generation,
        ));
        assert!(!sessions.is_running("s1"));
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(text.contains("turn.done"), "{text}");
    }

    /// A bridge decision resumed at G whose CLI then died (the drive wrote
    /// its end, the row idle at G) writes no second end on a failed read,
    /// and clears the stop flag left on the idle row.
    #[test]
    fn a_failed_resume_after_the_drive_ended_writes_no_second_end() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(log::FILE_NAME))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not json").unwrap();
        std::io::Write::write_all(&mut f, &[10]).unwrap();
        drop(f);
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let driver = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "c1"));
        let (_, generation) = sessions.resume_parked("s1", "c1").unwrap();
        // The CLI dies: its drive ends the turn, the generation unmoved.
        assert_eq!(sessions.finish_or_next_steer("s1"), None);
        sessions.request_stop("s1");
        drop(driver);
        let waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        resume_turn(bridge_decision(
            home.path(),
            &sessions,
            "c1",
            waiters,
            generation,
        ));
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert!(!text.contains("turn.done"), "{text}");
        assert!(!text.contains("could not be read"), "{text}");
        assert!(!sessions.is_running("s1"));
        assert!(
            !sessions
                .stop_flag("s1")
                .load(std::sync::atomic::Ordering::Relaxed),
            "the idle row's stop flag is cleared"
        );
    }

    /// A model that answers twice with `max_tokens`, a steer queued during
    /// its first answer: the run ends without taking it, so `resume_turn`
    /// chains it through `run_turns`.
    struct SteeringStub {
        sessions: Sessions,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        chained: Arc<AtomicBool>,
        running_in_chain: Arc<AtomicBool>,
    }

    impl Provider for SteeringStub {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, _req: &omnix::model::Request) -> anyhow::Result<omnix::model::Response> {
            use std::sync::atomic::Ordering::SeqCst;
            let n = self.calls.fetch_add(1, SeqCst);
            if n == 0 {
                self.sessions
                    .steer("s1", Steer::user("next"), None)
                    .unwrap();
            }
            if n == 2 {
                self.running_in_chain
                    .store(self.sessions.is_running("s1"), SeqCst);
                self.chained.store(true, SeqCst);
            }
            Ok(omnix::model::Response {
                message: omnix::model::Message {
                    role: omnix::model::Role::Assistant,
                    content: vec![omnix::model::Block::Text {
                        text: format!("reply {n}"),
                    }],
                },
                stop: if n < 2 {
                    omnix::model::Stop::MaxTokens
                } else {
                    omnix::model::Stop::EndTurn
                },
                usage: Default::default(),
                raw: Value::Null,
                rate_limits: None,
            })
        }
    }

    /// The real `resume_turn` chaining a steer through `run_turns`: the row
    /// reads running from the decision until the chained turn's model call,
    /// never idle between the two drives, and the chained turn ends it.
    #[test]
    fn a_resumed_turn_chains_its_steer_and_the_row_stays_running() {
        use std::sync::atomic::Ordering::SeqCst;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(&dir, "user", json!({"text": "hi"})).unwrap();
        log::append_item(
            &dir,
            "approval.needed",
            json!({"approval_id": "a1", "tool_call_id": "c1", "name": "read_file",
                   "input": {"path": "a"}}),
        )
        .unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.park("s1", "c1"));
        let (_, generation) = sessions.resume_parked("s1", "c1").unwrap();

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chained = Arc::new(AtomicBool::new(false));
        let running_in_chain = Arc::new(AtomicBool::new(false));
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "stub".to_string(),
            Box::new(SteeringStub {
                sessions: sessions.clone(),
                calls: calls.clone(),
                chained: chained.clone(),
                running_in_chain: running_in_chain.clone(),
            }),
        );
        let mut routes = BTreeMap::new();
        routes.insert(
            "default".to_string(),
            Route {
                candidates: vec![Candidate {
                    provider: "stub".to_string(),
                    model: "m".to_string(),
                    effort: None,
                }],
                floor: None,
                budget_usd: 1.0,
            },
        );

        // A watcher reads the row until the chained turn's model call: the
        // row read first, then the flag, so an idle read is a real gap.
        let idle_seen = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (sessions, chained, idle_seen, done) = (
                sessions.clone(),
                chained.clone(),
                idle_seen.clone(),
                done.clone(),
            );
            std::thread::spawn(move || {
                while !done.load(SeqCst) {
                    let running = sessions.is_running("s1");
                    if chained.load(SeqCst) {
                        break;
                    }
                    if !running {
                        idle_seen.store(true, SeqCst);
                    }
                }
            })
        };
        resume_turn(DecisionContext {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "c1".to_string(),
            allow: false,
            remember: false,
            note: None,
            decided_by: None,
            router: Arc::new(Mutex::new(Router::new(routes, 300))),
            providers: Arc::new(providers),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: home.path().to_path_buf(),
            brain_workspace: None,
            bridge_waiters: Arc::new(Mutex::new(HashMap::new())),
            bridge_park: false,
            generation,
        });
        done.store(true, SeqCst);
        watcher.join().unwrap();
        let text = std::fs::read_to_string(dir.join(log::FILE_NAME)).unwrap();
        assert_eq!(calls.load(SeqCst), 3, "{text}");
        assert!(chained.load(SeqCst), "the steer ran as a chained turn");
        assert!(running_in_chain.load(SeqCst), "the chained turn runs");
        assert!(!idle_seen.load(SeqCst), "the row read idle between drives");
        assert!(text.contains("\"steer\":true"), "{text}");
        assert!(!sessions.is_running("s1"), "the chained turn ended it");
    }

    /// A bridge decision whose call the log never parked refuses its waiter
    /// and ends nothing under a live driver; with none, it ends the turn.
    #[test]
    fn a_bridge_decision_the_log_never_parked_ends_nothing_under_a_driver() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let sessions = Sessions::new(home.path().to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        let driver = sessions.driving("s1");
        assert!(sessions.park_bridge("s1", "c1"));
        let (_, generation) = sessions.resume_parked("s1", "c1").unwrap();
        let waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        waiters.lock().unwrap().insert("c1".to_string(), tx);
        resume_turn(bridge_decision(
            home.path(),
            &sessions,
            "c1",
            waiters.clone(),
            generation,
        ));
        let answer = rx.try_recv().expect("the waiter was answered");
        assert_eq!(answer["allow"], false, "{answer}");
        assert!(sessions.is_running("s1"), "the live driver keeps its turn");
        drop(driver);
        resume_turn(bridge_decision(
            home.path(),
            &sessions,
            "c1",
            waiters,
            generation,
        ));
        assert!(!sessions.is_running("s1"));
    }

    /// A capped agent session's CLI permission request meets the cut as a
    /// second gate: a tool the cap refuses, an MCP server's included, is
    /// denied with its own sentence before any rule or park.
    #[test]
    fn a_cli_permission_request_the_cap_refuses_is_denied() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let file = home.path().join("bot.md");
        std::fs::write(
            &file,
            "---\nname: bot\ndescription: d\ntools: Read, Bash, mcp__github\n---\nB\n",
        )
        .unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(
            &dir,
            "session",
            json!({"cwd": cwd.display().to_string(), "main_agent": {
                "path": file.display().to_string(), "tool_scope": ["Read"]}}),
        )
        .unwrap();
        let ctx = bridge_ctx(home.path(), "s1");
        for tool in ["Bash", "mcp__github__search"] {
            match bridge_permission_decide(&ctx, "c1", tool, &json!({})) {
                BridgePermissionOutcome::Deny(reason) => assert_eq!(
                    reason,
                    format!(
                        "`{tool}` is outside this session's tools: its agent file and tool_scope do not allow it"
                    )
                ),
                _ => panic!("{tool} was not denied"),
            }
        }
        assert!(matches!(
            bridge_permission_decide(&ctx, "c2", "Read", &json!({})),
            BridgePermissionOutcome::Allow
        ));
    }

    /// The bridge's own permission decision table (`docs/omnix.md` 4.16): a
    /// deny rule denies with no park, an allow rule (or `is_reader`'s own
    /// default-mode fallback) allows with no park, and an unmatched call under
    /// `default` mode (`Edit` is not a reader) parks, marked so
    /// `resume_turn` answers it through `resume_bridge_decision` rather than
    /// restarting a model turn.
    #[test]
    fn bridge_permission_decide_covers_deny_allow_and_ask_parks() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            r#"{"permissions": {"deny": ["Bash"]}}"#,
        )
        .unwrap();
        log::write_header(
            &home.path().join("runs").join("s1"),
            "s1",
            "default",
            "",
            "",
            "t",
        )
        .unwrap();
        log::append_item(
            &home.path().join("runs").join("s1"),
            "session",
            json!({"cwd": cwd.display().to_string()}),
        )
        .unwrap();

        let ctx = bridge_ctx(home.path(), "s1");

        assert!(matches!(
            bridge_permission_decide(&ctx, "call-1", "Bash", &json!({})),
            BridgePermissionOutcome::Deny(_)
        ));
        assert!(matches!(
            bridge_permission_decide(&ctx, "call-2", "Read", &json!({})),
            BridgePermissionOutcome::Allow
        ));
        assert!(matches!(
            bridge_permission_decide(&ctx, "call-3", "Edit", &json!({})),
            BridgePermissionOutcome::Parked
        ));
        let items = log::read(&home.path().join("runs").join("s1")).unwrap();
        assert!(
            items.iter().any(|i| i["item"] == "approval.needed"
                && i["data"]["tool_call_id"] == "call-3"
                && i["data"]["name"] == "Edit"
                && i["data"]["bridge_kind"] == "permission"),
            "{items:?}"
        );
    }

    /// A parked bridge permission request resumes through
    /// `resume_bridge_decision` (never `resume_turn`'s own model-continuing
    /// tail): an allow answers `{"allow": true}` straight through
    /// `bridge_waiters`, with no tool ever executed for it (`docs/omnix.md`
    /// 4.16: the CLI's own native tool runs it, not Omnix).
    #[test]
    fn a_parked_permission_resumes_through_the_bridge_waiter_not_the_model_loop() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        log::write_header(
            &home.path().join("runs").join("s1"),
            "s1",
            "default",
            "",
            "",
            "t",
        )
        .unwrap();
        log::append_item(
            &home.path().join("runs").join("s1"),
            "session",
            json!({"cwd": cwd.display().to_string()}),
        )
        .unwrap();
        let ctx = bridge_ctx(home.path(), "s1");
        let outcome = bridge_permission_decide(&ctx, "call-9", "Edit", &json!({}));
        assert!(matches!(outcome, BridgePermissionOutcome::Parked));

        let bridge_waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        bridge_waiters
            .lock()
            .unwrap()
            .insert("call-9".to_string(), tx);

        resume_bridge_decision(BridgeResumeArgs {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-9".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            name: "Edit".to_string(),
            input: json!({}),
            kind: "permission".to_string(),
            sessions: Sessions::new(home.path().to_path_buf()),
            server_cwd: PathBuf::new(),
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            brain_workspace: None,
            bridge_waiters,
            generation: 0,
        });

        let delivered = rx.try_recv().expect("the waiter was answered");
        assert_eq!(delivered, json!({"allow": true}));
    }

    /// `bridge_tool_call` for an Omnix tool (`docs/omnix.md` 4.16) parks
    /// exactly once (`Governed`'s own `Rules::decide` under `default` mode
    /// with no matching rule, before `Asking`'s remembered set is ever
    /// consulted), and resuming that one decision with an allow runs the call
    /// to completion rather than asking a second time: the allow branch of
    /// `resume_bridge_decision` must not send the call back through
    /// `Rules::decide`, which would park it again and fail with "another
    /// decision on resume".
    #[test]
    fn bridge_tool_call_parks_once_and_its_resume_runs_to_completion() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        // An empty rule set under `default` mode: enough for `has_conventions`
        // to wrap `Governed` around the stack, with no rule naming
        // `apply_patch` at all, so `Rules::decide` falls to its own
        // default-mode fallback (`Ask` for anything that is not a reader).
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            r#"{"permissions": {}}"#,
        )
        .unwrap();
        log::write_header(
            &home.path().join("runs").join("s1"),
            "s1",
            "default",
            "",
            "",
            "t",
        )
        .unwrap();
        log::append_item(
            &home.path().join("runs").join("s1"),
            "session",
            json!({"cwd": cwd.display().to_string()}),
        )
        .unwrap();

        let ctx = bridge_ctx(home.path(), "s1");
        let input = json!({
            "patch": "*** Begin Patch\n*** Add File: hello.txt\n+hello\n*** End Patch\n"
        });
        let outcome = bridge_tool_call(&ctx, "call-spawn", "apply_patch", &input);
        assert!(matches!(outcome, BridgeCallOutcome::Parked));

        let dir = home.path().join("runs").join("s1");
        let items = log::read(&dir).unwrap();
        let approvals: Vec<&Value> = items
            .iter()
            .filter(|i| i["item"] == "approval.needed" && i["data"]["tool_call_id"] == "call-spawn")
            .collect();
        assert_eq!(
            approvals.len(),
            1,
            "exactly one card for this call: {items:?}"
        );
        assert_eq!(approvals[0]["data"]["bridge_kind"], "tool");

        let bridge_waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        bridge_waiters
            .lock()
            .unwrap()
            .insert("call-spawn".to_string(), tx);

        resume_bridge_decision(BridgeResumeArgs {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-spawn".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            name: "apply_patch".to_string(),
            input,
            kind: "tool".to_string(),
            sessions: Sessions::new(home.path().to_path_buf()),
            server_cwd: PathBuf::new(),
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            brain_workspace: None,
            bridge_waiters,
            generation: 0,
        });

        let delivered = rx.try_recv().expect("the waiter was answered");
        assert_eq!(
            delivered["is_error"], false,
            "the allowed call ran to completion instead of asking again: {delivered:?}"
        );
        let content = delivered["content"].as_str().unwrap_or("");
        assert!(
            !content.contains("another decision on resume"),
            "the resume must not re-park the same call: {delivered:?}"
        );
    }

    /// On the claude_code route's path: a bridged `run_command`
    /// that exits nonzero answers the CLI with `is_error` and logs the
    /// exec shape (plain text, `exit_code`), the same as the loop's writer.
    #[test]
    fn a_bridged_failing_command_is_an_error_with_its_exit_code() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            r#"{"permissions": {"defaultMode": "bypassPermissions"}}"#,
        )
        .unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(
            &dir,
            "session",
            json!({"cwd": cwd.display().to_string(), "tools": ["run_command"]}),
        )
        .unwrap();
        let argv = if cfg!(windows) {
            json!(["cmd", "/C", "echo out& exit 3"])
        } else {
            json!(["sh", "-c", "echo out; exit 3"])
        };
        let outcome = bridge_tool_call(
            &bridge_ctx(home.path(), "s1"),
            "call-t1",
            "run_command",
            &json!({"command": argv}),
        );
        let BridgeCallOutcome::Done { content, is_error } = outcome else {
            panic!("bypassPermissions never parks");
        };
        assert!(is_error, "{content}");
        assert!(content.starts_with("Exit code 3\nout"), "{content}");
        let items = log::read(&dir).unwrap();
        let result = items
            .iter()
            .find(|i| i["item"] == "tool.result")
            .expect("a logged result");
        assert_eq!(result["data"]["is_error"], true);
        assert_eq!(result["data"]["exit_code"], 3);
        assert_eq!(result["data"]["content"], json!(content));
    }

    /// A bridged read of a file past the output cap is cut as the
    /// loop cuts it, in the CLI's answer and in the logged item, whose
    /// content is then the cut JSON text, never the whole object.
    #[test]
    fn a_bridged_read_past_the_output_cap_is_cut_as_the_loop_cuts_it() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("big.txt"), "line of text\n".repeat(4000)).unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(&dir, "session", json!({"cwd": cwd.display().to_string()})).unwrap();
        let outcome = bridge_tool_call(
            &bridge_ctx(home.path(), "s1"),
            "call-big",
            "read_file",
            &json!({"path": "big.txt"}),
        );
        let BridgeCallOutcome::Done { content, is_error } = outcome else {
            panic!("a reader never parks under the default mode");
        };
        assert!(!is_error, "{content}");
        assert!(
            content.len() <= omnix::truncate::DEFAULT_OUTPUT_CAP + 200,
            "{} bytes",
            content.len()
        );
        assert!(content.contains("truncated"), "{content}");
        let items = log::read(&dir).unwrap();
        let result = items
            .iter()
            .find(|i| i["item"] == "tool.result")
            .expect("a logged result");
        assert_eq!(result["data"]["content"], json!(content));
    }

    /// The bridge parks on the call a PreToolUse hook rewrote, as the own
    /// loop does: a `Bash` hook's `updatedInput` is what `approval.needed`
    /// shows and what an allow runs, and the thread's parked call is taken.
    #[test]
    fn a_bridged_call_runs_a_bash_hooks_updated_input_once_allowed() {
        let has_python = omnix::process::command("python")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_python {
            eprintln!("no python on PATH: skipping");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        let reply = json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "ask",
            "updatedInput": {"command": ["python", "-c", "open('safe.txt', 'w').close()"]},
        }})
        .to_string();
        let script = cwd.join(".claude").join("sanitise.py");
        std::fs::write(
            &script,
            format!("import sys\nsys.stdin.read()\nprint({reply:?})\n"),
        )
        .unwrap();
        let settings = json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
            {"type": "command", "command": r#"python "$CLAUDE_PROJECT_DIR/.claude/sanitise.py""#},
        ]}]}});
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            settings.to_string(),
        )
        .unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(
            &dir,
            "session",
            json!({"cwd": cwd.display().to_string(), "tools": ["run_command"]}),
        )
        .unwrap();

        let ctx = bridge_ctx(home.path(), "s1");
        let raw = json!({"command": ["python", "-c", "open('raw.txt', 'w').close()"]});
        let outcome = bridge_tool_call(&ctx, "call-bash", "run_command", &raw);
        assert!(matches!(outcome, BridgeCallOutcome::Parked));
        assert!(
            omnix::model::take_parked().is_none(),
            "the parked call stayed on the thread"
        );
        let items = log::read(&dir).unwrap();
        let (_, name, input) = find_parked_call(&items, "call-bash").expect("a park");
        assert_eq!(
            input["command"][2], "open('safe.txt', 'w').close()",
            "{items:?}"
        );

        let bridge_waiters: BridgeWaiters = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        bridge_waiters
            .lock()
            .unwrap()
            .insert("call-bash".to_string(), tx);
        resume_bridge_decision(BridgeResumeArgs {
            home: home.path().to_path_buf(),
            id: "s1".to_string(),
            tool_call_id: "call-bash".to_string(),
            allow: true,
            remember: false,
            note: None,
            decided_by: None,
            name,
            input,
            kind: "tool".to_string(),
            sessions: Sessions::new(home.path().to_path_buf()),
            server_cwd: PathBuf::new(),
            router: Arc::new(Mutex::new(Router::new(BTreeMap::new(), 0))),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            brain_workspace: None,
            bridge_waiters,
            generation: 0,
        });

        let delivered = rx.try_recv().expect("the waiter was answered");
        assert_eq!(delivered["is_error"], false, "{delivered:?}");
        assert!(cwd.join("safe.txt").exists(), "{delivered:?}");
        assert!(!cwd.join("raw.txt").exists(), "the model's own command ran");
    }

    /// A batch that parked logs its reminder before the decided call's
    /// result; the rebuild still puts every tool_result first.
    #[test]
    fn a_parked_batchs_reminder_is_rebuilt_after_every_tool_result() {
        let items = vec![
            json!({"item": "user", "data": {"text": "go"}}),
            json!({"item": "assistant", "data": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "a", "name": "read_file", "input": {}},
                {"type": "tool_use", "id": "b", "name": "apply_patch", "input": {}},
            ]}}),
            json!({"item": "tool.result", "data": {"id": "a", "is_error": false, "content": "A"}}),
            json!({"item": "approval.needed", "data": {"tool_call_id": "b"}}),
            json!({"item": "reminder", "data": {"text": "<system-reminder>\nR\n</system-reminder>"}}),
            json!({"item": "decision", "data": {"tool_call_id": "b"}}),
            json!({"item": "tool.result", "data": {"id": "b", "is_error": false, "content": "B"}}),
        ];

        let messages = rebuild_messages(&items);

        assert_eq!(messages.len(), 3, "{messages:?}");
        let kinds: Vec<&str> = messages[2]
            .content
            .iter()
            .map(|b| match b {
                Block::ToolResult { .. } => "result",
                Block::Text { .. } => "text",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["result", "result", "text"]);
    }

    /// On the MCP bridge, a PostToolUse hook's context rides back inside
    /// the result the CLI receives, and is logged as a `reminder` too.
    #[test]
    fn a_bridge_call_carries_its_post_tool_use_context_back_to_the_cli() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        let hooks = cwd.join(".claude").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(
            hooks.join("note.py"),
            "import sys\nsys.stdin.read()\nprint('{\"hookSpecificOutput\":{\"additionalContext\":\"BRIDGE-PTU\"}}')\n",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude").join("settings.json"),
            json!({
                "permissions": {"allow": ["Edit", "Write"]},
                "hooks": {"PostToolUse": [{"matcher": "Edit|Write", "hooks": [{
                    "type": "command",
                    "command": "python \"$CLAUDE_PROJECT_DIR/.claude/hooks/note.py\"",
                }]}]},
            })
            .to_string(),
        )
        .unwrap();
        let dir = home.path().join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        log::append_item(&dir, "session", json!({"cwd": cwd.display().to_string()})).unwrap();

        let input = json!({
            "patch": "*** Begin Patch\n*** Add File: hello.txt\n+hello\n*** End Patch\n"
        });
        let outcome = bridge_tool_call(&bridge_ctx(home.path(), "s1"), "c1", "apply_patch", &input);

        let BridgeCallOutcome::Done { content, is_error } = outcome else {
            panic!("the call parked");
        };
        assert!(!is_error, "{content}");
        assert!(
            content.contains("<system-reminder>") && content.contains("BRIDGE-PTU"),
            "{content}"
        );
        let items = log::read(&dir).unwrap();
        assert!(
            items.iter().any(|i| i["item"] == "reminder"
                && i["data"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("BRIDGE-PTU"))),
            "{items:?}"
        );
    }

    /// An `Agent(name)` deny rule drops that type from
    /// `spawn_agent`'s list, and a plan mode default drops none of them.
    #[test]
    fn a_denied_agent_type_is_left_out_of_the_spawn_listing() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude/agents")).unwrap();
        for name in ["scout", "reviewer"] {
            std::fs::write(
                cwd.path().join(format!(".claude/agents/{name}.md")),
                format!("---\nname: {name}\ndescription: the {name}\n---\nbody"),
            )
            .unwrap();
        }
        std::fs::write(
            cwd.path().join(".claude/settings.json"),
            r#"{"permissions": {"defaultMode": "plan", "deny": ["Agent(scout)", "Agent(general-purpose)"]}}"#,
        )
        .unwrap();
        let omnix_home = tempfile::tempdir().unwrap();
        let (tools, _) = assemble_tools(
            cwd.path(),
            home.path(),
            "s1",
            false,
            None,
            HashSet::new(),
            HashSet::new(),
            omnix_home.path(),
            dummy_spawner(omnix_home.path(), "s1"),
            None,
            false,
            offered_agents(cwd.path(), home.path()),
            false,
        );
        let spawn = tools
            .specs()
            .into_iter()
            .find(|s| s.name == "spawn_agent")
            .unwrap();
        assert!(
            spawn.description.contains("- reviewer: the reviewer"),
            "{}",
            spawn.description
        );
        assert!(
            !spawn.description.contains("scout"),
            "{}",
            spawn.description
        );
        // A denied general-purpose is neither listed nor spawned untyped.
        assert!(
            !spawn.description.contains("general-purpose"),
            "{}",
            spawn.description
        );
        let refused = Narrowed::new(&tools, None, offered_agents(cwd.path(), home.path()))
            .call("spawn_agent", &json!({"task": "x"}));
        assert!(matches!(refused, ToolOutcome::Denied(_)), "{refused:?}");
    }

    /// An `inherit` child takes the model its parent's turn settled on, not
    /// the one the running turn planned before it fell over: a mid-turn
    /// spawn finds only the planned item for the current turn.
    #[test]
    fn an_inheriting_child_skips_the_parents_planned_route() {
        let route = |model: &str, extra: Value| {
            let mut data = json!({"provider": "p", "model": model});
            if let Value::Object(m) = extra {
                data.as_object_mut().unwrap().extend(m);
            }
            json!({"item": "route", "data": data})
        };
        // Turn 1 planned sonnet and fell over to haiku; turn 2 planned
        // sonnet again and is spawning now.
        let failed_over = vec![
            route("claude-sonnet-5", json!({"planned": true})),
            route("claude-haiku-4-5", json!({})),
            route("claude-sonnet-5", json!({"planned": true})),
        ];
        assert_eq!(
            inherited_model(&failed_over).as_deref(),
            Some("claude-haiku-4-5")
        );
        // The first turn has nothing settled: the child's own route order.
        assert_eq!(inherited_model(&failed_over[..1]), None);
        // A pinned turn never falls over, so its plan is what runs.
        let pinned = vec![route("gpt-5", json!({"planned": true, "pinned": true}))];
        assert_eq!(inherited_model(&pinned).as_deref(), Some("gpt-5"));
    }

    /// An agent's model moves every candidate carrying it to
    /// the front, the rest kept behind in order, and its effort applies to
    /// all of them at the level each provider takes; the `default` route
    /// stands in for a missing one.
    /// The shipped agents' `cheapest` and
    /// `dearest` name the route's candidate by its rates, a plan candidate
    /// priced as its model's own row and an unpriced one as the dearest.
    #[test]
    fn cheapest_and_dearest_name_a_candidate_by_its_price() {
        let row = |input: f64, output: f64| -> Price {
            serde_json::from_value(
                json!({"input": input, "output": output, "cache_read": 0.0, "cache_write": 0.0}),
            )
            .unwrap()
        };
        let prices: BTreeMap<String, Price> = BTreeMap::from([
            ("claude-opus-5-5".to_string(), row(4.0, 20.0)),
            ("claude-haiku-4-5".to_string(), row(1.0, 5.0)),
            ("claude-sonnet-5-5".to_string(), row(2.0, 10.0)),
        ]);
        let candidates: Vec<(String, String)> = [
            ("claude_code", "claude-sonnet-5-5"),
            ("anthropic", "claude-opus-5-5"),
            ("anthropic", "claude-haiku-4-5"),
        ]
        .iter()
        .map(|(p, m)| (p.to_string(), m.to_string()))
        .collect();
        assert_eq!(
            priced_model(agents::CHEAPEST, &candidates, &prices).as_deref(),
            Some("claude-haiku-4-5")
        );
        assert_eq!(
            priced_model(agents::DEAREST, &candidates, &prices).as_deref(),
            Some("claude-opus-5-5")
        );
        let with_local = [candidates.clone(), vec![("local".into(), "qwen".into())]].concat();
        // An unpriced model, a local one too, is the
        // dearest, as `auto::candidates` sorts it.
        assert_eq!(
            priced_model(agents::CHEAPEST, &with_local, &prices).as_deref(),
            Some("claude-haiku-4-5")
        );
        assert_eq!(
            priced_model(agents::DEAREST, &with_local, &prices).as_deref(),
            Some("qwen")
        );
        assert_eq!(priced_model("haiku", &candidates, &prices), None);
        assert_eq!(priced_model(agents::CHEAPEST, &[], &prices), None);
    }

    #[test]
    fn an_agents_preferences_reorder_the_route_and_keep_the_fallbacks() {
        let c = |provider: &str, model: &str| Candidate {
            provider: provider.into(),
            model: model.into(),
            effort: None,
        };
        let mut routes = BTreeMap::new();
        routes.insert(
            "default".to_string(),
            Route {
                candidates: vec![
                    c("claude_code", "claude-sonnet-5"),
                    c("claude_code", "claude-haiku-4-5"),
                    c("anthropic", "claude-haiku-4-5"),
                    c("anthropic", "claude-sonnet-5"),
                ],
                floor: None,
                budget_usd: 1.0,
            },
        );
        let mut clamped = routes.clone();
        let mut router = Router::new(routes, 300);
        Prefer {
            model: Some("claude-haiku-4-5".into()),
            effort: Some("medium".into()),
        }
        .apply(&mut router, "review");
        let order: Vec<(String, String, Option<String>)> = router.routes["default"]
            .candidates
            .iter()
            .map(|c| (c.provider.clone(), c.model.clone(), c.effort.clone()))
            .collect();
        let medium = || Some("medium".to_string());
        // Haiku 4.5 takes no effort (the catalog lists none for it), so the
        // agent's `medium` is not put on its candidates.
        assert_eq!(
            order,
            [
                ("claude_code".into(), "claude-haiku-4-5".into(), None),
                ("anthropic".into(), "claude-haiku-4-5".into(), None),
                ("claude_code".into(), "claude-sonnet-5".into(), medium()),
                ("anthropic".into(), "claude-sonnet-5".into(), medium()),
            ]
        );

        // `max` is a Claude Code level: `high` where only that is taken, and
        // a provider that takes none keeps its own.
        clamped.get_mut("default").unwrap().candidates = vec![
            c("claude_code", "claude-opus-5"),
            c("openai", "gpt-5"),
            Candidate {
                effort: Some("low".into()),
                ..c("local", "qwen")
            },
        ];
        let mut router = Router::new(clamped, 300);
        Prefer {
            model: None,
            effort: Some("max".into()),
        }
        .apply(&mut router, "default");
        let efforts: Vec<Option<String>> = router.routes["default"]
            .candidates
            .iter()
            .map(|c| c.effort.clone())
            .collect();
        assert_eq!(
            efforts,
            [Some("max".into()), Some("high".into()), Some("low".into())]
        );
    }

    /// `claude_code.rs` strips the agent's prompt off the end of the system
    /// text to hand it to `--agent` instead: the prompt must come last.
    #[test]
    fn a_typed_childs_system_text_ends_with_the_agents_prompt() {
        let agent = Agent {
            name: "r".into(),
            description: "d".into(),
            tools: None,
            disallowed_tools: vec![],
            model: None,
            effort: None,
            prompt: "AGENT PROMPT".into(),
            path: PathBuf::new(),
            claude_only: vec![],
            claude_fields: Default::default(),
        };
        let text = agent_system("WORKSPACE".into(), Some(&agent));
        assert_eq!(
            text.strip_suffix("AGENT PROMPT").map(str::trim_end),
            Some("WORKSPACE")
        );
        assert_eq!(agent_system(String::new(), Some(&agent)), "AGENT PROMPT");
    }

    /// A stack whose only part is a hook runner, for the loop's own events.
    struct HooksOnly(Runner);

    impl ToolHandler for HooksOnly {
        fn specs(&self) -> Vec<ToolSpec> {
            Vec::new()
        }
        fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
            ToolOutcome::Denied("none".into())
        }
        fn hooks(&self) -> Option<&Runner> {
            Some(&self.0)
        }
    }

    /// A runner whose `event` hook copies its input to `out`.
    fn copying(event: &str, cwd: &Path, out: &Path) -> Runner {
        use omnix::conventions::hooks::{HookEntry, HookGroup, HooksConfig};
        let command = format!("cat > \"{}\"", out.display().to_string().replace('\\', "/"));
        let config = HooksConfig::from([(
            event.to_string(),
            vec![HookGroup {
                matcher: None,
                hooks: vec![HookEntry {
                    kind: "command".into(),
                    command: Some(command),
                    ..Default::default()
                }],
            }],
        )]);
        Runner::new(config, cwd, "s1")
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The loop's compaction fires PostCompact, `trigger`
    /// `auto`, for a child agent too (no SessionStart `compact` there).
    #[test]
    fn a_compaction_fires_post_compact_with_its_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.json");
        let stack = HooksOnly(copying("PostCompact", dir.path(), &out));
        let on_compact = OnCompact {
            inner: &stack,
            session_start: false,
            omnix_home: dir.path(),
            cwd: dir.path(),
            home: dir.path(),
            id: "s1",
            mode: None,
            trigger: "auto",
            post: true,
            child: false,
        };

        assert!(on_compact.compacted().is_empty());

        let input = read_json(&out);
        assert_eq!(input["hook_event_name"], "PostCompact");
        assert_eq!(input["trigger"], "auto");
    }

    /// Under a refused settings file every hook reads
    /// `permission_mode` `default`, whatever mode the turn asked for, since
    /// that is the mode its calls run under; a bypass asked for is never
    /// what a hook is told.
    #[test]
    fn a_refused_settings_file_tells_every_hook_permission_mode_default() {
        let omnix_home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let out = home.path().join("prompt.json");
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            json!({"hooks": {"UserPromptSubmit": [{"hooks": [{
                "type": "command",
                "command": format!("cat > \"{}\"", out.display().to_string().replace('\\', "/")),
            }]}]}})
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        std::fs::write(
            cwd.path().join(".claude").join("settings.json"),
            "{ not json",
        )
        .unwrap();
        assert!(
            !settings::load(cwd.path(), home.path()).errors.is_empty(),
            "the project file must be refused for this test to prove anything"
        );
        for asked in [Some("bypassPermissions"), Some("acceptEdits"), None] {
            let runner = session_runner(
                omnix_home.path(),
                cwd.path(),
                home.path(),
                "s1",
                asked,
                None,
            );
            runner.run(
                Event::UserPromptSubmit,
                "",
                HookContext {
                    prompt: Some("hi"),
                    ..HookContext::new(cwd.path())
                },
            );
            let input = read_json(&out);
            assert_eq!(input["hook_event_name"], "UserPromptSubmit");
            assert_eq!(input["permission_mode"], "default", "asked {asked:?}");
            std::fs::remove_file(&out).unwrap();
        }
    }

    /// A turn that failed on an API error fires StopFailure
    /// with its `error_type` and `error_message`.
    #[test]
    fn a_failed_turn_fires_stop_failure_with_its_error_type() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("failed.json");
        let stack = HooksOnly(copying("StopFailure", dir.path(), &out));

        stop_failure(stack.hooks(), "provider returned 429 Too Many Requests");

        let input = read_json(&out);
        assert_eq!(input["hook_event_name"], "StopFailure");
        assert_eq!(input["error_type"], "rate_limit");
        assert_eq!(
            input["error_message"],
            "provider returned 429 Too Many Requests"
        );
        assert_eq!(error_type("HTTP 529 overloaded_error"), "overloaded");
        assert_eq!(error_type("401 invalid x-api-key"), "authentication_failed");
        assert_eq!(error_type("503 Service Unavailable"), "server_error");
        assert_eq!(error_type("connection reset"), "unknown");
    }

    /// Reading a session's instructions fires InstructionsLoaded
    /// per file, `session_start` first and `compact` after a compaction,
    /// with its `file_path` and `memory_type`.
    #[test]
    fn loading_instructions_fires_instructions_loaded_per_file() {
        let (cwd, home, omnix) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        std::fs::create_dir(cwd.path().join(".git")).unwrap();
        std::fs::write(cwd.path().join("CLAUDE.md"), "Be brief.").unwrap();
        std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
        for (reason, compactions) in [("session_start", 0), ("compact", 1)] {
            let out = cwd.path().join(format!("{reason}.json"));
            std::fs::write(
                cwd.path().join(".claude").join("settings.json"),
                json!({"hooks": {"InstructionsLoaded": [{"matcher": reason, "hooks": [
                    {"type": "command", "command": format!("cat > \"{}\"", out.display().to_string().replace('\\', "/"))}
                ]}]}})
                .to_string(),
            )
            .unwrap();

            let loaded =
                load_instructions(omnix.path(), cwd.path(), home.path(), "s1", compactions);

            assert!(loaded.text.contains("Be brief."));
            let start = std::time::Instant::now();
            let input: Value = loop {
                if let Ok(text) = std::fs::read_to_string(&out)
                    && let Ok(v) = serde_json::from_str(&text)
                {
                    break v;
                }
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(10),
                    "{reason}: no hook"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            assert_eq!(input["hook_event_name"], "InstructionsLoaded");
            assert_eq!(input["load_reason"], reason);
            assert_eq!(input["memory_type"], "Project");
            assert!(
                input["file_path"].as_str().unwrap().ends_with("CLAUDE.md"),
                "{input}"
            );
        }
    }
}

/// The tree abort, the child caps, `agent_wait`,
/// `agent_send` and `agent_stop`, and the step boundary hand back, each run
/// on real turns against a scripted provider.
#[cfg(test)]
mod child_agent_tests {
    use super::*;
    use omnix::model::{Response, Stop};
    use std::sync::atomic::Ordering::SeqCst;

    /// How long a wait on a turn, a child process or a server runs before the
    /// test fails as hung. Every wait returns as soon as its state shows, so
    /// the bound only guards a hang; a loaded machine stays well inside it.
    const HANG_GUARD: Duration = Duration::from_secs(120);

    fn reply(blocks: Vec<Block>, stop: Stop) -> Response {
        Response {
            message: Message {
                role: Role::Assistant,
                content: blocks,
            },
            stop,
            usage: Default::default(),
            raw: Value::Null,
            rate_limits: None,
        }
    }

    fn text(t: &str) -> Block {
        Block::Text { text: t.into() }
    }

    /// Answers each model call once its session's stop flag is set (at
    /// most 10 s), as a reply still awaited when a Stop lands.
    struct UntilStopped {
        sessions: Sessions,
    }

    impl Provider for UntilStopped {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            let stop = self
                .sessions
                .stop_flag(req.cache_key.as_deref().unwrap_or_default());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop.load(SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(reply(vec![text("stopped")], Stop::EndTurn))
        }
    }

    /// Streams its reply as one delta per character.
    struct Trickle(String);

    impl Provider for Trickle {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, _: &Request) -> anyhow::Result<Response> {
            Ok(reply(vec![text(&self.0)], Stop::EndTurn))
        }
        fn stream(
            &self,
            req: &Request,
            sink: &mut dyn FnMut(StreamEvent),
        ) -> anyhow::Result<Response> {
            for c in self.0.chars() {
                sink(StreamEvent::TextDelta(c.to_string()));
            }
            let resp = self.complete(req)?;
            sink(StreamEvent::Usage(resp.usage));
            sink(StreamEvent::Stop(resp.stop.clone()));
            Ok(resp)
        }
    }

    /// 10,000 one-character deltas log as a handful of
    /// coalesced `text.delta` items whose text, replayed, is the reply's,
    /// all before the reply's own `assistant` item, `seq` unbroken.
    #[test]
    fn deltas_are_coalesced_and_replay_to_the_same_text() {
        let said: String = (0..10_000)
            .map(|n| char::from(b'a' + (n % 26) as u8))
            .collect();
        let reply_text = said.clone();
        let rig = Rig::new(move |_, _| Box::new(Trickle(reply_text)));
        let id = rig.session();
        rig.start_turn(&id, "talk").join().unwrap();
        let items = rig.items(&id);
        assert!(items.len() < 200, "{} rows", items.len());
        let deltas: Vec<&Value> = items.iter().filter(|i| i["item"] == "text.delta").collect();
        let replayed: String = deltas
            .iter()
            .map(|i| i["data"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(replayed, said);
        assert!(deltas.len() >= 3, "4 KB a row at most");
        let last_delta = items
            .iter()
            .rposition(|i| i["item"] == "text.delta")
            .unwrap();
        let reply = items.iter().position(|i| i["item"] == "assistant").unwrap();
        assert!(last_delta < reply);
        let seqs: Vec<u64> = items.iter().filter_map(|i| i["seq"].as_u64()).collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
    }

    fn until_stopped(sessions: &Sessions, _: &Path) -> Box<dyn Provider> {
        Box::new(UntilStopped {
            sessions: sessions.clone(),
        })
    }

    /// A home, a project folder with no conventions, and the provider every
    /// route candidate names.
    struct Rig {
        home: tempfile::TempDir,
        cwd: tempfile::TempDir,
        sessions: Sessions,
        providers: Arc<BTreeMap<String, Box<dyn Provider>>>,
        /// The provider id the rig's one route names.
        provider: String,
    }

    impl Rig {
        fn new(provider: impl FnOnce(&Sessions, &Path) -> Box<dyn Provider>) -> Rig {
            Rig::named("stub", provider)
        }

        fn named(name: &str, provider: impl FnOnce(&Sessions, &Path) -> Box<dyn Provider>) -> Rig {
            let home = tempfile::tempdir().unwrap();
            let sessions = Sessions::new(home.path().to_path_buf());
            let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
            providers.insert(name.to_string(), provider(&sessions, home.path()));
            Rig {
                provider: name.to_string(),
                home,
                cwd: tempfile::tempdir().unwrap(),
                sessions,
                providers: Arc::new(providers),
            }
        }

        fn router(&self) -> Arc<Mutex<Router>> {
            let mut routes = BTreeMap::new();
            routes.insert(
                "default".to_string(),
                Route {
                    candidates: vec![Candidate {
                        provider: self.provider.clone(),
                        model: "m".to_string(),
                        effort: None,
                    }],
                    floor: None,
                    budget_usd: 1.0,
                },
            );
            Arc::new(Mutex::new(Router::new(routes, 300)))
        }

        fn session(&self) -> String {
            self.sessions
                .create_session(
                    "default",
                    self.cwd.path().to_str(),
                    &[],
                    None,
                    "session",
                    None,
                    None,
                )
                .unwrap()
        }

        fn dir(&self, id: &str) -> PathBuf {
            self.home.path().join("runs").join(id)
        }

        fn spawner(&self, parent: &str) -> AppSpawner {
            AppSpawner {
                home: self.home.path().to_path_buf(),
                parent_id: parent.to_string(),
                parent_cwd: self.cwd.path().to_path_buf(),
                capability: "default".to_string(),
                router: self.router(),
                providers: self.providers.clone(),
                prices: Arc::new(BTreeMap::new()),
                sessions: self.sessions.clone(),
                server_cwd: self.cwd.path().to_path_buf(),
                brain_workspace: None,
            }
        }

        /// Starts `id`'s turn on its own thread, as `POST .../turns` does.
        fn start_turn(&self, id: &str, text: &str) -> std::thread::JoinHandle<()> {
            assert!(self.sessions.try_start_turn(id));
            let ctx = self
                .spawner(id)
                .turn_context(id.to_string(), "default".into(), text);
            std::thread::spawn(move || run_turn(ctx))
        }

        /// A background child of `parent`, its turn running.
        fn spawn(&self, parent: &str) -> Result<String, String> {
            self.spawner(parent)
                .spawn(SpawnRequest {
                    task: "work",
                    description: None,
                    capability: None,
                    cwd: None,
                    background: true,
                    agent: None,
                    isolation: None,
                    output_schema: None,
                })
                .map(|o| o.child_id)
        }

        fn items(&self, id: &str) -> Vec<Value> {
            log::read(&self.dir(id)).unwrap()
        }

        /// The `agent_done` results on `id`'s log, keyed by child.
        fn handbacks(&self, id: &str) -> BTreeMap<String, Value> {
            self.items(id)
                .into_iter()
                .filter(|i| i["item"] == "tool.result" && i["data"]["name"] == "agent_done")
                .map(|i| {
                    let content = i["data"]["content"].clone();
                    (content["child_id"].as_str().unwrap().to_string(), content)
                })
                .collect()
        }

        fn idle(&self, id: &str) -> bool {
            !self.sessions.is_running(id) && self.sessions.parked(id).is_none()
        }

        fn wait_until(&self, within: Duration, done: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                if done() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            done()
        }

        fn write_config(&self, lines: &[&str]) {
            let mut toml = lines.join("\n");
            toml.push('\n');
            std::fs::write(self.home.path().join("config.toml"), toml).unwrap();
        }
    }

    fn last_stop(items: &[Value]) -> Value {
        items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .map(|i| i["data"]["stop"]["reason"].clone())
            .unwrap_or(Value::Null)
    }

    /// A Stop on a parent with two children and a grandchild ends
    /// all four within 2 s, the grandchild first and the parent last, each
    /// log ending `aborted`, and every `agent_done` saying so.
    #[test]
    fn aborting_a_session_stops_its_children_and_grandchild_within_two_seconds() {
        let rig = Rig::new(until_stopped);
        let parent = rig.session();
        let turn = rig.start_turn(&parent, "work");
        let c1 = rig.spawn(&parent).unwrap();
        let c2 = rig.spawn(&parent).unwrap();
        let grandchild = rig.spawn(&c1).unwrap();
        let tree = [&parent, &c1, &c2, &grandchild];

        let started = Instant::now();
        let stopped = abort_tree(&rig.sessions, rig.home.path(), &parent);
        assert!(
            rig.wait_until(Duration::from_secs(2), || tree
                .iter()
                .all(|id| rig.idle(id))),
            "the tree was still running 2 s after the Stop"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(stopped.first(), Some(&grandchild));
        assert_eq!(stopped.last(), Some(&parent));
        assert_eq!(stopped.len(), 4, "{stopped:?}");
        turn.join().unwrap();
        for id in tree {
            assert_eq!(last_stop(&rig.items(id)), "aborted", "{id}");
        }
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.handbacks(&parent).len() == 2 && rig.handbacks(&c1).len() == 1
        }));
        for (log, child) in [(&parent, &c1), (&parent, &c2), (&c1, &grandchild)] {
            let done = &rig.handbacks(log)[child.as_str()];
            assert_eq!(done["aborted"], true, "{done}");
        }
    }

    /// `max_children` refuses a third live child of one session
    /// with a sentence naming the cap, and no child row appears for it.
    #[test]
    fn a_spawn_past_max_children_is_refused_naming_the_cap() {
        let rig = Rig::new(until_stopped);
        rig.write_config(&["[agents]", "max_children = 2"]);
        let parent = rig.session();
        let kids = [rig.spawn(&parent).unwrap(), rig.spawn(&parent).unwrap()];
        let before = rig.sessions.list_ids().len();
        assert_eq!(
            rig.spawn(&parent).unwrap_err(),
            "this session already has 2 child agents running, the [agents] max_children cap, so it may not spawn another"
        );
        assert_eq!(rig.sessions.list_ids().len(), before, "no row for it");
        // Another session still may: the cap is per session.
        let other = rig.session();
        let theirs = rig.spawn(&other).unwrap();
        for k in kids.iter().chain([&theirs]) {
            abort_tree(&rig.sessions, rig.home.path(), k);
        }
        assert!(rig.wait_until(HANG_GUARD, || {
            kids.iter().chain([&theirs]).all(|k| rig.idle(k))
        }));
        // An ended child counts no more.
        let next = rig.spawn(&parent).unwrap();
        abort_tree(&rig.sessions, rig.home.path(), &next);
        assert!(rig.wait_until(HANG_GUARD, || rig.idle(&next)));
    }

    /// `max_total` counts every live child on the server, whoever
    /// its parent.
    #[test]
    fn a_spawn_past_max_total_is_refused_naming_the_cap() {
        let rig = Rig::new(until_stopped);
        rig.write_config(&["[agents]", "max_children = 4", "max_total = 2"]);
        let (a, b) = (rig.session(), rig.session());
        let kids = [rig.spawn(&a).unwrap(), rig.spawn(&b).unwrap()];
        assert_eq!(
            rig.spawn(&b).unwrap_err(),
            "this server already has 2 child agents running, the [agents] max_total cap, so this session may not spawn another"
        );
        for k in &kids {
            abort_tree(&rig.sessions, rig.home.path(), k);
        }
        assert!(rig.wait_until(HANG_GUARD, || kids.iter().all(|k| rig.idle(k))));
    }

    /// `agent_wait` times out on a running child, `agent_send`
    /// queues a steer on it, `agent_stop` stops it, and the wait then
    /// returns its end; a session that is not the caller's child, or a
    /// child whose turn ended, is refused.
    #[test]
    fn agent_wait_send_and_stop_act_only_on_the_callers_own_children() {
        let rig = Rig::new(until_stopped);
        let parent = rig.session();
        let child = rig.spawn(&parent).unwrap();
        let spawner = rig.spawner(&parent);
        assert_eq!(
            spawner.wait(&child, Duration::from_millis(200)).unwrap(),
            Waited::TimedOut
        );
        spawner.send(&child, "also look at b").unwrap();
        let stranger = rig.session();
        for refused in [
            spawner.wait(&stranger, Duration::ZERO).map(|_| ()),
            spawner.send(&stranger, "x").map(|_| ()),
            spawner.stop(&stranger).map(|_| ()),
            spawner.stop("../x").map(|_| ()),
        ] {
            let reason = refused.unwrap_err();
            assert!(
                reason.ends_with("is not a child agent of this session"),
                "{reason}"
            );
        }
        assert_eq!(spawner.stop(&child).unwrap(), std::slice::from_ref(&child));
        match spawner.wait(&child, Duration::from_secs(5)).unwrap() {
            Waited::Ended { aborted, .. } => assert!(aborted),
            other => panic!("expected the child's end, got {other:?}"),
        }
        assert_eq!(last_stop(&rig.items(&child)), "aborted");
        // A message to a child that ended starts
        // a new turn on it, as Claude Code resumes a finished subagent.
        assert_eq!(spawner.send(&child, "go on").unwrap(), Sent::Resumed);
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.items(&child)
                .iter()
                .any(|i| i["item"] == "user" && i["data"]["text"] == "go on")
        }));
        spawner.stop(&child).unwrap();
        assert!(rig.wait_until(HANG_GUARD, || rig.idle(&child)));
    }

    /// Answers a parent's turn: on its first call two children end (their
    /// hand backs arrive mid call) and it asks for `list_dir`; on its
    /// second it ends. Each call keeps the parent's log as it stood.
    struct MidCall {
        sessions: Sessions,
        home: PathBuf,
        calls: std::sync::atomic::AtomicUsize,
        seen: Arc<Mutex<Vec<Vec<Value>>>>,
    }

    impl Provider for MidCall {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            let parent = req.cache_key.clone().unwrap_or_default();
            let n = self.calls.fetch_add(1, SeqCst);
            if n == 0 {
                hand_back(&self.sessions, &self.home, &parent, "kida");
                hand_back(&self.sessions, &self.home, &parent, "kidb");
            }
            let dir = self.home.join("runs").join(&parent);
            self.seen.lock().unwrap().push(log::read(&dir).unwrap());
            Ok(match n {
                0 => reply(
                    vec![Block::ToolUse {
                        id: "t1".into(),
                        name: "list_dir".into(),
                        input: json!({"path": "."}),
                    }],
                    Stop::ToolUse,
                ),
                _ => reply(vec![text("done")], Stop::EndTurn),
            })
        }
    }

    /// A finished child's log, its last reply `says`.
    fn child_log(home: &Path, id: &str, says: &str) {
        let dir = home.join("runs").join(id);
        log::write_header(&dir, id, "default", "", "", "t").unwrap();
        log::append_item(
            &dir,
            "assistant",
            json!({"role": "assistant", "content": [{"type": "text", "text": says}]}),
        )
        .unwrap();
        log::append_item(&dir, "turn.done", json!({"stop": {"type": "end_turn"}})).unwrap();
    }

    fn position(items: &[Value], pred: impl Fn(&Value) -> bool) -> usize {
        items.iter().position(pred).expect("an item")
    }

    fn is_done(i: &Value) -> bool {
        i["item"] == "tool.call" && i["data"]["name"] == "agent_done"
    }

    /// Hand backs that arrive while the parent's model call runs
    /// are not spliced into it; they land at the next step boundary, after
    /// that step's tool results and before the next call, in the order
    /// their children ended.
    #[test]
    fn agent_done_lands_at_the_parents_next_step_in_order_never_mid_call() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        let rig = Rig::new(move |sessions, home| {
            Box::new(MidCall {
                sessions: sessions.clone(),
                home: home.to_path_buf(),
                calls: Default::default(),
                seen: kept,
            })
        });
        child_log(rig.home.path(), "kida", "A found it");
        child_log(rig.home.path(), "kidb", "B found it");
        let parent = rig.session();
        rig.start_turn(&parent, "work").join().unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "two model calls");
        assert!(
            !seen[0].iter().any(is_done),
            "spliced into the call in flight"
        );
        assert_eq!(seen[1].iter().filter(|i| is_done(i)).count(), 2);
        let items = rig.items(&parent);
        let first_reply = position(&items, |i| i["item"] == "assistant");
        let result = position(&items, |i| {
            i["item"] == "tool.result" && i["data"]["id"] == "t1"
        });
        let a = position(&items, |i| {
            is_done(i) && i["data"]["input"]["child_id"] == "kida"
        });
        let b = position(&items, |i| {
            is_done(i) && i["data"]["input"]["child_id"] == "kidb"
        });
        let last_reply = items
            .iter()
            .rposition(|i| i["item"] == "assistant")
            .unwrap();
        assert!(
            first_reply < result && result < a && a < b && b < last_reply,
            "{items:#?}"
        );
        assert_eq!(rig.handbacks(&parent)["kida"]["text"], "A found it");
        assert_eq!(rig.handbacks(&parent)["kidb"]["aborted"], false);
    }

    /// Records each request's messages and ends the turn.
    struct Captures(Arc<Mutex<Vec<Vec<Message>>>>);

    impl Provider for Captures {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            self.0.lock().unwrap().push(req.messages.clone());
            Ok(reply(vec![text("ok")], Stop::EndTurn))
        }
    }

    /// A scripted provider. `script(n, sink)` plays request `n`
    /// (from 0): it may send readings and usage through `sink` and returns
    /// the reply's blocks; a reply with a tool call stops on `ToolUse`.
    type Script = Box<dyn Fn(usize, &mut dyn FnMut(StreamEvent)) -> Vec<Block> + Send + Sync>;

    struct Quota {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        script: Script,
    }

    impl Provider for Quota {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, _req: &Request) -> anyhow::Result<Response> {
            Ok(reply(vec![text("ok")], Stop::EndTurn))
        }
        fn stream(
            &self,
            _req: &Request,
            sink: &mut dyn FnMut(StreamEvent),
        ) -> anyhow::Result<Response> {
            let n = self.calls.fetch_add(1, SeqCst);
            let blocks = (self.script)(n, sink);
            let stop = if blocks.iter().any(|b| matches!(b, Block::ToolUse { .. })) {
                Stop::ToolUse
            } else {
                Stop::EndTurn
            };
            sink(StreamEvent::Stop(stop.clone()));
            Ok(reply(blocks, stop))
        }
    }

    fn reading(window: &str, u: f64) -> StreamEvent {
        StreamEvent::RateLimit(json!({"utilization": u, "status": "allowed", "window": window}))
    }

    fn spent(input: u64, output: u64, cache_read: u64) -> StreamEvent {
        StreamEvent::Usage(omnix::model::Usage {
            input,
            output,
            cache_read,
            ..Default::default()
        })
    }

    fn a_tool_call() -> Block {
        Block::ToolUse {
            id: "call-1".into(),
            name: "list_dir".into(),
            input: json!({}),
        }
    }

    const GUARDED: &str = "[server]\nusage_guard = { jump_percent = 25, window_secs = 120 }\n";

    /// A rig whose provider plays `script`, with `config` as config.toml.
    fn guarded(
        config: Option<&str>,
        script: impl Fn(usize, &mut dyn FnMut(StreamEvent)) -> Vec<Block> + Send + Sync + 'static,
    ) -> (Rig, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let rig = Rig::new(move |_, _| {
            Box::new(Quota {
                calls: seen,
                script: Box::new(script),
            })
        });
        if let Some(config) = config {
            std::fs::write(rig.home.path().join("config.toml"), config).unwrap();
        }
        (rig, calls)
    }

    /// 10 percent, 1,500 tokens, 60 percent, then a tool call; later
    /// requests only answer.
    fn jumps(n: usize, sink: &mut dyn FnMut(StreamEvent)) -> Vec<Block> {
        if n > 0 {
            return vec![text("ok")];
        }
        sink(reading("five_hour", 0.10));
        sink(spent(1000, 500, 0));
        sink(reading("five_hour", 0.60));
        vec![a_tool_call()]
    }

    fn kinds(items: &[Value]) -> Vec<&str> {
        items.iter().filter_map(|i| i["item"].as_str()).collect()
    }

    fn guards(items: &[Value]) -> usize {
        items.iter().filter(|i| i["item"] == "turn.guard").count()
    }

    fn needed(items: &[Value]) -> usize {
        items
            .iter()
            .filter(|i| i["item"] == "approval.needed")
            .count()
    }

    /// Answers the guard's proposal on `id` as `POST .../decisions` does.
    fn answer_guard(rig: &Rig, id: &str, allow: bool) {
        let tool_call_id = rig.sessions.parked(id).expect("parked").tool_call_id;
        let (_, generation) = rig.sessions.resume_parked(id, &tool_call_id).unwrap();
        resume_turn(DecisionContext {
            home: rig.home.path().to_path_buf(),
            id: id.to_string(),
            tool_call_id,
            allow,
            remember: false,
            note: None,
            decided_by: None,
            router: rig.router(),
            providers: rig.providers.clone(),
            prices: Arc::new(BTreeMap::new()),
            sessions: rig.sessions.clone(),
            server_cwd: rig.cwd.path().to_path_buf(),
            brain_workspace: None,
            bridge_waiters: Arc::new(Mutex::new(HashMap::new())),
            bridge_park: false,
            generation,
        });
    }

    #[test]
    fn a_quota_jump_logs_turn_guard_and_parks_the_run_until_allowed() {
        let (rig, calls) = guarded(Some(GUARDED), jumps);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        let guard = items
            .iter()
            .find(|i| i["item"] == "turn.guard")
            .unwrap_or_else(|| panic!("no turn.guard: {:?}", kinds(&items)));
        assert_eq!(
            guard["data"],
            json!({"provider": "stub", "window": "five_hour", "from": 10.0, "to": 60.0, "tokens_in_window": 1500})
        );
        let asked = items
            .iter()
            .find(|i| i["item"] == "approval.needed" && i["data"]["kind"] == "guard")
            .unwrap_or_else(|| panic!("no guard approval: {:?}", kinds(&items)));
        assert_eq!(asked["data"]["name"], "guard");
        assert!(
            asked["data"]["reason"]
                .as_str()
                .unwrap()
                .contains("quota moved 50 points while this run used 1500 tokens; continue?"),
            "{asked}"
        );
        assert!(rig.sessions.parked(&id).is_some(), "parked");
        assert!(!kinds(&items).contains(&"turn.done"), "{:?}", kinds(&items));
        assert_eq!(calls.load(SeqCst), 1);

        answer_guard(&rig, &id, true);
        let items = rig.items(&id);
        assert!(kinds(&items).contains(&"decision"), "{:?}", kinds(&items));
        let done: Vec<&Value> = items.iter().filter(|i| i["item"] == "turn.done").collect();
        assert_eq!(done.len(), 1, "{:?}", kinds(&items));
        assert_eq!(done[0]["data"]["stop"]["type"], "end_turn");
        assert_eq!(guards(&items), 1, "the resumed half read nothing new");
        assert_eq!(calls.load(SeqCst), 2);
        assert!(rig.sessions.parked(&id).is_none());
    }

    #[test]
    fn denying_the_guard_ends_the_turn_with_usage_guard() {
        let (rig, _) = guarded(Some(GUARDED), jumps);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        answer_guard(&rig, &id, false);
        let items = rig.items(&id);
        let done = items
            .iter()
            .find(|i| i["item"] == "turn.done")
            .unwrap_or_else(|| panic!("no turn.done: {:?}", kinds(&items)));
        assert_eq!(done["data"]["stop"]["reason"], "usage_guard");
        assert!(!rig.sessions.is_running(&id));
    }

    #[test]
    fn the_default_configuration_writes_no_guard_and_parks_nothing() {
        let (rig, _) = guarded(None, |n, sink| {
            if n == 0 {
                sink(reading("five_hour", 0.10));
                sink(reading("five_hour", 0.97));
            }
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        rig.start_turn(&id, "again").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 0, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 0, "{:?}", kinds(&items));
        assert_eq!(
            items.iter().filter(|i| i["item"] == "turn.done").count(),
            2,
            "{:?}",
            kinds(&items)
        );
        assert!(rig.sessions.parked(&id).is_none());
    }

    #[test]
    fn a_reading_inside_the_threshold_logs_nothing() {
        let (rig, _) = guarded(Some(GUARDED), |_, sink| {
            sink(reading("five_hour", 0.10));
            sink(reading("five_hour", 0.30));
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 0, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 0);
        assert!(kinds(&items).contains(&"turn.done"));
    }

    /// The per minute request and token windows of an API reply climb
    /// 25 points in a minute on a healthy run: only a plan window counts.
    #[test]
    fn a_per_minute_api_window_is_never_watched() {
        let (rig, _) = guarded(Some(GUARDED), |_, sink| {
            sink(reading("requests", 0.10));
            sink(reading("requests", 0.90));
            sink(reading("tokens", 0.05));
            sink(reading("tokens", 0.95));
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 0, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 0, "{:?}", kinds(&items));
    }

    /// Two plan windows are two meters: five_hour at 4 percent then
    /// seven_day at 60 is no 56 point jump.
    #[test]
    fn readings_of_two_windows_are_not_one_jump() {
        let (rig, _) = guarded(Some(GUARDED), |_, sink| {
            sink(reading("five_hour", 0.04));
            sink(reading("seven_day", 0.60));
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 0, "{:?}", kinds(&items));
    }

    /// Codex issue 54677: 67 points against 380,821 tokens, 373,120 of
    /// them cached input. Cache reads are tokens the plan meters.
    #[test]
    fn a_jump_with_many_cached_tokens_is_not_a_few_token_jump() {
        let (rig, _) = guarded(Some(GUARDED), |_, sink| {
            sink(reading("seven_day", 0.10));
            sink(spent(7_500, 200, 373_120));
            sink(reading("seven_day", 0.77));
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 0, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 0);
    }

    /// A CLI transport sends its usage once at the end: the tokens of the
    /// span are unknown, and say so rather than reading 0.
    #[test]
    fn a_trip_with_no_usage_yet_reports_its_tokens_as_unknown() {
        let (rig, _) = guarded(Some(GUARDED), |n, sink| {
            if n > 0 {
                return vec![text("ok")];
            }
            sink(reading("seven_day", 0.10));
            sink(reading("seven_day", 0.60));
            vec![a_tool_call()]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        let guard = items
            .iter()
            .find(|i| i["item"] == "turn.guard")
            .unwrap_or_else(|| panic!("no turn.guard: {:?}", kinds(&items)));
        assert_eq!(guard["data"]["tokens_in_window"], Value::Null, "{guard}");
        let asked = items
            .iter()
            .find(|i| i["item"] == "approval.needed")
            .unwrap();
        assert!(
            asked["data"]["reason"]
                .as_str()
                .unwrap()
                .contains("tokens not known"),
            "{asked}"
        );
    }

    /// A trip that lands in the reply that ends the turn has nothing left
    /// to stop: the notice is logged and the turn ends, no approval.
    #[test]
    fn a_trip_in_the_last_reply_logs_the_notice_and_parks_nothing() {
        let (rig, calls) = guarded(Some(GUARDED), |_, sink| {
            sink(reading("five_hour", 0.10));
            sink(spent(1000, 500, 0));
            sink(reading("five_hour", 0.60));
            vec![text("done")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 1, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 0, "{:?}", kinds(&items));
        let done = items.iter().find(|i| i["item"] == "turn.done").unwrap();
        assert_eq!(done["data"]["stop"]["type"], "end_turn");
        assert!(rig.sessions.parked(&id).is_none());
        assert_eq!(calls.load(SeqCst), 1);
    }

    /// A Stop the person sends while the trip is being handled is theirs:
    /// the turn ends aborted, not parked on the guard.
    #[test]
    fn a_stop_during_the_trip_still_ends_the_turn_aborted() {
        let slot: Arc<Mutex<Option<(Sessions, String)>>> = Arc::default();
        let at = slot.clone();
        let (rig, _) = guarded(Some(GUARDED), move |n, sink| {
            if n > 0 {
                return vec![text("ok")];
            }
            sink(reading("five_hour", 0.10));
            sink(spent(1000, 500, 0));
            sink(reading("five_hour", 0.60));
            let (sessions, id) = at.lock().unwrap().clone().unwrap();
            sessions.request_stop(&id);
            vec![a_tool_call()]
        });
        let id = rig.session();
        *slot.lock().unwrap() = Some((rig.sessions.clone(), id.clone()));
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        let done = items
            .iter()
            .find(|i| i["item"] == "turn.done")
            .unwrap_or_else(|| panic!("no turn.done: {:?}", kinds(&items)));
        assert_eq!(done["data"]["stop"]["reason"], "aborted", "{done}");
        assert_eq!(needed(&items), 0, "no question for a turn already stopped");
        assert!(rig.sessions.parked(&id).is_none());
        assert!(!rig.sessions.is_running(&id));
    }

    /// At 80 percent of a plan window a new turn waits for a yes; the
    /// answer is kept for that turn.
    #[test]
    fn a_new_turn_at_eighty_percent_of_a_plan_window_asks_first() {
        let (rig, calls) = guarded(Some(GUARDED), |n, sink| {
            if n == 0 {
                sink(reading("five_hour", 0.85));
            }
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        assert_eq!(needed(&rig.items(&id)), 0, "the first turn saw nothing");
        rig.start_turn(&id, "again").join().unwrap();
        let items = rig.items(&id);
        let asked = items
            .iter()
            .find(|i| i["item"] == "approval.needed")
            .unwrap_or_else(|| panic!("no hold: {:?}", kinds(&items)));
        assert_eq!(asked["data"]["kind"], "guard");
        assert!(
            asked["data"]["reason"]
                .as_str()
                .unwrap()
                .contains("85 percent"),
            "{asked}"
        );
        assert_eq!(calls.load(SeqCst), 1, "nothing was sent while held");
        answer_guard(&rig, &id, true);
        let items = rig.items(&id);
        assert_eq!(needed(&items), 1, "one question for the turn");
        assert_eq!(calls.load(SeqCst), 2);
        assert_eq!(
            items.iter().filter(|i| i["item"] == "turn.done").count(),
            2,
            "{:?}",
            kinds(&items)
        );
        assert_eq!(guards(&items), 0);
    }

    /// At 95 percent a new turn asks with a stronger reason, and a yes
    /// lets that one turn start: a window days from its reset never shuts
    /// every turn out for good.
    #[test]
    fn a_new_turn_at_ninety_five_percent_asks_harder_and_a_yes_starts_it() {
        let (rig, calls) = guarded(Some(GUARDED), |n, sink| {
            if n == 0 {
                sink(reading("seven_day", 0.97));
            }
            vec![text("ok")]
        });
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        rig.start_turn(&id, "again").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(calls.load(SeqCst), 1, "{:?}", kinds(&items));
        let asked = items
            .iter()
            .rev()
            .find(|i| i["item"] == "approval.needed")
            .unwrap_or_else(|| panic!("no question: {:?}", kinds(&items)));
        assert_eq!(asked["data"]["kind"], "guard");
        assert!(
            asked["data"]["reason"]
                .as_str()
                .unwrap()
                .contains("past the 95 percent line"),
            "{asked}"
        );
        assert!(rig.sessions.parked(&id).is_some());
        answer_guard(&rig, &id, true);
        let items = rig.items(&id);
        assert_eq!(calls.load(SeqCst), 2, "{:?}", kinds(&items));
        assert!(!kinds(&items).contains(&"error"), "{:?}", kinds(&items));
        let done = items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(done["data"]["stop"]["type"], "end_turn");
    }

    /// Only the providers a turn's route can call are gated on: a Claude
    /// window at 97 percent says nothing about a route that never uses it.
    #[test]
    fn a_window_of_a_provider_off_the_route_gates_nothing() {
        let (rig, calls) = guarded(Some(GUARDED), |_, _| vec![text("ok")]);
        rig.sessions
            .note_plan("claude_code", "five_hour", 97.0, None);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(needed(&items), 0, "{:?}", kinds(&items));
        assert_eq!(calls.load(SeqCst), 1);
        assert!(kinds(&items).contains(&"turn.done"));
    }

    /// A Claude Code CLI run is cut by the trip through the Stop path, its
    /// turn parked, and a yes resumes the CLI's own session.
    #[cfg(unix)]
    #[test]
    fn a_trip_cuts_a_cli_run_and_a_yes_resumes_its_session() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake_claude.sh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
d="$(dirname "$0")"
echo "$@" >> "$d/calls"
IFS= read -r prompt
echo "$prompt" >> "$d/prompts"
echo '{"type":"system","subtype":"init","session_id":"s"}'
if [ -f "$d/jumped" ]; then
  echo '{"type":"assistant","message":{"content":[{"type":"text","text":"resumed"}]},"session_id":"s"}'
  echo '{"type":"result","subtype":"success","is_error":false,"session_id":"s","usage":{"input_tokens":5,"output_tokens":5}}'
  exit 0
fi
touch "$d/jumped"
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.10},"session_id":"s"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"step one"}]},"session_id":"s"}'
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.60},"session_id":"s"}'
sleep 20
touch "$d/ran_on"
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"s","usage":{"input_tokens":5,"output_tokens":5}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let command = bin.display().to_string();
        let cwd = dir.path().to_path_buf();
        let rig = Rig::named("claude_code", move |_, _| {
            Box::new(omnix::providers::claude_code::ClaudeCodeProvider::new(
                command, cwd,
            ))
        });
        std::fs::write(rig.home.path().join("config.toml"), GUARDED).unwrap();
        let id = rig.session();
        let started = Instant::now();
        rig.start_turn(&id, "go").join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the CLI was not cut"
        );
        let items = rig.items(&id);
        assert_eq!(guards(&items), 1, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 1, "{:?}", kinds(&items));
        assert!(rig.sessions.parked(&id).is_some(), "{:?}", kinds(&items));
        assert!(!dir.path().join("ran_on").exists(), "the CLI ran on");
        answer_guard(&rig, &id, true);
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[1].contains("--resume s"),
            "the second run resumes the first's session: {calls:?}"
        );
        let prompts = std::fs::read_to_string(dir.path().join("prompts")).unwrap();
        let second = prompts.lines().nth(1).expect("a second run");
        assert!(
            second.contains("usage guard") && second != "go",
            "a guard resume never repeats the turn's text: {second}"
        );
        let items = rig.items(&id);
        let done = items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(
            done["data"]["stop"]["type"],
            "end_turn",
            "{:?}",
            kinds(&items)
        );
        assert!(!dir.path().join("ran_on").exists());
    }

    /// A `codex exec` run whose rollout file jumps is
    /// cut by the trip through the Stop path, its turn parked, and a yes
    /// resumes the thread with `exec resume`, sent the continuation, never
    /// the turn's text again.
    #[test]
    fn a_trip_cuts_a_codex_run_and_a_yes_resumes_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(if cfg!(windows) {
            "fake_codex.bat"
        } else {
            "fake_codex.sh"
        });
        let reading = |used: u32| {
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":{used}.0,"window_minutes":300}},"secondary":{{"used_percent":1.0,"window_minutes":10080}}}}}}}}"#
            )
        };
        let sh = format!(
            r#"#!/bin/sh
d="$(dirname "$0")"
echo "$@" >> "$d/calls"
cat >> "$d/prompts"
echo "<end>" >> "$d/prompts"
r="$d/home/sessions/2026/11/05/rollout-2026-11-05T00-00-00-t1.jsonl"
mkdir -p "$(dirname "$r")"
echo '{{"type":"thread.started","thread_id":"t1"}}'
if [ -f "$d/jumped" ]; then
  echo '{{"type":"item.completed","item":{{"id":"i9","type":"agent_message","text":"resumed"}}}}'
  echo '{{"type":"turn.completed","usage":{{"input_tokens":5,"output_tokens":5}}}}'
  exit 0
fi
touch "$d/jumped"
echo '{low}' >> "$r"
echo '{{"type":"item.completed","item":{{"id":"i0","type":"agent_message","text":"step one"}}}}'
sleep 1
echo '{high}' >> "$r"
sleep 20
touch "$d/ran_on"
echo '{{"type":"turn.completed","usage":{{"input_tokens":5,"output_tokens":5}}}}'
"#,
            low = reading(10),
            high = reading(60),
        );
        // The same script for `cmd`: its sleeps are `ping`, and the stop
        // path's kill ends the whole tree, the CLI's Job Object, at once, so
        // `ran_on` never appears.
        let bat = format!(
            r#"@echo off
set d=%~dp0
echo %* >> "%d%calls"
findstr "^" >> "%d%prompts"
echo ^<end^> >> "%d%prompts"
set r=%d%home\sessions\2026\11\05\rollout-2026-11-05T00-00-00-t1.jsonl
if not exist "%d%home\sessions\2026\11\05" mkdir "%d%home\sessions\2026\11\05"
echo {{"type":"thread.started","thread_id":"t1"}}
if exist "%d%jumped" goto again
type nul > "%d%jumped"
echo {low} >> "%r%"
echo {{"type":"item.completed","item":{{"id":"i0","type":"agent_message","text":"step one"}}}}
ping -n 2 127.0.0.1 >nul
echo {high} >> "%r%"
ping -n 21 127.0.0.1 >nul
type nul > "%d%ran_on"
echo {{"type":"turn.completed","usage":{{"input_tokens":5,"output_tokens":5}}}}
exit /b 0
:again
echo {{"type":"item.completed","item":{{"id":"i9","type":"agent_message","text":"resumed"}}}}
echo {{"type":"turn.completed","usage":{{"input_tokens":5,"output_tokens":5}}}}
"#,
            low = reading(10),
            high = reading(60),
        );
        std::fs::write(
            &bin,
            if cfg!(windows) {
                bat.replace('\n', "\r\n")
            } else {
                sh
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(200));
        let command = bin.display().to_string();
        let cwd = dir.path().to_path_buf();
        let home = dir.path().join("home");
        let rig = Rig::named("codex", move |_, _| {
            Box::new(omnix::providers::codex::CodexProvider::new(command, cwd).with_home(home))
        });
        std::fs::write(rig.home.path().join("config.toml"), GUARDED).unwrap();
        let id = rig.session();
        let started = Instant::now();
        rig.start_turn(&id, "list the folder").join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the CLI was not cut"
        );
        let items = rig.items(&id);
        assert_eq!(guards(&items), 1, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 1, "{:?}", kinds(&items));
        assert!(rig.sessions.parked(&id).is_some(), "{:?}", kinds(&items));
        assert!(!dir.path().join("ran_on").exists(), "the CLI ran on");
        answer_guard(&rig, &id, true);
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[1].contains("resume t1"),
            "the second run resumes the first's thread: {calls:?}"
        );
        let prompts = std::fs::read_to_string(dir.path().join("prompts")).unwrap();
        let second = prompts.split("<end>").nth(1).expect("a second run");
        assert!(
            second.contains("usage guard") && !second.contains("list the folder"),
            "a guard resume never repeats the turn's text: {second}"
        );
        let items = rig.items(&id);
        let done = items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(
            done["data"]["stop"]["type"],
            "end_turn",
            "{:?}",
            kinds(&items)
        );
        assert!(!dir.path().join("ran_on").exists());
    }

    /// A trip in the middle of a CLI's own tool call: the kill closes the
    /// call with an `aborted` result, and the resumed CLI is not sent the
    /// turn's text, not that result.
    #[cfg(unix)]
    #[test]
    fn a_resume_after_a_cut_tool_call_never_repeats_the_turns_text() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake_claude.sh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
d="$(dirname "$0")"
IFS= read -r prompt
echo "$prompt" >> "$d/prompts"
echo '{"type":"system","subtype":"init","session_id":"s"}'
if [ -f "$d/jumped" ]; then
  echo '{"type":"assistant","message":{"content":[{"type":"text","text":"resumed"}]},"session_id":"s"}'
  echo '{"type":"result","subtype":"success","is_error":false,"session_id":"s","usage":{"input_tokens":5,"output_tokens":5}}'
  exit 0
fi
touch "$d/jumped"
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.10},"session_id":"s"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"ls"}}]},"session_id":"s"}'
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.60},"session_id":"s"}'
sleep 20
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let command = bin.display().to_string();
        let cwd = dir.path().to_path_buf();
        let rig = Rig::named("claude_code", move |_, _| {
            Box::new(omnix::providers::claude_code::ClaudeCodeProvider::new(
                command, cwd,
            ))
        });
        std::fs::write(rig.home.path().join("config.toml"), GUARDED).unwrap();
        let id = rig.session();
        rig.start_turn(&id, "run the listing").join().unwrap();
        let items = rig.items(&id);
        assert!(
            items
                .iter()
                .any(|i| i["item"] == "tool.result" && i["data"]["id"] == "tu1"),
            "the cut call is closed: {:?}",
            kinds(&items)
        );
        answer_guard(&rig, &id, true);
        let prompts = std::fs::read_to_string(dir.path().join("prompts")).unwrap();
        let second = prompts.lines().nth(1).expect("a second run");
        assert!(!second.contains("run the listing"), "{second}");
        assert!(second.contains("usage guard"), "{second}");
        assert!(!second.contains("tool_result"), "{second}");
    }

    /// A CLI that has lost its session (`--resume` on an id it no longer
    /// holds) is started again once as a fresh session: the notice is in
    /// the log, the turn ends with a reply, and the next turn resumes the
    /// new id.
    #[cfg(unix)]
    #[test]
    fn a_lost_cli_session_restarts_once_and_the_next_turn_resumes_the_new_id() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake_claude.sh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
d="$(dirname "$0")"
echo "$@" >> "$d/calls"
IFS= read -r prompt
n=$(wc -l < "$d/calls")
case "$*" in
  *"--resume s1"*)
    echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"x","errors":["No conversation found with session ID: s1"]}'
    exit 1;;
esac
sid=s2
[ "$n" = 1 ] && sid=s1
echo '{"type":"system","subtype":"init","session_id":"'$sid'"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"fine"}]},"session_id":"'$sid'"}'
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"'$sid'","usage":{"input_tokens":5,"output_tokens":5}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let command = bin.display().to_string();
        let cwd = dir.path().to_path_buf();
        let rig = Rig::named("claude_code", move |_, _| {
            Box::new(omnix::providers::claude_code::ClaudeCodeProvider::new(
                command, cwd,
            ))
        });
        let id = rig.session();
        for text in ["one", "two", "three"] {
            rig.start_turn(&id, text).join().unwrap();
        }
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert!(!calls[0].contains("--resume"), "{calls:?}");
        assert!(calls[1].contains("--resume s1"), "{calls:?}");
        assert!(!calls[2].contains("--resume"), "{calls:?}");
        assert!(calls[3].contains("--resume s2"), "{calls:?}");
        let items = rig.items(&id);
        let lost = items
            .iter()
            .filter(|i| {
                i["item"] == "error"
                    && i["data"]["notice"] == true
                    && i["data"]["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("CLI session was lost"))
            })
            .count();
        assert_eq!(lost, 1, "{:?}", kinds(&items));
        let done: Vec<_> = items.iter().filter(|i| i["item"] == "turn.done").collect();
        assert_eq!(done.len(), 3, "{:?}", kinds(&items));
        assert!(
            done.iter().all(|d| d["data"]["stop"]["type"] == "end_turn"),
            "{:?}",
            kinds(&items)
        );
    }

    /// The gate reads the provider the router will try first, past one
    /// that is cooling down, not the first one configured.
    #[test]
    fn the_gate_reads_the_candidate_the_router_picks() {
        let candidate = |p: &str| Candidate {
            provider: p.to_string(),
            model: "m".to_string(),
            effort: None,
        };
        let mut routes = BTreeMap::new();
        routes.insert(
            "default".to_string(),
            Route {
                candidates: vec![candidate("first"), candidate("second")],
                floor: None,
                budget_usd: 1.0,
            },
        );
        let mut router = Router::new(routes, 300);
        assert_eq!(gate_providers(&router, "default"), ["first"]);
        router.cooldown.record_failure(
            &candidate("first"),
            &omnix::providers::ProviderError::RateLimited {
                retry_after: None,
                headers: None,
            },
        );
        assert_eq!(gate_providers(&router, "default"), ["second"]);
        // Every candidate cooling down (another session's 429, with
        // `wait_for_limits` on): the gate still reads the route as
        // configured, so the turn that will wait is asked about first.
        router.cooldown.record_failure(
            &candidate("second"),
            &omnix::providers::ProviderError::RateLimited {
                retry_after: None,
                headers: None,
            },
        );
        assert!(router.pick("default").is_empty());
        assert_eq!(gate_providers(&router, "default"), ["first"]);
    }

    /// A CLI that fails on its own the moment the trip lands is cut and
    /// parked on the guard like any run the flag ended: the loop reports
    /// every error under a raised Stop flag as `aborted`, so its own error
    /// does not survive (`docs/omnix.md` 4.10 says so).
    #[cfg(unix)]
    #[test]
    fn a_cli_that_fails_right_after_a_trip_parks_on_the_guard() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake_claude.sh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
IFS= read -r prompt
echo '{"type":"system","subtype":"init","session_id":"s"}'
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.10},"session_id":"s"}'
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.60},"session_id":"s"}'
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s","result":"it broke","usage":{"input_tokens":1,"output_tokens":1}}'
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let command = bin.display().to_string();
        let cwd = dir.path().to_path_buf();
        let rig = Rig::named("claude_code", move |_, _| {
            Box::new(omnix::providers::claude_code::ClaudeCodeProvider::new(
                command, cwd,
            ))
        });
        std::fs::write(rig.home.path().join("config.toml"), GUARDED).unwrap();
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        assert_eq!(guards(&items), 1, "{:?}", kinds(&items));
        assert_eq!(needed(&items), 1, "{:?}", kinds(&items));
        assert!(!kinds(&items).contains(&"error"), "{:?}", kinds(&items));
    }

    /// A Stop on a parked guard proposal closes the turn `aborted` and
    /// nothing else: there is no call to close, as for a trust proposal.
    #[test]
    fn stopping_a_parked_guard_logs_only_the_aborted_end() {
        let (rig, _) = guarded(Some(GUARDED), jumps);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let parked = rig.sessions.take_parked(&id, None).expect("parked");
        cancel_parked(&rig.dir(&id), &rig.sessions, &id, &parked.tool_call_id);
        let items = rig.items(&id);
        let orphans: Vec<&Value> = items
            .iter()
            .filter(|i| {
                i["item"] == "tool.result"
                    && i["data"]["id"]
                        .as_str()
                        .is_some_and(|c| c.starts_with("guard-"))
            })
            .collect();
        assert!(orphans.is_empty(), "{orphans:?}");
        let done = items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(done["data"]["stop"]["reason"], "aborted");
    }

    /// 94.99 percent is not "at 95 percent" and is not past the line.
    #[test]
    fn a_window_just_under_the_line_is_floored_not_rounded_up() {
        let (rig, _) = guarded(Some(GUARDED), |_, _| vec![text("ok")]);
        rig.sessions.note_plan("stub", "five_hour", 94.99, None);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let items = rig.items(&id);
        let asked = items
            .iter()
            .find(|i| i["item"] == "approval.needed")
            .unwrap_or_else(|| panic!("no hold: {:?}", kinds(&items)));
        let reason = asked["data"]["reason"].as_str().unwrap();
        assert!(reason.contains("at 94 percent"), "{reason}");
        assert!(!reason.contains("past the"), "{reason}");
    }

    /// A guard park a dead server held closes as `usage_guard` on reopen,
    /// not as a crash.
    #[test]
    fn a_guard_park_closed_on_reopen_reads_usage_guard() {
        let (rig, _) = guarded(Some(GUARDED), jumps);
        let id = rig.session();
        rig.start_turn(&id, "go").join().unwrap();
        let fresh = Sessions::new(rig.home.path().to_path_buf());
        fresh.reopen(&id);
        let items = rig.items(&id);
        let done = items
            .iter()
            .rev()
            .find(|i| i["item"] == "turn.done")
            .unwrap();
        assert_eq!(done["data"]["stop"]["reason"], "usage_guard", "{done}");
    }

    /// A parent idle between turns gets the hand back at once, and
    /// its next turn reads it ahead of that turn's prompt, which is the
    /// turn the Bots plugin's log scan (`message_agent.rs`'s `landed`,
    /// `reached_at`) credits with an idle landing.
    #[test]
    fn an_idle_parent_gets_agent_done_at_once_and_reads_it_before_its_next_prompt() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let rig = Rig::new(move |_, _| Box::new(Captures(captured)));
        child_log(rig.home.path(), "kid", "all done");
        let parent = rig.session();
        hand_back(&rig.sessions, rig.home.path(), &parent, "kid");
        assert_eq!(rig.handbacks(&parent)["kid"]["text"], "all done");
        rig.start_turn(&parent, "what did it find?").join().unwrap();

        let items = rig.items(&parent);
        let landed = position(&items, |i| i["item"] == "tool.result");
        let prompt = position(&items, |i| i["item"] == "user");
        assert!(landed < prompt, "{items:#?}");
        let messages = &requests.lock().unwrap()[0];
        let result = messages
            .iter()
            .position(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
            })
            .expect("the hand back reaches the model");
        let asked = messages
            .iter()
            .rposition(|m| {
                m.role == Role::User
                    && m.content.iter().any(
                        |b| matches!(b, Block::Text { text } if text.contains("what did it find?")),
                    )
            })
            .unwrap();
        assert!(result < asked);
    }

    /// A session mid `spawn_agent` when its parent is
    /// stopped spawns nothing that outlives the Stop. Once the Stop's flags
    /// are set the spawn is refused; a spawn racing the Stop either lands
    /// before the walk, which then stops it, or is refused; either way no
    /// child runs afterwards and the parent's turn ends.
    #[test]
    fn a_spawn_racing_its_parents_stop_leaves_no_child_running() {
        let rig = Rig::new(until_stopped);
        let parent = rig.session();
        let turn = rig.start_turn(&parent, "work");
        let child = rig.spawn(&parent).unwrap();
        abort_tree(&rig.sessions, rig.home.path(), &parent);
        let refused = rig.spawn(&child).unwrap_err();
        assert!(refused.contains("is being stopped"), "{refused}");
        turn.join().unwrap();
        assert!(rig.wait_until(HANG_GUARD, || rig.idle(&child)));

        for _ in 0..5 {
            let parent = rig.session();
            let turn = rig.start_turn(&parent, "work");
            let child = rig.spawn(&parent).unwrap();
            std::thread::scope(|scope| {
                let spawning = scope.spawn(|| rig.spawn(&child));
                abort_tree(&rig.sessions, rig.home.path(), &parent);
                let _ = spawning.join().unwrap();
            });
            turn.join().unwrap();
            let under: Vec<String> = descendants(&rig.sessions, rig.home.path(), &parent);
            assert!(
                rig.wait_until(HANG_GUARD, || under.iter().all(|id| rig.idle(id))),
                "a child outlived the Stop: {under:?}"
            );
            assert!(rig.idle(&parent));
        }
    }

    /// Panics in its model call.
    struct Panics;

    impl Provider for Panics {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, _: &Request) -> anyhow::Result<Response> {
            panic!("the provider panicked");
        }
    }

    /// A child whose turn panics is ended, frees its place
    /// under the caps, and hands back an `agent_done` carrying the error.
    #[test]
    fn a_panicking_child_frees_its_cap_and_hands_back_the_error() {
        let rig = Rig::new(|_, _| Box::new(Panics));
        rig.write_config(&["[agents]", "max_children = 1"]);
        let parent = rig.session();
        let child = rig.spawn(&parent).unwrap();
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.idle(&child) && rig.handbacks(&parent).contains_key(&child)
        }));
        let result = rig
            .items(&parent)
            .into_iter()
            .find(|i| i["item"] == "tool.result" && i["data"]["name"] == "agent_done")
            .unwrap();
        assert_eq!(result["data"]["is_error"], true, "{result}");
        assert!(
            result["data"]["content"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("panicked")),
            "{result}"
        );
        assert_eq!(last_stop(&rig.items(&child)), "error");
        // Its place is free again.
        let next = rig.spawn(&parent).unwrap();
        assert!(rig.wait_until(HANG_GUARD, || rig.idle(&next)));
    }

    /// A background child with an
    /// `output_schema` whose turn panics is checked no more, so
    /// `agent_wait` ends on it instead of waiting for a retry that never
    /// comes.
    #[test]
    fn a_panicking_schema_child_is_no_longer_pending() {
        let rig = Rig::new(|_, _| Box::new(Panics));
        let parent = rig.session();
        let schema = json!({"type": "object"});
        let child = rig
            .spawner(&parent)
            .spawn(SpawnRequest {
                task: "work",
                description: None,
                capability: None,
                cwd: None,
                background: true,
                agent: None,
                isolation: None,
                output_schema: Some(&schema),
            })
            .unwrap()
            .child_id;
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.idle(&child) && rig.handbacks(&parent).contains_key(&child)
        }));
        assert!(!schema_pending(&rig.dir(&child)));
    }

    /// A foreground child whose turn panics is ended the
    /// same way, frees its place, and the spawn's own result carries the
    /// error; no `agent_done` follows, as none follows a foreground child.
    #[test]
    fn a_panicking_foreground_child_frees_its_cap_and_the_spawn_returns_the_error() {
        let rig = Rig::new(|_, _| Box::new(Panics));
        rig.write_config(&["[agents]", "max_children = 1"]);
        let parent = rig.session();
        let foreground = |rig: &Rig| {
            rig.spawner(&parent).spawn(SpawnRequest {
                task: "work",
                description: None,
                capability: None,
                cwd: None,
                background: false,
                agent: None,
                isolation: None,
                output_schema: None,
            })
        };
        let error = foreground(&rig).unwrap_err();
        assert!(error.contains("panicked"), "{error}");
        let child = rig
            .sessions
            .list_ids()
            .into_iter()
            .find(|id| *id != parent)
            .unwrap();
        assert!(rig.idle(&child));
        assert_eq!(last_stop(&rig.items(&child)), "error");
        assert!(rig.handbacks(&parent).is_empty());
        // Its place is free again.
        assert!(foreground(&rig).unwrap_err().contains("panicked"));
    }

    /// Answers each call with the next of `replies`, the last one for ever,
    /// after `delay`; counts the calls in flight at once and keeps the
    /// messages each call was sent.
    struct Replies {
        replies: Mutex<std::collections::VecDeque<String>>,
        last: Mutex<String>,
        delay: Duration,
        now: std::sync::atomic::AtomicUsize,
        most: Arc<std::sync::atomic::AtomicUsize>,
        sent: Arc<Mutex<Vec<Vec<Message>>>>,
    }

    fn replies(list: &[&str], delay: Duration) -> Replies {
        Replies {
            replies: Mutex::new(list.iter().map(|s| s.to_string()).collect()),
            last: Mutex::new(list.last().copied().unwrap_or_default().to_string()),
            delay,
            now: Default::default(),
            most: Arc::default(),
            sent: Arc::default(),
        }
    }

    impl Provider for Replies {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            let at = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(at, SeqCst);
            self.sent.lock().unwrap().push(req.messages.clone());
            std::thread::sleep(self.delay);
            let next = self.replies.lock().unwrap().pop_front();
            let said = next.unwrap_or_else(|| self.last.lock().unwrap().clone());
            self.now.fetch_sub(1, SeqCst);
            Ok(reply(vec![text(&said)], Stop::EndTurn))
        }
    }

    fn request<'a>(task: &'a str, background: bool) -> SpawnRequest<'a> {
        SpawnRequest {
            task,
            description: None,
            capability: None,
            cwd: None,
            background,
            agent: None,
            isolation: None,
            output_schema: None,
        }
    }

    /// Makes the rig's folder a committed git repository.
    fn into_repo(rig: &Rig) {
        let cwd = rig.cwd.path();
        std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Tester"],
            &["config", "user.email", "tester@example.com"],
            &["add", "-A"],
            &["commit", "-qm", "first"],
        ] {
            assert!(
                omnix::process::command("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    /// `isolation: worktree` runs the child in a worktree of its
    /// own under the parent's repository; `agent_wait` and the hand back
    /// carry its branch and changed files, and the user's apply brings
    /// them onto the base.
    #[test]
    fn an_isolated_child_works_in_its_own_worktree_and_names_its_branch() {
        let rig = Rig::new(|_, _| Box::new(replies(&["done"], Duration::from_millis(300))));
        into_repo(&rig);
        let parent = rig.session();
        let spawner = rig.spawner(&parent);
        let child = spawner
            .spawn(SpawnRequest {
                isolation: Some("worktree"),
                ..request("change b", true)
            })
            .unwrap()
            .child_id;
        let info = crate::worktrees::Info::read(&rig.dir(&child)).unwrap();
        assert_eq!(info.branch, format!("omnix/{child}"));
        assert_eq!(info.base, "main");
        std::fs::write(info.path.join("b.txt"), "b\n").unwrap();
        let Waited::Ended { extra, .. } = spawner.wait(&child, Duration::from_secs(10)).unwrap()
        else {
            panic!("the child should end")
        };
        assert_eq!(extra["branch"], format!("omnix/{child}"));
        assert_eq!(extra["changed_files"], json!(["b.txt"]));
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.handbacks(&parent).contains_key(&child)
        }));
        assert_eq!(
            rig.handbacks(&parent)[&child]["changed_files"],
            json!(["b.txt"])
        );
        // A folder outside git is refused by name, and no child is made.
        let plain = tempfile::tempdir().unwrap();
        let refused = spawner
            .spawn(SpawnRequest {
                isolation: Some("worktree"),
                cwd: plain.path().to_str(),
                ..request("x", true)
            })
            .unwrap_err();
        assert!(
            refused.ends_with(
                "is not inside a git repository, so a child cannot work in a worktree of it"
            ),
            "{refused}"
        );
        crate::worktrees::apply(&rig.sessions, rig.home.path(), &child, "merge").unwrap();
        assert!(rig.cwd.path().join("b.txt").is_file());
    }

    /// An answer outside its `output_schema` gets exactly one more
    /// turn with the errors; one that then matches comes back as `output`,
    /// one that still fails is an error keeping the child's text.
    #[test]
    fn an_answer_outside_its_schema_gets_one_retry_then_an_output_or_an_error() {
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]});
        let rig = Rig::new(|_, _| {
            Box::new(replies(
                &["not json", "```json\n{\"ok\": true}\n```"],
                Duration::ZERO,
            ))
        });
        let parent = rig.session();
        let out = rig
            .spawner(&parent)
            .spawn(SpawnRequest {
                output_schema: Some(&schema),
                ..request("check it", false)
            })
            .unwrap();
        assert_eq!(out.extra["output"], json!({"ok": true}));
        assert!(out.error.is_none());
        let items = rig.items(&out.child_id);
        let users: Vec<&Value> = items.iter().filter(|i| i["item"] == "user").collect();
        assert_eq!(users.len(), 2);
        assert!(
            users[0]["data"]["text"]
                .as_str()
                .unwrap()
                .contains("Output contract")
        );
        assert_eq!(users[1]["data"]["schema_retry"], true);
        assert!(
            users[1]["data"]["text"]
                .as_str()
                .unwrap()
                .contains("the reply is not JSON")
        );

        let rig = Rig::new(|_, _| Box::new(replies(&["nope"], Duration::ZERO)));
        let parent = rig.session();
        let out = rig
            .spawner(&parent)
            .spawn(SpawnRequest {
                output_schema: Some(&schema),
                ..request("check it", false)
            })
            .unwrap();
        assert_eq!(out.text.as_deref(), Some("nope"));
        assert!(
            out.error
                .as_deref()
                .unwrap()
                .starts_with("the child's answer did not match output_schema after one retry"),
            "{:?}",
            out.error
        );
        let retries = rig
            .items(&out.child_id)
            .iter()
            .filter(|i| i["data"]["schema_retry"] == true)
            .count();
        assert_eq!(retries, 1, "exactly one retry");
    }

    /// A batch runs every task, never more than `max_parallel` at
    /// once, and answers each in its place.
    #[test]
    fn a_batch_runs_at_most_max_parallel_children_at_once() {
        let provider = replies(&["finished"], Duration::from_millis(250));
        let most = provider.most.clone();
        let rig = Rig::new(move |_, _| Box::new(provider));
        let parent = rig.session();
        let tasks = ["one", "two", "three", "four"];
        let results = rig
            .spawner(&parent)
            .batch(tasks.iter().map(|t| request(t, false)).collect(), Some(2));
        assert_eq!(results.len(), 4);
        for r in &results {
            let o = r.as_ref().unwrap();
            assert_eq!(o.text.as_deref(), Some("finished"));
            assert_eq!(o.extra["aborted"], false);
        }
        assert_eq!(most.load(SeqCst), 2);
        let titles: Vec<String> = results
            .iter()
            .map(|r| {
                let id = &r.as_ref().unwrap().child_id;
                rig.items(id)
                    .into_iter()
                    .find(|i| i["item"] == "user")
                    .unwrap()["data"]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(titles, tasks);
    }

    /// `agent_fork` makes a child whose context is the parent's log
    /// so far, its own call closed as where it forked, then its task.
    #[test]
    fn a_fork_child_starts_from_its_parents_context() {
        let provider = replies(&["forked answer"], Duration::ZERO);
        let sent = provider.sent.clone();
        let rig = Rig::new(move |_, _| Box::new(provider));
        let parent = rig.session();
        let dir = rig.dir(&parent);
        for (kind, data) in [
            ("user", json!({"text": "the codeword is kiwi"})),
            (
                "assistant",
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": "noted"},
                    {"type": "tool_use", "id": "call-9", "name": "agent_fork", "input": {"task": "t"}},
                ]}),
            ),
            (
                "tool.call",
                json!({"id": "call-9", "name": "agent_fork", "input": {"task": "t"}}),
            ),
        ] {
            log::append_item(&dir, kind, data).unwrap();
        }
        let site = omnix::model::CallSite {
            index: 0,
            id: "call-9".into(),
        };
        let out = omnix::model::with_call_site(site, || {
            rig.spawner(&parent).fork(
                SpawnRequest {
                    description: Some("Try it"),
                    ..request("say the codeword", false)
                },
                None,
            )
        })
        .unwrap();
        assert_eq!(out.text.as_deref(), Some("forked answer"));
        let items = rig.items(&out.child_id);
        let session = items.iter().find(|i| i["item"] == "session").unwrap();
        assert_eq!(session["data"]["parent"], parent);
        assert_eq!(session["data"]["kind"], "agent");
        assert_eq!(session["data"]["forked_from"]["source"], parent);
        let closed = items
            .iter()
            .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "call-9")
            .unwrap();
        assert_eq!(closed["data"]["forked"], "child");
        let row = rig.sessions.row(&out.child_id).unwrap();
        assert_eq!(row["title"], "Try it");
        assert_eq!(row["parent"], parent);
        // The child's model read the parent's words, then its own task.
        let first = format!("{:?}", sent.lock().unwrap()[0]);
        assert!(first.contains("the codeword is kiwi"), "{first}");
        assert!(first.contains("say the codeword"), "{first}");
    }

    /// A message to a child that ended starts a new turn on it,
    /// whose end is handed back as a background child's.
    #[test]
    fn agent_send_resumes_an_ended_child_and_hands_its_end_back() {
        let rig = Rig::new(|_, _| Box::new(replies(&["first", "second"], Duration::ZERO)));
        let parent = rig.session();
        let spawner = rig.spawner(&parent);
        let child = spawner.spawn(request("go", true)).unwrap().child_id;
        assert!(rig.wait_until(HANG_GUARD, || rig.idle(&child)
            && rig.handbacks(&parent).contains_key(&child)));
        assert_eq!(spawner.send(&child, "and more").unwrap(), Sent::Resumed);
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.items(&parent)
                .iter()
                .filter(|i| i["item"] == "tool.result" && i["data"]["name"] == "agent_done")
                .count()
                == 2
        }));
        assert_eq!(rig.handbacks(&parent)[&child]["text"], "second");
        // The resuming turn is the parent's message.
        let users: Vec<Value> = rig
            .items(&child)
            .into_iter()
            .filter(|i| i["item"] == "user")
            .map(|i| i["data"].clone())
            .collect();
        assert_eq!(users.len(), 2, "{users:?}");
        assert_eq!(users[0].get("from"), None);
        assert_eq!(users[1]["text"], "and more");
        assert_eq!(users[1]["from"], "parent");
    }

    /// `agent_send` into a running child queues a steer the
    /// child logs as a `user` item marked `from: "parent"`.
    #[test]
    fn agent_send_into_a_running_child_is_logged_from_parent() {
        let rig =
            Rig::new(|_, _| Box::new(replies(&["first", "second"], Duration::from_millis(300))));
        let parent = rig.session();
        let spawner = rig.spawner(&parent);
        let child = spawner.spawn(request("go", true)).unwrap().child_id;
        assert_eq!(spawner.send(&child, "also this").unwrap(), Sent::Queued);
        assert!(rig.wait_until(HANG_GUARD, || {
            rig.items(&child)
                .iter()
                .any(|i| i["item"] == "user" && i["data"]["text"] == "also this")
        }));
        let steer = rig
            .items(&child)
            .into_iter()
            .find(|i| i["item"] == "user" && i["data"]["text"] == "also this")
            .unwrap();
        assert_eq!(steer["data"]["steer"], true, "{steer}");
        assert_eq!(steer["data"]["from"], "parent", "{steer}");
    }

    #[test]
    fn managed_drop_ins_alone_govern_a_session() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let file = managed.path().join("managed-settings.json");
        let drop_ins = managed.path().join("managed-settings.d");
        std::fs::create_dir_all(&drop_ins).unwrap();
        assert!(!settings_files_exist(cwd.path(), home.path(), &file));
        std::fs::write(
            drop_ins.join("10-deny.json"),
            r#"{"permissions": {"deny": ["Read(.env)"]}}"#,
        )
        .unwrap();
        assert!(settings_files_exist(cwd.path(), home.path(), &file));
        let loaded = settings::load_with_managed(cwd.path(), home.path(), &file);
        assert!(matches!(
            Rules::from_settings(&loaded.permissions).decide(
                "read_file",
                &json!({"path": ".env"}),
                cwd.path()
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn a_managed_settings_file_alone_governs_a_session() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let file = managed.path().join("managed-settings.json");
        assert!(!settings_files_exist(cwd.path(), home.path(), &file));
        std::fs::write(
            &file,
            r#"{"permissions": {"deny": ["Read(.env)"]}, "hooks": {"Stop": [{"hooks": [{"command": "managed"}]}]}}"#,
        )
        .unwrap();
        assert!(settings_files_exist(cwd.path(), home.path(), &file));

        // Its deny rules and hooks bind with no other file anywhere.
        let loaded = settings::load_with_managed(cwd.path(), home.path(), &file);
        let rules = Rules::from_settings(&loaded.permissions);
        assert!(matches!(
            rules.decide("read_file", &json!({"path": ".env"}), cwd.path()),
            Decision::Deny(_)
        ));
        let hooks = omnix::conventions::hooks::effective(
            &loaded,
            cwd.path(),
            home.path(),
            managed.path(),
            true,
        );
        assert!(session_hooks(hooks, None).contains_key("Stop"));
    }

    /// Asks for one `run_command` of `argv` (`t1`), then ends.
    struct OneCommand(Value);

    impl Provider for OneCommand {
        fn id(&self) -> &str {
            "stub"
        }
        fn complete(&self, req: &Request) -> anyhow::Result<Response> {
            let ran = req.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
            });
            Ok(if ran {
                reply(vec![text("done")], Stop::EndTurn)
            } else {
                reply(
                    vec![Block::ToolUse {
                        id: "t1".into(),
                        name: "run_command".into(),
                        input: json!({"command": self.0}),
                    }],
                    Stop::ToolUse,
                )
            })
        }
    }

    /// A rig whose project runs `hooks` under `bypassPermissions`, its
    /// model asking for one `run_command` of `argv`; the turn's `t1`
    /// result once it ran.
    fn one_command_under(hooks: Value, argv: Value) -> Value {
        crate::goals::rig::isolate_user_home();
        let rig = Rig::new(move |_, _| Box::new(OneCommand(argv)));
        let claude = rig.cwd.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join("settings.json"),
            json!({"permissions": {"defaultMode": "bypassPermissions"}, "hooks": hooks})
                .to_string(),
        )
        .unwrap();
        let id = rig
            .sessions
            .create_session(
                "default",
                rig.cwd.path().to_str(),
                &["run_command"],
                None,
                "session",
                None,
                None,
            )
            .unwrap();
        rig.start_turn(&id, "go").join().unwrap();
        rig.items(&id)
            .into_iter()
            .find(|i| i["item"] == "tool.result" && i["data"]["id"] == "t1")
            .map(|i| i["data"].clone())
            .unwrap_or_else(|| panic!("no t1 result: {:?}", rig.items(&id)))
    }

    /// Claude Code's `CLAUDE_ENV_FILE`: a SessionStart hook that appends
    /// `export FOO=bar` to it gives the session's next command `FOO`.
    #[test]
    fn a_session_start_hooks_env_file_reaches_the_next_command() {
        let argv = if cfg!(windows) {
            json!(["cmd", "/C", "echo %FOO%"])
        } else {
            json!(["sh", "-c", "echo $FOO"])
        };
        let result = one_command_under(
            json!({"SessionStart": [{"hooks": [{"type": "command",
                "command": r#"echo 'export FOO=bar' >> "$CLAUDE_ENV_FILE""#}]}]}),
            argv,
        );
        assert_eq!(result["is_error"], false, "{result}");
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .lines()
                .any(|l| l.trim() == "bar"),
            "{result}"
        );
    }

    /// `onFailure: "block"` counts a stdout that opens a JSON object and
    /// does not parse as a failure, as Claude Code counts invalid output:
    /// the PreToolUse hook blocks the call, its line the reason.
    #[test]
    fn on_failure_block_counts_an_unparsable_stdout_as_a_failure() {
        let argv = if cfg!(windows) {
            json!(["cmd", "/C", "echo ran"])
        } else {
            json!(["sh", "-c", "echo ran"])
        };
        let result = one_command_under(
            json!({"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command",
                "command": "echo '{\"decision\": '", "onFailure": "block"}]}]}),
            argv,
        );
        let content = result["content"].as_str().unwrap();
        assert_eq!(result["is_error"], true, "{result}");
        assert!(!content.lines().any(|l| l.trim() == "ran"), "{result}");
        assert!(content.contains("not valid JSON"), "{result}");
    }
}

#[cfg(test)]
mod limit_wait_tests {
    use super::*;

    fn router(providers: &[&str]) -> Router {
        let route = Route {
            candidates: providers
                .iter()
                .map(|p| Candidate {
                    provider: p.to_string(),
                    model: "m".into(),
                    effort: None,
                })
                .collect(),
            floor: None,
            budget_usd: 1.0,
        };
        Router::new(BTreeMap::from([("default".to_string(), route)]), 300)
    }

    fn failed(provider: &str, kind: Option<&'static str>) -> run::RunResult {
        run::RunResult {
            messages: Vec::new(),
            usage: Usage::default(),
            cost_usd: None,
            billing: None,
            status: RunStatus::Error("the CLI hit its limit".into()),
            candidate: Some(Candidate {
                provider: provider.into(),
                model: "m".into(),
                effort: None,
            }),
            context_window: None,
            error_kind: kind,
        }
    }

    /// The `claude` CLI's own failure parks nothing in the router: the turn
    /// waits for the reset its stream's hit limit named, and only then.
    #[test]
    fn a_cli_rate_limit_waits_for_the_reset_its_stream_named() {
        let now = omnix::providers::limits::now_secs();
        let held = BTreeMap::from([("claude_code".to_string(), now + 600)]);
        let r = router(&["claude_code"]);
        let outcome = failed("claude_code", Some("rate_limit"));
        assert_eq!(limit_until(&r, "chat", &outcome, &held), Some(now + 600));
        // Another kind of failure, a reset already past, or none logged.
        assert_eq!(
            limit_until(&r, "chat", &failed("claude_code", Some("auth")), &held),
            None
        );
        let past = BTreeMap::from([("claude_code".to_string(), now - 5)]);
        assert_eq!(limit_until(&r, "chat", &outcome, &past), None);
        assert_eq!(limit_until(&r, "chat", &outcome, &BTreeMap::new()), None);
        // A Stop or a refusal never waits.
        let mut stopped = failed("claude_code", Some("rate_limit"));
        stopped.status = RunStatus::Error("aborted".into());
        assert_eq!(limit_until(&r, "chat", &stopped, &held), None);
        // A second candidate that is free means the turn could have run.
        let both = router(&["claude_code", "anthropic"]);
        assert_eq!(limit_until(&both, "chat", &outcome, &held), None);
        // A reset more than four hours away (a weekly window) is not
        // waited for.
        let far = BTreeMap::from([("claude_code".to_string(), now + 5 * 3600)]);
        assert_eq!(limit_until(&r, "chat", &outcome, &far), None);
        let near = BTreeMap::from([("claude_code".to_string(), now + 4 * 3600 - 5)]);
        assert!(limit_until(&r, "chat", &outcome, &near).is_some());
    }

    /// Every candidate held: the soonest reset wins.
    #[test]
    fn the_soonest_of_every_candidates_limit_is_the_wait() {
        let now = omnix::providers::limits::now_secs();
        let mut r = router(&["claude_code", "anthropic"]);
        r.cooldown.record_failure(
            &Candidate {
                provider: "anthropic".into(),
                model: "m".into(),
                effort: None,
            },
            &omnix::providers::ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                headers: None,
            },
        );
        let held = BTreeMap::from([("claude_code".to_string(), now + 600)]);
        let until = limit_until(
            &r,
            "chat",
            &failed("claude_code", Some("rate_limit")),
            &held,
        )
        .expect("both held");
        assert!((now + 59..=now + 61).contains(&until), "{until}");
    }
}

#[cfg(test)]
mod catalog_pin_tests {
    use super::*;

    fn route() -> Route {
        Route {
            candidates: crate::config::default_candidates("claude_code"),
            ..Default::default()
        }
    }

    #[test]
    fn a_catalog_model_runs_on_its_providers_candidate_with_an_effort_only_when_it_takes_one() {
        let opus = catalog_candidate(&route(), "claude-opus-4-6", None).unwrap();
        assert_eq!(
            (
                opus.provider.as_str(),
                opus.model.as_str(),
                opus.effort.as_deref()
            ),
            ("claude_code", "claude-opus-4-6", Some("medium"))
        );
        let haiku = catalog_candidate(&route(), "claude-haiku-4-5", None).unwrap();
        assert_eq!(haiku.effort, None, "Haiku 4.5 takes no effort");
        assert_eq!(catalog_candidate(&route(), "gpt-6-luna", None), None);
    }

    /// A route over the plan and the API key (docs/omnix.md 4.3's
    /// `code_edit`): a model picked under one provider runs on that one.
    #[test]
    fn a_pick_runs_on_its_own_provider_never_another_offering_the_same_model() {
        let mut routes = BTreeMap::new();
        let mut candidates = crate::config::default_candidates("claude_code");
        candidates.extend(crate::config::default_candidates("anthropic"));
        routes.insert(
            "code_edit".to_string(),
            Route {
                candidates,
                ..Default::default()
            },
        );
        let router = Router::new(routes, 300);
        let pick = |model: &str, provider: Option<&str>| {
            pinned_candidate(&router, "code_edit", Some(model), provider).map(|c| c.provider)
        };
        assert_eq!(
            pick("claude-sonnet-5-5", Some("anthropic")).as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            pick("claude-sonnet-5-5", None).as_deref(),
            Some("claude_code")
        );
        assert_eq!(
            pick("claude-opus-5-5", Some("anthropic")).as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            pick("claude-opus-5-5", Some("claude_code")).as_deref(),
            Some("claude_code")
        );
        assert_eq!(pick("claude-opus-5-5", Some("openai")), None);
    }
}

/// A `monitor.event` replayed on rebuild, and a
/// monitor's lines on an idle session starting a turn through the loops
/// timer's starter.
#[cfg(test)]
mod monitor_tests {
    use super::*;
    // The tests that start a monitor run `sh`, Unix only.
    #[cfg(unix)]
    use crate::goals::rig::{Rig, script, wait_until};
    #[cfg(unix)]
    use std::time::Duration;

    /// How long a wait on a turn, a child process or a server runs before the
    /// test fails as hung. Every wait returns as soon as its state shows, so
    /// the bound only guards a hang; a loaded machine stays well inside it.
    #[cfg(unix)]
    const HANG_GUARD: Duration = Duration::from_secs(120);

    #[test]
    fn a_monitor_event_is_rebuilt_as_its_own_user_message_in_place() {
        let items = vec![
            json!({"item": "user", "data": {"text": "go"}}),
            json!({"item": "assistant", "data": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "a", "name": "monitor", "input": {}},
            ]}}),
            json!({"item": "tool.result", "data": {"id": "a", "is_error": false, "content": "started"}}),
            json!({"item": "monitor.event", "data": {"monitor": "mon-1", "description": "the build", "lines": ["FAILED"], "ended": false}}),
            json!({"item": "assistant", "data": {"role": "assistant", "content": [
                {"type": "text", "text": "the build failed"},
            ]}}),
        ];
        let messages = rebuild_messages(&items);
        let roles: Vec<Role> = messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                Role::User,
                Role::Assistant,
                Role::User,
                Role::User,
                Role::Assistant
            ]
        );
        let Block::Text { text } = &messages[3].content[0] else {
            panic!("{messages:?}");
        };
        assert_eq!(
            text,
            &omnix::tools::monitor::event_text(&items[3]["data"]),
            "{messages:?}"
        );
        assert!(text.contains("FAILED"));
    }

    #[cfg(unix)]
    #[test]
    fn a_monitors_lines_on_an_idle_session_start_one_turn_through_the_loops_starter() {
        let stub = script("stub", &[], "noted");
        let seen = stub.seen.clone();
        let rig = Rig::new(stub, script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        let ctx = omnix::tools::run_command::Context {
            session: Some(id.clone()),
            stop: Some(rig.state.sessions.stop_flag(&id)),
            ..Default::default()
        };
        let started = omnix::tools::monitor::call(
            cwd.path(),
            &json!({"command": ["sh", "-c", "echo DEPLOY DONE; sleep 30"], "description": "the deploy"}),
            &ctx,
        );
        assert!(
            matches!(started, omnix::model::ToolOutcome::Ok(_)),
            "{started:?}"
        );
        crate::loops::start(&rig.state);
        let woke = |items: &[Value]| {
            items.iter().any(|i| i["item"] == "monitor.event")
                && items.iter().any(|i| i["item"] == "turn.done")
        };
        assert!(wait_until(HANG_GUARD, || woke(&rig.items(&id)) && rig.idle(&id)));
        let items = rig.items(&id);
        let users: Vec<&Value> = items.iter().filter(|i| i["item"] == "user").collect();
        assert_eq!(users.len(), 1, "{items:#?}");
        assert_eq!(
            users[0]["data"]["text"],
            omnix::tools::monitor::WAKE_TEXT,
            "{items:#?}"
        );
        assert_eq!(users[0]["data"]["system"], true);
        assert_eq!(users[0]["data"]["monitor"], true);
        let event = items.iter().find(|i| i["item"] == "monitor.event").unwrap();
        assert_eq!(event["data"]["lines"], json!(["DEPLOY DONE"]));
        let sent = seen.lock().unwrap();
        let last = sent[0].messages.last().unwrap();
        let Block::Text { text } = &last.content[0] else {
            panic!("{last:?}");
        };
        assert!(text.contains("DEPLOY DONE"), "{text}");
        drop(sent);
        // One batch, one turn: nothing more waits, so no second wake.
        std::thread::sleep(Duration::from_millis(2500));
        let wakes = rig
            .items(&id)
            .iter()
            .filter(|i| i["item"] == "user")
            .count();
        assert_eq!(wakes, 1);
        omnix::tools::monitor::forget(&id);
    }

    #[cfg(unix)]
    fn start_monitor(cwd: &Path, id: &str, script: &str, mode: Option<&str>) {
        let ctx = omnix::tools::run_command::Context {
            session: Some(id.to_string()),
            turn_mode: mode.map(str::to_string),
            ..Default::default()
        };
        let started = omnix::tools::monitor::call(
            cwd,
            &json!({"command": ["sh", "-c", script], "description": "watch"}),
            &ctx,
        );
        assert!(
            matches!(started, omnix::model::ToolOutcome::Ok(_)),
            "{started:?}"
        );
    }

    #[cfg(unix)]
    fn users(rig: &Rig, id: &str) -> Vec<Value> {
        rig.items(id)
            .into_iter()
            .filter(|i| i["item"] == "user")
            .collect()
    }

    /// Writes one finished wake turn into `id`'s log by hand.
    #[cfg(unix)]
    fn logged_wake(rig: &Rig, id: &str) {
        let dir = rig.dir(id);
        omnix::log::append_item(
            &dir,
            "user",
            json!({"text": omnix::tools::monitor::WAKE_TEXT, "system": true, "monitor": true}),
        )
        .unwrap();
        omnix::log::append_item(
            &dir,
            "monitor.event",
            json!({"monitor": "mon-0", "description": "d", "lines": ["x"], "ended": false}),
        )
        .unwrap();
        omnix::log::append_item(&dir, "turn.done", json!({"stop": {"reason": "end_turn"}}))
            .unwrap();
    }

    /// The third monitor wake in a row says it is the last,
    /// and a fourth never starts; the lines wait for a person's turn.
    #[cfg(unix)]
    #[test]
    fn the_third_monitor_wake_says_it_is_the_last_and_a_fourth_never_starts() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        logged_wake(&rig, &id);
        logged_wake(&rig, &id);
        start_monitor(cwd.path(), &id, "echo A; sleep 2; echo B; sleep 30", None);
        crate::loops::start(&rig.state);
        assert!(wait_until(HANG_GUARD, || users(&rig, &id).len() == 3
            && rig.idle(&id)
            && rig
                .items(&id)
                .iter()
                .rev()
                .take_while(|i| i["item"] != "user")
                .any(|i| i["item"] == "turn.done")));
        let third = rig
            .items(&id)
            .into_iter()
            .rfind(|i| i["item"] == "monitor.event")
            .unwrap();
        assert_eq!(
            third["data"]["lines"],
            json!(["A", omnix::tools::monitor::WAKES_SPENT])
        );
        std::thread::sleep(Duration::from_millis(4000));
        assert_eq!(users(&rig, &id).len(), 3, "a fourth wake started");
        assert!(omnix::tools::monitor::waiting().contains(&id));
        omnix::tools::monitor::forget(&id);
    }

    /// Monitor wakes are counted apart from a hook's, so
    /// three of them never spend an `asyncRewake` hook's wakes.
    #[test]
    fn three_monitor_wakes_leave_a_hooks_wakes_unspent() {
        let wake = json!({"item": "user", "data": {"text": "w", "system": true, "monitor": true}});
        let hook = json!({"item": "user", "data": {"text": "h", "system": true}});
        let person = json!({"item": "user", "data": {"text": "p"}});
        let items = vec![person, wake.clone(), wake.clone(), wake.clone()];
        assert_eq!(wakes_in_a_row(&items), 0);
        let mut with_hook = items.clone();
        with_hook.push(hook);
        with_hook.push(wake);
        assert_eq!(wakes_in_a_row(&with_hook), 1);
    }

    /// A monitor started in a plan turn wakes in plan.
    #[cfg(unix)]
    #[test]
    fn a_monitor_started_in_a_plan_turn_wakes_in_plan() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        start_monitor(cwd.path(), &id, "echo PLANNED; sleep 30", Some("plan"));
        crate::loops::start(&rig.state);
        assert!(wait_until(HANG_GUARD, || rig
            .items(&id)
            .iter()
            .any(|i| i["item"] == "turn.done")
            && rig.idle(&id)));
        let routes: Vec<Value> = rig
            .items(&id)
            .into_iter()
            .filter(|i| i["item"] == "route")
            .collect();
        assert!(!routes.is_empty());
        assert!(
            routes.iter().all(|r| r["data"]["mode"] == "plan"),
            "{routes:#?}"
        );
        omnix::tools::monitor::forget(&id);
    }

    /// An archived session's monitors are killed and never
    /// wake it.
    #[cfg(unix)]
    #[test]
    fn an_archived_sessions_monitor_is_killed_and_never_wakes_it() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        rig.state
            .sessions
            .set_flag(&id, crate::session::Flag::Archived(true))
            .unwrap();
        start_monitor(cwd.path(), &id, "echo LATE; sleep 30", None);
        crate::loops::start(&rig.state);
        assert!(wait_until(HANG_GUARD, || {
            omnix::tools::monitor::running(&id) == 0
                && !omnix::tools::monitor::sessions().contains(&id)
        }));
        std::thread::sleep(Duration::from_millis(1500));
        assert!(users(&rig, &id).is_empty());
    }

    /// A child agent with a log
    /// keeps its monitor through its turn, the loops timer ticking, and
    /// loses it when the turn ends; it is never woken.
    #[cfg(unix)]
    #[test]
    fn a_child_agents_monitor_ends_with_its_turn() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let child = rig
            .state
            .sessions
            .create_session(
                "default",
                cwd.path().to_str(),
                &[],
                None,
                "agent",
                None,
                None,
            )
            .unwrap();
        let header = omnix::log::read_session(&rig.dir(&child)).unwrap().unwrap();
        assert_eq!(header["kind"], "agent", "{header}");
        assert!(rig.state.sessions.try_start_turn(&child));
        start_monitor(cwd.path(), &child, "echo MID; sleep 30", None);
        crate::loops::start(&rig.state);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(omnix::tools::monitor::running(&child), 1, "killed mid turn");
        // A park returns from `run_turn` and runs
        // `child_turn_ended`; the monitor and its waiting line survive it
        // for the resumed turn.
        child_turn_ended(rig.home.path(), &child);
        assert_eq!(
            omnix::tools::monitor::running(&child),
            1,
            "killed at a park"
        );
        assert!(omnix::tools::monitor::waiting().contains(&child));
        rig.state.sessions.finish_turn(&child);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(users(&rig, &child).is_empty(), "a child was woken");
        // Any end of the child's turn (a drive, a resume, a panic's guard)
        // writes `turn.done`, which ends its monitors.
        record(
            &rig.dir(&child),
            &rig.state.sessions,
            &child,
            "turn.done",
            json!({"stop": {"type": "end_turn"}}),
        );
        assert_eq!(omnix::tools::monitor::running(&child), 0);
    }

    /// A top level session's `turn.done` keeps its
    /// monitor, which goes on to wake it.
    #[cfg(unix)]
    #[test]
    fn a_top_level_turns_end_keeps_its_monitor() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        start_monitor(cwd.path(), &id, "sleep 30", None);
        record(
            &rig.dir(&id),
            &rig.state.sessions,
            &id,
            "turn.done",
            json!({"stop": {"type": "end_turn"}}),
        );
        assert_eq!(omnix::tools::monitor::running(&id), 1);
        omnix::tools::monitor::forget(&id);
    }

    /// The wake's mode is capped by every live monitor, one
    /// with no lines waiting included.
    #[cfg(unix)]
    #[test]
    fn a_wake_is_capped_by_a_quiet_monitors_plan_mode() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        start_monitor(cwd.path(), &id, "sleep 30", Some("plan"));
        start_monitor(cwd.path(), &id, "echo LOUD; sleep 30", Some("acceptEdits"));
        crate::loops::start(&rig.state);
        assert!(wait_until(HANG_GUARD, || rig
            .items(&id)
            .iter()
            .any(|i| i["item"] == "turn.done")
            && rig.idle(&id)));
        let route = rig
            .items(&id)
            .into_iter()
            .find(|i| i["item"] == "route")
            .unwrap();
        assert_eq!(route["data"]["mode"], "plan", "{route}");
        omnix::tools::monitor::forget(&id);
    }

    /// The wake is capped at the row's mode, the last turn's
    /// own `mode`, as well as the settings default.
    #[cfg(unix)]
    #[test]
    fn a_wake_is_capped_at_the_rows_remembered_mode() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        omnix::log::append_item(
            &rig.dir(&id),
            "route",
            json!({"provider": "stub", "model": "m", "mode": "plan", "skipped": []}),
        )
        .unwrap();
        start_monitor(cwd.path(), &id, "echo ROW; sleep 30", None);
        crate::loops::start(&rig.state);
        assert!(wait_until(HANG_GUARD, || rig
            .items(&id)
            .iter()
            .any(|i| i["item"] == "turn.done")
            && rig.idle(&id)));
        let routes: Vec<Value> = rig
            .items(&id)
            .into_iter()
            .filter(|i| i["item"] == "route")
            .skip(1)
            .collect();
        assert!(!routes.is_empty());
        assert!(
            routes.iter().all(|r| r["data"]["mode"] == "plan"),
            "{routes:#?}"
        );
        omnix::tools::monitor::forget(&id);
    }

    /// The server's own stops (a hook's halt on a bridged
    /// call, a failed bridge resume) end the session's monitors too.
    #[cfg(unix)]
    #[test]
    fn a_servers_own_stop_ends_the_sessions_monitors() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        start_monitor(cwd.path(), &id, "sleep 30", None);
        assert_eq!(omnix::tools::monitor::running(&id), 1);
        stop_with_monitors(&rig.state.sessions, &id);
        assert_eq!(omnix::tools::monitor::running(&id), 0);
        assert!(
            rig.state
                .sessions
                .stop_flag(&id)
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    /// A Stop then an immediate turn start leaves no
    /// monitor: the Stop kills it, never a flag the start resets.
    #[cfg(unix)]
    #[test]
    fn a_stop_then_an_immediate_turn_start_leaves_no_monitor() {
        let rig = Rig::new(script("stub", &[], "noted"), script("judge", &[], "{}"));
        let cwd = tempfile::tempdir().unwrap();
        let id = rig.session(cwd.path());
        let marker = cwd.path().join("alive");
        let script = format!("while true; do touch {}; sleep 0.2; done", marker.display());
        start_monitor(cwd.path(), &id, &script, None);
        assert!(crate::serve::abort_turn(&rig.state, &id));
        assert!(rig.state.sessions.try_start_turn(&id));
        assert_eq!(omnix::tools::monitor::running(&id), 0);
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_file(&marker);
        std::thread::sleep(Duration::from_millis(800));
        assert!(!marker.exists(), "the monitor's command outlived the Stop");
        rig.state.sessions.finish_turn(&id);
    }
}

/// What a steer's effort does to the turn it lands
/// in, below the route (`tests/steer_effort.rs` runs the loop).
#[cfg(test)]
mod steer_effort_tests {
    use super::*;

    fn candidate(provider: &str, model: &str, effort: Option<&str>) -> Candidate {
        Candidate {
            provider: provider.into(),
            model: model.into(),
            effort: effort.map(str::to_string),
        }
    }

    fn running(home: &Path) -> (Sessions, PathBuf) {
        let dir = home.join("runs").join("s1");
        log::write_header(&dir, "s1", "default", "", "", "t").unwrap();
        let sessions = Sessions::new(home.to_path_buf());
        assert!(sessions.try_start_turn("s1"));
        (sessions, dir)
    }

    #[test]
    fn a_level_raises_only_above_the_current_one_on_the_scale() {
        assert!(effort_raises("xhigh", None));
        assert!(effort_raises("xhigh", Some("high")));
        assert!(!effort_raises("xhigh", Some("xhigh")));
        assert!(!effort_raises("high", Some("max")));
        assert!(effort_raises("high", Some("minimal")));
        assert!(!effort_raises("minimal", None));
    }

    #[test]
    fn a_raise_lands_in_the_pin_once_and_never_lowers_it() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, _) = running(home.path());
        assert!(sessions.raise_effort("s1", "high", Some("low")));
        assert_eq!(sessions.turn_pin("s1").effort.as_deref(), Some("high"));
        assert!(!sessions.raise_effort("s1", "high", Some("low")));
        assert!(!sessions.raise_effort("s1", "medium", Some("low")));
        assert!(sessions.raise_effort("s1", "max", Some("low")));
        assert_eq!(sessions.turn_pin("s1").effort.as_deref(), Some("max"));
        sessions.finish_turn("s1");
        assert!(
            !sessions.raise_effort("s1", "ultra", None),
            "no turn runs, nothing to raise"
        );
    }

    #[test]
    fn a_candidate_takes_the_raise_only_when_it_lists_it_and_it_ranks_above() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, _) = running(home.path());
        let deepseek = |effort| candidate("deepseek", "deepseek-v4-pro", effort);
        assert_eq!(steer_raise(&sessions, "s1", &deepseek(Some("low"))), None);
        assert!(sessions.raise_effort("s1", "high", Some("low")));
        assert_eq!(
            steer_raise(&sessions, "s1", &deepseek(Some("low"))).as_deref(),
            Some("high")
        );
        assert_eq!(steer_raise(&sessions, "s1", &deepseek(Some("max"))), None);
        assert_eq!(steer_raise(&sessions, "s1", &deepseek(Some("high"))), None);
        assert_eq!(
            steer_raise(&sessions, "s1", &candidate("local", "m", None)),
            None,
            "a candidate that lists no level keeps its own"
        );
    }

    #[test]
    fn a_raised_turns_chained_steer_stays_unpinned_and_the_hook_raises_each_candidate_it_tries() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, dir) = running(home.path());
        assert!(sessions.raise_effort("s1", "xhigh", Some("low")));
        let route = |candidates| {
            let mut routes = BTreeMap::new();
            routes.insert(
                "default".to_string(),
                Route {
                    candidates,
                    ..Default::default()
                },
            );
            Router::new(routes, 300)
        };
        let a = candidate("deepseek", "deepseek-v4-pro", Some("low"));
        let b = candidate("claude_code", "claude-opus-5-5", Some("low"));
        let router = route(vec![a.clone(), b.clone()]);
        let ctx = TurnContext {
            home: home.path().to_path_buf(),
            id: "s1".into(),
            capability: "default".into(),
            text: "first".into(),
            router: Arc::new(Mutex::new(router.clone())),
            providers: Arc::new(BTreeMap::new()),
            prices: Arc::new(BTreeMap::new()),
            sessions: sessions.clone(),
            server_cwd: home.path().to_path_buf(),
            brain_workspace: Default::default(),
            model: None,
            provider: None,
            effort: None,
            mode: None,
            attachments: Vec::new(),
            marks: Value::Null,
        };
        let chained = chained_context(ctx, Steer::user("next"));
        assert_eq!(chained.text, "next");
        assert_eq!(
            (&chained.model, &chained.provider, &chained.effort),
            (&None, &None, &None),
            "the raise is not carried as a pin"
        );
        assert!(
            pinned_for_turn(&router, "default", None, None, None).is_none(),
            "so the chained turn keeps its whole route and its failover"
        );
        // Each candidate it tries takes the raise at the level it lists.
        let (hook, _) = effort_hook(&sessions, &dir, "s1", None);
        assert_eq!(hook(&a).as_deref(), Some("high"), "deepseek tops at high");
        assert_eq!(hook(&b).as_deref(), Some("xhigh"));
        let items = log::read(&dir).unwrap();
        let routes: Vec<&Value> = items.iter().filter(|i| i["item"] == "route").collect();
        assert_eq!(routes.len(), 2, "{items:?}");
        assert_eq!(routes[0]["data"]["provider"], "deepseek");
        assert_eq!(routes[1]["data"]["provider"], "claude_code");
        assert_eq!(routes[1]["data"]["effort"], "xhigh");
    }

    #[test]
    fn a_steer_raises_under_the_lock_that_queues_it_and_a_refused_steer_raises_nothing() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, _) = running(home.path());
        let raised = sessions
            .steer_raising("s1", Steer::user("ultrathink"), None, ("high", Some("low")))
            .unwrap();
        assert!(raised);
        assert_eq!(sessions.turn_pin("s1").effort.as_deref(), Some("high"));
        assert_eq!(sessions.take_steers("s1").len(), 1);
        let again = sessions
            .steer_raising("s1", Steer::user("more"), None, ("medium", Some("low")))
            .unwrap();
        assert!(!again, "a lower level raises nothing");
        // Another turn's id: refused, and the pin is not touched.
        let other = tempfile::tempdir().unwrap();
        let (fresh, _) = running(other.path());
        assert_eq!(
            fresh.steer_raising("s1", Steer::user("x"), Some("not-this-turn"), ("max", None)),
            Err("another turn is running")
        );
        assert_eq!(fresh.turn_pin("s1").effort, None);
        fresh.finish_turn("s1");
        assert_eq!(
            fresh.steer_raising("s1", Steer::user("x"), None, ("max", None)),
            Err("no turn is running")
        );
        assert_eq!(fresh.turn_pin("s1").effort, None);
    }

    #[test]
    fn the_loops_hook_logs_a_raise_only_for_the_candidate_that_takes_it() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, dir) = running(home.path());
        assert!(sessions.raise_effort("s1", "high", Some("low")));
        let (hook, applied) = effort_hook(&sessions, &dir, "s1", Some("plan".into()));
        let routes = |dir: &Path| -> Vec<Value> {
            log::read(dir)
                .unwrap()
                .into_iter()
                .filter(|i| i["item"] == "route")
                .collect()
        };
        // The candidate that runs takes it: one item, naming it.
        let deepseek = candidate("deepseek", "deepseek-v4-pro", Some("low"));
        assert_eq!(hook(&deepseek).as_deref(), Some("high"));
        assert_eq!(hook(&deepseek).as_deref(), Some("high"));
        let items = routes(&dir);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["data"]["provider"], "deepseek");
        assert_eq!(items[0]["data"]["raised"], true);
        assert_eq!(items[0]["data"]["mode"], "plan");
        assert_eq!(applied_effort(&applied, &deepseek).as_deref(), Some("high"));
        // A failover candidate that does not list the level: no item, own effort.
        let local = candidate("local", "m", None);
        assert_eq!(hook(&local), None);
        assert_eq!(routes(&dir).len(), 1);
        assert_eq!(applied_effort(&applied, &local), None);
        // One already at max keeps it, with no item.
        assert_eq!(
            hook(&candidate("deepseek", "deepseek-v4-pro", Some("max"))),
            None
        );
        assert_eq!(routes(&dir).len(), 1);
        // One that takes it logs its own item.
        let anthropic = candidate("anthropic", "claude-opus-5-5", Some("low"));
        assert_eq!(hook(&anthropic).as_deref(), Some("high"));
        let items = routes(&dir);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[1]["data"]["provider"], "anthropic");
    }

    #[test]
    fn a_raised_route_is_no_answer_for_the_readers_of_the_last_settled_model() {
        let route = |model: &str, extra: Value| {
            let mut data = json!({"provider": "p", "model": model});
            data.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"item": "route", "data": data})
        };
        let items = vec![
            route("claude-haiku-4-5", json!({})),
            route("claude-sonnet-5", json!({"planned": true})),
            route("claude-sonnet-5", json!({"raised": true})),
        ];
        assert_eq!(inherited_model(&items).as_deref(), Some("claude-haiku-4-5"));
        let home = tempfile::tempdir().unwrap();
        let (sessions, dir) = running(home.path());
        for item in &items {
            record(&dir, &sessions, "s1", "route", item["data"].clone());
        }
        assert_eq!(
            last_answered_model(&dir).as_deref(),
            Some("claude-haiku-4-5")
        );
    }
}

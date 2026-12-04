//! `.claude/agents/*.md` (`docs/omnix.md` 4.16): the subagent
//! types a Claude Code workspace defines, read the way Claude Code reads
//! them. Front matter `name`, `description`, `tools`, `disallowedTools`,
//! `model` and `effort`; the body is the agent's system prompt, and a file
//! without a `name` or a `description` is no agent. `spawn_agent`'s
//! `subagent_type` picks one, and the child runs on that prompt, only those
//! tools, and the route candidates the model hint names first.
//!
//! It also reads two more folders beside each
//! `.claude/agents`, as Cursor reads all three (cursor.com/docs/context/
//! subagents): `.cursor/agents/*.md`, whose `readonly: true` reads as
//! `tools: Read, Grep, Glob` and whose `is_background` is not applied, and
//! `.codex/agents`, both its Markdown files and Codex's own role files
//! (`*.toml`: `name`, `description`, `developer_instructions` as the
//! prompt, `model`, `model_reasoning_effort` as the effort; one without
//! `developer_instructions` is no type, as Codex refuses it). At each
//! level `.codex` is read first, then `.cursor`, then `.claude`, a later
//! file of the same name replacing an earlier one. Two read only types
//! ship with Omnix (`agents/` at the repository's root, `SHIPPED`):
//! `explore` on the route's cheapest candidate and `oracle`, a second
//! opinion on its dearest; any file of the same name replaces them.
//! `general-purpose` is built in; Claude Code's Explore and Plan are
//! prompts of its own, and a call naming one is refused with the list of
//! the types there are.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{ToolHandler, ToolOutcome, ToolSpec};

use super::find_git_root;
use super::permissions::{canonical, claude_name, claude_names};

/// The built in type every listing carries, as Claude Code's does: an
/// untyped child, on the session's own tools and model. A file of the same
/// name replaces it, and a call with no `subagent_type` names it.
pub const GENERAL_PURPOSE: &str = "general-purpose";

/// The built in type as an entry of its own, with no file behind it
/// (`is_builtin`), so a deny rule drops it from a listing like any other.
pub fn general_purpose() -> Agent {
    Agent {
        name: GENERAL_PURPOSE.to_string(),
        description: "General-purpose agent for research and multi-step tasks, on this \
                      session's own tools and model."
            .to_string(),
        tools: None,
        disallowed_tools: Vec::new(),
        model: None,
        effort: None,
        prompt: String::new(),
        path: PathBuf::new(),
        claude_only: Vec::new(),
        claude_fields: serde_json::Map::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    pub description: String,
    /// Claude Code tool names; `None` (no `tools` line, or `*`) inherits
    /// every tool, and an empty list (`tools: []`, a bare `tools:`) none,
    /// as Claude Code reads them. Only an `Agent` or `Task` entry gives the
    /// Agent tool (`allows`), and `Agent(a, b)` for those types alone
    /// (`spawn_types`).
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    /// `sonnet`, `opus`, `haiku`, `inherit` or a model id.
    #[serde(default)]
    pub model: Option<String>,
    /// `low`, `medium`, `high` or `max`: the child's turns run at it unless
    /// a turn names its own.
    #[serde(default)]
    pub effort: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub path: PathBuf,
    /// The front matter fields it sets that only the `claude` CLI applies
    /// (`CLAUDE_ONLY`): the own loop leaves them out, and the child's
    /// session item says so (`turn.rs`'s `agent_item`) rather than let an
    /// agent's safety hook go unfired unseen.
    #[serde(default)]
    pub claude_only: Vec<String>,
    /// Those of `claude_only` whose values an inline `--agents` definition
    /// carries (`claude_code.rs`), typed as the CLI's own schema types them:
    /// the `hooks` and `mcpServers` blocks too, as JSON (`nested_block`),
    /// server objects included. A block in YAML that reader does not take
    /// is left out (`Agent::uncarried`), so only a file the CLI reads
    /// itself applies it (`cli_reads`).
    #[serde(default)]
    pub claude_fields: serde_json::Map<String, Value>,
}

/// Claude Code agent fields Omnix's own loop does not apply: `hooks` and
/// `permissionMode` among them. `isolation: worktree` is applied on every
/// route (`tools::spawn`), so it is not one.
const CLAUDE_ONLY: [&str; 8] = [
    "hooks",
    "permissionMode",
    "maxTurns",
    "skills",
    "mcpServers",
    "memory",
    "background",
    "initialPrompt",
];

/// The read only types Omnix ships (`agents/` at the repository's root),
/// offered by default and replaced by any file of the same name.
pub const SHIPPED: [&str; 2] = [
    include_str!("../../../../agents/explore.md"),
    include_str!("../../../../agents/oracle.md"),
];

/// The model hints a shipped agent may use beside an id or an alias: the
/// route's cheapest candidate and its dearest, read against the price
/// table (`apps/omnix`'s `turn.rs`, `agent_item`).
pub const CHEAPEST: &str = "cheapest";
pub const DEAREST: &str = "dearest";

/// The agent folders of one level, read in this order, so a later file of
/// the same name replaces an earlier one and `.claude` wins.
const FOLDERS: [&str; 3] = [".codex", ".cursor", ".claude"];

/// Every agent type visible from `cwd`: user level `~/.claude/agents`, then
/// each `.claude/agents` from the git root down to `cwd`, a nearer file
/// replacing a farther one of the same `name`, as a project agent replaces
/// a user one in Claude Code. `general-purpose` first unless a file
/// replaced it, then the rest by name. A project file whose real target
/// lies outside the project, or in `~/.claude`, is skipped, as a linked
/// project CLAUDE.md or rule is (`instructions.rs`): its prompt
/// and description would reach the model. The user level folder is the
/// user's own and stays trusted. A file naming the reserved
/// `hooks::HOOK_AGENT` is left out.
pub fn discover(cwd: &Path, home: &Path) -> Vec<Agent> {
    let mut agents = walk(cwd, home, true);
    for raw in SHIPPED {
        if let Some(agent) = parse(Path::new(""), raw)
            && !agents.iter().any(|a| a.name == agent.name)
        {
            agents.push(agent);
        }
    }
    agents.sort_by(|a, b| {
        (a.name != GENERAL_PURPOSE)
            .cmp(&(b.name != GENERAL_PURPOSE))
            .then(a.name.cmp(&b.name))
    });
    // The name is reserved for an `agent` hook's own child, so no file can stand in for it.
    agents.retain(|a| a.name != super::hooks::HOOK_AGENT);
    agents
}

/// The agent file `discover` leaves out because it names the reserved
/// `hooks::HOOK_AGENT`, for the session's `settings` notice: the one the
/// walk would have taken (the nearest, as one name keeps one file), not
/// every file of that name.
pub fn reserved_files(cwd: &Path, home: &Path) -> Vec<PathBuf> {
    walk(cwd, home, true)
        .into_iter()
        .filter(|a| a.name == super::hooks::HOOK_AGENT)
        .map(|a| a.path)
        .collect()
}

/// `discover`'s walk; `trusted_only` skips a project file linked out of
/// the project or into `~/.claude`, which the claude CLI itself still
/// loads.
fn walk(cwd: &Path, home: &Path, trusted_only: bool) -> Vec<Agent> {
    let root = find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let project = root.canonicalize().ok();
    let claude = home.join(".claude").canonicalize().ok();
    let inside = |file: &Path| {
        file.canonicalize().is_ok_and(|canon| {
            project.as_ref().is_some_and(|p| canon.starts_with(p))
                && !claude.as_ref().is_some_and(|c| canon.starts_with(c))
        })
    };
    let user_dirs: Vec<PathBuf> = FOLDERS
        .iter()
        .map(|f| home.join(f).join("agents"))
        .collect();
    let levels = std::iter::once(home.to_path_buf())
        .chain(super::skills::ancestors(&root, cwd))
        .flat_map(|d| FOLDERS.map(|f| d.join(f).join("agents")));
    let mut agents: Vec<Agent> = Vec::new();
    for dir in levels {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        // Codex's own role files are TOML, and only in a `.codex` folder.
        let codex = dir.parent().and_then(|p| p.file_name()) == Some(".codex".as_ref());
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| match p.extension().and_then(|e| e.to_str()) {
                Some("md") => true,
                Some("toml") => codex,
                _ => false,
            })
            .filter(|p| !trusted_only || user_dirs.contains(&dir) || inside(p))
            .collect();
        files.sort();
        for agent in files.iter().filter_map(|f| load(f)) {
            agents.retain(|a| a.name != agent.name);
            agents.push(agent);
        }
    }
    agents.sort_by(|a, b| a.name.cmp(&b.name));
    if !agents.iter().any(|a| a.name == GENERAL_PURPOSE) {
        agents.insert(0, general_purpose());
    }
    agents
}

/// The agent file at `path`, read as `discover` reads each one: `None`
/// when it is absent or unreadable, or lacks a `name` or a `description`.
pub fn load(path: &Path) -> Option<Agent> {
    load_hashed(path).map(|(agent, _)| agent)
}

/// A Codex role file (`.codex/agents/*.toml`):
/// `name` (else the file's stem), `description`, `developer_instructions`
/// as the prompt, `model`, and `model_reasoning_effort` as the effort.
/// `None` without a description or instructions, as Codex refuses a role
/// file with no `developer_instructions`.
fn parse_codex(path: &Path, raw: &str) -> Option<Agent> {
    let table: toml::Table = raw.parse().ok()?;
    let text = |key: &str| {
        table
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let stem = || {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
    };
    Some(Agent {
        name: text("name").or_else(stem)?,
        description: text("description")?,
        tools: None,
        disallowed_tools: Vec::new(),
        model: text("model"),
        effort: text("model_reasoning_effort"),
        prompt: text("developer_instructions")?,
        path: path.to_path_buf(),
        claude_only: Vec::new(),
        claude_fields: serde_json::Map::new(),
    })
}

/// `load`, with the sha256 of the bytes the agent was read from, hex: what
/// a turn records so a later reader can tell the same file from an edit.
pub fn load_hashed(path: &Path) -> Option<(Agent, String)> {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(path).ok()?;
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let raw = String::from_utf8(bytes).ok()?;
    let agent = match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => parse_codex(path, &raw),
        _ => parse(path, &raw),
    };
    agent.map(|agent| (agent, hash))
}

fn parse(path: &Path, raw: &str) -> Option<Agent> {
    let (front, body) = super::parse_front_matter(raw);
    let text = |key: &str| front.get(key).and_then(|v| v.as_str()).map(str::to_string);
    // Split on commas outside parentheses, so `Agent(a, b)` stays one entry
    // (the inline list parser has already cut it at every comma).
    let names = |key: &str| -> Vec<String> {
        let joined = front
            .get(key)
            .map(|v| v.as_list())
            .unwrap_or_default()
            .join(",");
        let mut out = vec![String::new()];
        let mut depth = 0usize;
        for c in joined.chars() {
            match c {
                ',' if depth == 0 => out.push(String::new()),
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            if c != ',' || depth > 0 {
                out.last_mut().unwrap().push(c);
            }
        }
        out.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    // An absent key is every tool; a present one, however empty, lists
    // them, and `*` among them is every tool again (Claude Code's own
    // reading of the line).
    // Cursor's `readonly: true` with no `tools` line is the three readers.
    let readonly = front.get("readonly").and_then(|v| v.as_bool()) == Some(true);
    let tools = if !front.contains_key("tools") && readonly {
        Some(vec!["Read".into(), "Grep".into(), "Glob".into()])
    } else {
        front
            .contains_key("tools")
            .then(|| names("tools"))
            .filter(|t| !t.iter().any(|t| t == "*"))
    };
    let mut claude_fields = serde_json::Map::new();
    for key in ["permissionMode", "initialPrompt", "memory", "isolation"] {
        if let Some(v) = text(key).filter(|v| !v.is_empty()) {
            claude_fields.insert(key.into(), Value::from(v));
        }
    }
    if let Some(n) = text("maxTurns").and_then(|n| n.parse::<u64>().ok()) {
        claude_fields.insert("maxTurns".into(), Value::from(n));
    }
    if let Some(b) = front.get("background").and_then(|v| v.as_bool()) {
        claude_fields.insert("background".into(), Value::from(b));
    }
    let skills = names("skills");
    if !skills.is_empty() {
        claude_fields.insert("skills".into(), Value::from(skills));
    }
    // Server names only: a `name: {config}` entry is nested YAML.
    let servers = names("mcpServers");
    if !servers.is_empty() && !servers.iter().any(|s| s.contains(':')) {
        claude_fields.insert("mcpServers".into(), Value::from(servers));
    }
    // The nested `hooks` and `mcpServers` blocks as JSON, server objects
    // included, so an inline definition loses neither; a block this reader
    // cannot take is left out and named by `Agent::uncarried`.
    for (key, default) in [
        ("hooks", Value::Object(serde_json::Map::new())),
        ("mcpServers", Value::Array(Vec::new())),
    ] {
        if let Some(Some(value)) = nested_block(raw, key, default) {
            keep_block(&mut claude_fields, key, value);
        }
    }
    // Claude Code skips a file without both, so a README beside the
    // agents is never a type.
    let name = text("name").filter(|n| !n.is_empty())?;
    let description = text("description").filter(|d| !d.is_empty())?;
    Some(Agent {
        name,
        description,
        tools,
        disallowed_tools: names("disallowedTools"),
        model: text("model").filter(|m| !m.is_empty()),
        effort: text("effort").filter(|e| !e.is_empty()),
        prompt: body.trim().to_string(),
        path: path.to_path_buf(),
        claude_only: CLAUDE_ONLY
            .iter()
            .filter(|k| front.contains_key(**k))
            .map(|k| k.to_string())
            .collect(),
        claude_fields,
    })
}

/// Why an agent that must reach the `claude` CLI inline (`--agents`: a
/// cap over MCP tools, or a file the CLI cannot find) cannot: a `hooks` or
/// `mcpServers` block outside the YAML `nested_block` reads cannot be
/// carried there (`Agent::uncarried`), and is never dropped silently.
pub const UNCARRIED_INLINE: &str = "the agent file's hooks or mcpServers block uses YAML Omnix cannot carry inline (anchors, aliases, tags, flow maps or block scalars), and this agent must reach the claude CLI inline (a tool_scope over MCP tools, or a file the CLI cannot find); rewrite the block";

/// The JSON of the nested block under top-level `key` in the front matter
/// of `raw` (`hooks`, `mcpServers`), so an inline `--agents` definition
/// carries what the file says. `None` when the key is absent or has an
/// inline value; `Some(None)` for a block in YAML this reader does not take:
/// anchors, aliases, tags, flow maps, block scalars or tab indents. It
/// reads maps, block lists (a `- key: value` item opening a map), plain and
/// quoted scalars and flow lists of scalars; an empty block is `default`.
fn nested_block(raw: &str, key: &str, default: Value) -> Option<Option<Value>> {
    let rest = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))?;
    let header = &rest[..rest.find("\n---")?];
    let lines: Vec<&str> = header.lines().map(|l| l.trim_end_matches('\r')).collect();
    // `key:` or `key :` at column 0, the last one winning as in the
    // top-level reader.
    // The key plain or quoted (`"hooks":`), as the top-level reader takes it.
    let spellings = [key.to_string(), format!("\"{key}\""), format!("'{key}'")];
    let after_key = |l: &str| -> Option<usize> {
        spellings.iter().find_map(|k| {
            l.strip_prefix(k.as_str())
                .filter(|r| r.trim_start().starts_with(':'))
                .map(|_| k.len())
        })
    };
    let at = lines.iter().rposition(|l| after_key(l).is_some())?;
    let inline = lines[at][after_key(lines[at])?..].trim_start()[1..].trim();
    let inline = inline.split(" #").next().unwrap_or(inline).trim();
    match inline {
        "" => {}
        _ if inline.starts_with('#') => {}
        "{}" => return Some(Some(Value::Object(serde_json::Map::new()))),
        "[]" => return Some(Some(Value::Array(Vec::new()))),
        _ => return None,
    }
    let mut block: Vec<(usize, String)> = Vec::new();
    for line in &lines[at + 1..] {
        let text = line.trim_start();
        // A comment never ends the block, wherever it sits.
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        // At column 0 only a list item (one at its key's own column)
        // belongs to the block; anything else is the next key.
        if !line.starts_with([' ', '\t']) && !is_item(text) {
            break;
        }
        let indent = &line[..line.len() - text.len()];
        if indent.contains('\t') {
            return Some(None);
        }
        block.push((indent.len(), text.to_string()));
    }
    if block.is_empty() {
        return Some(Some(default));
    }
    let mut i = 0;
    let first = block[0].0;
    let value = yaml_node(&mut block, &mut i, first).ok();
    Some(value.filter(|_| i == block.len()))
}

/// Puts a parsed block into `fields`, unless it is empty and the key
/// already holds what the flat reader took (a string list of servers):
/// an empty block never replaces it.
fn keep_block(fields: &mut serde_json::Map<String, Value>, key: &str, value: Value) {
    let empty = value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty);
    if !(empty && fields.contains_key(key)) {
        fields.insert(key.into(), value);
    }
}

fn is_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

/// The node of the lines from `i` on at `indent`: a block list when its
/// first line is an item, else a map.
fn yaml_node(lines: &mut [(usize, String)], i: &mut usize, indent: usize) -> Result<Value, ()> {
    if is_item(&lines[*i].1) {
        let mut list = Vec::new();
        while *i < lines.len() && lines[*i].0 == indent && is_item(&lines[*i].1) {
            let text = lines[*i].1.clone();
            let rest = text[1..].trim_start();
            if rest.is_empty() {
                *i += 1;
                list.push(yaml_child(lines, i, indent)?);
            } else if map_entry(rest).is_some() {
                // `- key: value` opens a map at the column after the dash.
                let at = indent + (text.len() - rest.len());
                lines[*i] = (at, rest.to_string());
                list.push(yaml_node(lines, i, at)?);
            } else {
                list.push(yaml_scalar(rest)?);
                *i += 1;
            }
        }
        return Ok(Value::Array(list));
    }
    let mut map = serde_json::Map::new();
    while *i < lines.len() && lines[*i].0 == indent && !is_item(&lines[*i].1) {
        let (key, value) = map_entry(&lines[*i].1).ok_or(())?;
        *i += 1;
        let value = if value.is_empty() {
            match lines.get(*i) {
                // A list may sit at its key's own column.
                Some((d, t)) if *d == indent && is_item(t) => yaml_node(lines, i, indent)?,
                _ => yaml_child(lines, i, indent)?,
            }
        } else {
            yaml_scalar(&value)?
        };
        map.insert(key, value);
    }
    Ok(Value::Object(map))
}

/// The node indented under the line before `i`, or null when none is.
fn yaml_child(lines: &mut [(usize, String)], i: &mut usize, indent: usize) -> Result<Value, ()> {
    match lines.get(*i) {
        Some((d, _)) if *d > indent => {
            let d = *d;
            yaml_node(lines, i, d)
        }
        _ => Ok(Value::Null),
    }
}

/// `key: value` (the key plain or quoted) as the key and the value's text,
/// empty for a block that follows.
fn map_entry(text: &str) -> Option<(String, String)> {
    let (key, rest) = if text.starts_with(['"', '\'']) {
        let end = super::quote_close(text, 0)?;
        (
            yaml_scalar(&text[..=end]).ok()?.as_str()?.to_string(),
            &text[end + 1..],
        )
    } else {
        let colon = text
            .char_indices()
            .find(|(n, c)| {
                *c == ':'
                    && text[n + 1..]
                        .chars()
                        .next()
                        .is_none_or(|c| c == ' ' || c == '\t')
            })?
            .0;
        (text[..colon].trim().to_string(), &text[colon..])
    };
    let value = rest.trim_start().strip_prefix(':')?.trim();
    let value = if value.starts_with('#') { "" } else { value };
    (!key.is_empty()).then(|| (key, value.to_string()))
}

/// A scalar or a flow list of scalars; anchors, aliases, tags, flow maps
/// and block scalars are refused.
fn yaml_scalar(text: &str) -> Result<Value, ()> {
    // One quote-aware comment cut, as the top-level reader's.
    let text = super::cut_comment(text.trim());
    if text.starts_with(['&', '*', '!', '|', '>', '{']) {
        return Err(());
    }
    // A quoted scalar ends at its closing quote, a comment allowed after.
    let rest_is_comment = |rest: &str| {
        let rest = rest.trim();
        rest.is_empty() || rest.starts_with('#')
    };
    // A quoted scalar's span, escapes and opening as `cut_comment` reads
    // them; a double quoted one decoded as the top-level reader's.
    if text.starts_with(['"', '\'']) {
        let end = super::quote_close(text, 0).ok_or(())?;
        if !rest_is_comment(&text[end + 1..]) {
            return Err(());
        }
        let inner = &text[1..end];
        return match text.starts_with('"') {
            true => match super::unescape_double(inner) {
                (text, true) => Ok(Value::String(text)),
                (_, false) => Err(()),
            },
            false => Ok(Value::String(inner.replace("''", "'"))),
        };
    }
    if let Some(inner) = text.strip_prefix('[') {
        let inner = inner.strip_suffix(']').ok_or(())?;
        let items = super::split_flow(inner);
        // A nested flow list or map cannot be carried.
        if items.iter().any(|t| t.trim_start().starts_with(['[', '{'])) {
            return Err(());
        }
        return items
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| yaml_scalar(t))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array);
    }
    // `cut_comment` above already ended a plain scalar at its comment.
    Ok(match text {
        "" | "null" | "~" => Value::Null,
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => text
            .parse::<i64>()
            .map(Value::from)
            .ok()
            .or_else(|| {
                text.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && text.contains(|c: char| c.is_ascii_digit()))
                    .map(Value::from)
            })
            .unwrap_or_else(|| Value::String(text.to_string())),
    })
}

/// Whether the `claude` CLI, run in `cwd`, reads this very file itself: it
/// looks in `~/.claude/agents` and in each `.claude/agents` from `cwd` up
/// to the git root, a nearer file of the same name winning, linked or not
/// (`discover` skips a linked project file the CLI still loads). Such a
/// file needs only `--agent <name>`, and every field it sets applies; any
/// other goes over inline, without the nested fields `claude_fields` leaves
/// out, and an inline definition outranks the CLI's project files.
pub fn cli_reads(agent: &Agent, cwd: &Path, home: &Path) -> bool {
    !agent.is_builtin()
        && walk(cwd, home, false)
            .iter()
            .any(|a| a.name == agent.name && a.path == agent.path)
}

/// The part of `spawn_agent`'s description that names the types, for the
/// loop's own tool and the MCP bridge's alike, each on the line Claude
/// Code's Agent tool gives it: `- <name>: <description> (Tools: <tools>)`.
pub fn types_text(agents: &[Agent]) -> String {
    let listing = agents
        .iter()
        .map(|a| {
            let tools = match &a.tools {
                Some(list) => {
                    let kept: Vec<&str> = list
                        .iter()
                        .filter(|t| !a.disallowed_tools.contains(t))
                        .map(String::as_str)
                        .collect();
                    if kept.is_empty() {
                        "None".to_string()
                    } else {
                        kept.join(", ")
                    }
                }
                None if a.disallowed_tools.is_empty() => "*".to_string(),
                None => format!("All tools except {}", a.disallowed_tools.join(", ")),
            };
            format!("- {}: {} (Tools: {tools})", a.name, a.description)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let untyped = if agents.iter().any(|a| a.name == GENERAL_PURPOSE) {
        format!("; leave it out for {GENERAL_PURPOSE}")
    } else {
        String::new()
    };
    format!("{TYPES_HEAD}\n{listing}\n\nPass `subagent_type` to pick one{untyped}.")
}

const TYPES_HEAD: &str = "Available agent types and the tools they have access to:";

/// `types` less any the agent's `Agent(a, b)` entry leaves out
/// (`Agent::spawn_types`): the one list a session's `spawn_agent` offers
/// and resolves against, handed to `SpawnTools` and `Narrowed` alike, so a
/// hook's `updatedInput` cannot name a type the cut left out.
pub fn spawnable(mut types: Vec<Agent>, agent: Option<&Agent>) -> Vec<Agent> {
    if let Some(allowed) = agent.and_then(Agent::spawn_types) {
        types.retain(|t| allowed.contains(&t.name));
    }
    types
}

/// The type a `spawn_agent` call names among `agents`: its `subagent_type`,
/// or `general-purpose` when it has none, as Claude Code reads an untyped
/// Agent call. `Ok(None)` is the built in type (an untyped child); a name
/// not listed, a denied `general-purpose` included, is Claude Code's
/// refusal.
pub fn resolve<'a>(agents: &'a [Agent], args: &Value) -> Result<Option<&'a Agent>, String> {
    let wanted = args
        .get("subagent_type")
        .and_then(Value::as_str)
        .unwrap_or(GENERAL_PURPOSE);
    match agents.iter().find(|a| a.name == wanted) {
        Some(a) if a.is_builtin() => Ok(None),
        Some(a) => Ok(Some(a)),
        None => Err(format!(
            "Agent type '{wanted}' not found. Available agents: {}",
            agents
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Whether a tool list names this Omnix tool: a Claude Code name through
/// the shared table (`Read` is `read_file`), an Omnix name as itself, `*`
/// everything, `Skill` both skill tools, and `mcp__<server>` or
/// `mcp__<server>__*` every tool of that server and no other's. An Omnix
/// tool reads the same with or without the `mcp__omnix__` the CLI sees it
/// under, so a plugin tool named either way survives a cut on either
/// route. A `Tool(specifier)` entry names its tool; `Agent(a, b)` also
/// narrows which types it spawns (`Agent::spawn_types`).
fn names_tool(list: &[String], omnix_name: &str) -> bool {
    list.iter().any(|entry| {
        let tool = entry_tool(entry);
        tool == "*"
            || canonical(tool) == omnix_name
            || canonical(bare(tool)) == bare(omnix_name)
            || (tool == "Skill" && matches!(omnix_name, "skills_list" | "skill_view"))
            || mcp_server(tool).is_some_and(|server| {
                omnix_name
                    .strip_prefix("mcp__")
                    .and_then(|rest| rest.strip_prefix(server))
                    .is_some_and(|rest| rest.starts_with("__"))
            })
    })
}

/// An Omnix tool's own name, without the `mcp__omnix__` the claude CLI
/// reaches it under (`mcp__omnix__hello_echo` is `hello_echo`).
fn bare(name: &str) -> &str {
    name.strip_prefix("mcp__omnix__").unwrap_or(name)
}

/// The MCP server any `mcp__` entry belongs to, whole-server or one tool:
/// `github` for `mcp__github`, `mcp__github__*` and `mcp__github__search`.
fn mcp_server_of(entry: &str) -> Option<&str> {
    let rest = entry_tool(entry).strip_prefix("mcp__")?;
    let server = rest.split("__").next()?;
    (!server.is_empty()).then_some(server)
}

/// The server names an `mcpServers` value gives: a string entry, the
/// single key of an object entry (`- custom: {command: x}`), or each key of
/// a map of servers.
fn server_names(servers: Option<&Value>) -> Vec<String> {
    match servers {
        Some(Value::Array(list)) => list
            .iter()
            .flat_map(|entry| match entry {
                Value::String(name) => vec![name.clone()],
                Value::Object(map) => map.keys().cloned().collect(),
                _ => Vec::new(),
            })
            .collect(),
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

/// Whether a tool list keeps any MCP server's tool but Omnix's own bridge:
/// a cap with none limits the `claude` CLI to the bridge
/// (`--strict-mcp-config`).
pub fn keeps_an_mcp_server(list: &[String]) -> bool {
    list.iter()
        .any(|e| mcp_server_of(e).is_some_and(|server| server != "omnix"))
}

/// A `tools` entry as the `claude` CLI names it, for an inline `--agents`
/// definition: an Omnix spelling as its Claude Code name (`read_file` as
/// `Read`), an Omnix or plugin tool with no Claude Code name as the bridge
/// serves it (`hello_echo` as `mcp__omnix__hello_echo`), and a Claude Code
/// name, an MCP entry or `*` as itself; a specifier is kept.
pub fn cli_entry(entry: &str) -> String {
    let (tool, spec) = match entry.split_once('(') {
        Some((tool, spec)) => (tool.trim(), format!("({spec}")),
        None => (entry.trim(), String::new()),
    };
    let name = if tool == "*" || tool.starts_with("mcp__") {
        tool.to_string()
    } else if claude_name(tool) != tool {
        claude_name(tool).to_string()
    } else if tool.starts_with(|c: char| c.is_ascii_uppercase()) {
        tool.to_string()
    } else {
        format!("mcp__omnix__{tool}")
    };
    format!("{name}{spec}")
}

/// A `disallowedTools` entry as the `claude` CLI names it: an Omnix
/// spelling several Claude Code names map onto is every one of them
/// (`apply_patch` as `Edit`, `Write` and `MultiEdit`, `run_command` as
/// `Bash` and `PowerShell`), so a refusal never leaves one open; any other
/// entry as `cli_entry` names it.
pub fn cli_disallowed_entries(entry: &str) -> Vec<String> {
    let (tool, spec) = match entry.split_once('(') {
        Some((tool, spec)) => (tool.trim(), format!("({spec}")),
        None => (entry.trim(), String::new()),
    };
    // Every CLI tool an Omnix one stands for: the shared table's names, and
    // the CLI tools the table leaves out because they reach no other Omnix
    // tool (`NotebookEdit` edits as `apply_patch` does, `Skill` runs a
    // skill); a bridge spelling (`mcp__omnix__run_command`) is the Omnix
    // name it carries, and is refused as itself too.
    let omnix = bare(tool);
    let extra: &[&str] = match omnix {
        "apply_patch" => &["NotebookEdit"],
        "skills_list" | "skill_view" => &["Skill"],
        _ => &[],
    };
    let mut out: Vec<String> = claude_names(omnix)
        .iter()
        .chain(extra)
        .map(|name| format!("{name}{spec}"))
        .collect();
    let own = cli_entry(entry);
    if !out.contains(&own) {
        out.push(own);
    }
    out
}

/// Why an agent file that names an MCP server `omnix` is refused: it would
/// shadow Omnix's own bridge in the `claude` CLI.
pub const OMNIX_SERVER: &str = "the agent file names an MCP server omnix, which would shadow Omnix's own bridge; rename that server";

/// The server a whole-server entry names: `github` for `mcp__github` or
/// `mcp__github__*`; `None` for one tool (`mcp__github__search`) or any
/// other entry.
fn mcp_server(tool: &str) -> Option<&str> {
    let rest = tool.strip_prefix("mcp__")?;
    let server = rest.strip_suffix("__*").unwrap_or(rest);
    (!server.is_empty() && !server.contains("__")).then_some(server)
}

/// Whether `list` keeps what `entry` names, for `Agent::scoped`: an entry
/// for the same tool (`Read` and `read_file` alike, `Agent` and `Task`
/// alike, never `Write` and `Edit`) with no specifier or the same one, a whole-server entry for one
/// of that server's tools, or `*`. A whole-server entry is kept only by a
/// whole-server entry, so one server's single tool never widens to all.
fn keeps(list: &[String], entry: &str) -> bool {
    let (tool, spec) = entry.split_once('(').unwrap_or((entry, ""));
    let tool = bare(tool.trim());
    // Exact names, so `Write` never keeps `Edit` through their shared
    // `apply_patch`: only a name and its own Omnix spelling, or `Agent`
    // and `Task`, count as one.
    let same = |t: &str| {
        let t = bare(t);
        t == tool
            || canonical(t) == tool
            || canonical(tool) == t
            || (matches!(t, "Agent" | "Task") && matches!(tool, "Agent" | "Task"))
    };
    list.iter().any(|other| {
        let (o_tool, o_spec) = other.split_once('(').unwrap_or((other, ""));
        let o_tool = o_tool.trim();
        o_tool == "*"
            || (same(o_tool) && (o_spec.is_empty() || o_spec.trim() == spec.trim()))
            || match (mcp_server(o_tool), mcp_server(tool)) {
                (Some(server), Some(own)) => server == own,
                (Some(server), None) => names_tool(&[format!("mcp__{server}")], tool),
                _ => false,
            }
    })
}

/// Whether an `apply_patch` call's patch deletes or moves a file.
fn removes_a_file(args: &Value) -> bool {
    args.get("patch").and_then(Value::as_str).is_some_and(|p| {
        p.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("*** Delete File:") || l.starts_with("*** Move to:")
        })
    })
}

/// The tool a `tools` entry names, without its `(specifier)`.
fn entry_tool(entry: &str) -> &str {
    entry.split('(').next().unwrap_or_default().trim()
}

/// The tools that go wherever `spawn_agent` goes: the ops on a child and
/// the fork.
fn beside_spawn(omnix_name: &str) -> bool {
    crate::tools::spawn::CHILD_OPS.contains(&omnix_name) || omnix_name == crate::tools::spawn::FORK
}

/// A call's input as `resolve` reads it: a fork's without its
/// `subagent_type`, since a fork child is `general-purpose` whatever its
/// input says.
fn fork_free(name: &str, args: &Value) -> Value {
    let mut args = args.clone();
    if name == crate::tools::spawn::FORK
        && let Some(o) = args.as_object_mut()
    {
        o.remove("subagent_type");
    }
    args
}

impl Agent {
    /// The built in `general-purpose`, which no file defines.
    pub fn is_builtin(&self) -> bool {
        self.name == GENERAL_PURPOSE && self.path.as_os_str().is_empty()
    }

    /// Whether the agent may use `omnix_name`: on its `tools` list when it
    /// has one, and never on its `disallowedTools`. `spawn_agent` takes an
    /// `Agent` or `Task` entry by name, never a missing line or `*`: a
    /// Claude Code subagent spawns no subagent of its own, and an agent is
    /// what a child session runs as (`general-purpose` for an untyped one).
    /// `agent_wait`, `agent_send` and `agent_stop` go wherever
    /// `spawn_agent` goes (`tools::spawn::CHILD_OPS`), and so does
    /// `agent_fork` (`tools::spawn::FORK`).
    pub fn allows(&self, omnix_name: &str) -> bool {
        let omnix_name = match beside_spawn(omnix_name) {
            true => "spawn_agent",
            false => omnix_name,
        };
        let listed = match &self.tools {
            Some(list) if omnix_name == "spawn_agent" => list
                .iter()
                .any(|e| matches!(entry_tool(e), "Agent" | "Task")),
            Some(list) => names_tool(list, omnix_name),
            None => omnix_name != "spawn_agent",
        };
        listed && !names_tool(&self.disallowed_tools, omnix_name)
    }

    /// `allows` under the main-thread rule, the one Claude Code applies to
    /// an agent run as the conversation itself (`claude --agent`, the
    /// `agent` setting): no `tools` line keeps every tool, `spawn_agent`
    /// included, while a `tools` line offers `spawn_agent` only when it
    /// names `Agent` or `Task`, as for a subagent.
    pub fn allows_main(&self, omnix_name: &str) -> bool {
        match self.tools {
            None if beside_spawn(omnix_name) => !names_tool(&self.disallowed_tools, "spawn_agent"),
            None => !names_tool(&self.disallowed_tools, omnix_name),
            Some(_) => self.allows(omnix_name),
        }
    }

    /// Whether its `mcpServers` names a server `omnix`, which would shadow
    /// Omnix's own bridge in the CLI (`OMNIX_SERVER`).
    pub fn names_omnix_server(&self) -> bool {
        server_names(self.claude_fields.get("mcpServers"))
            .iter()
            .any(|s| s == "omnix")
    }

    /// The nested blocks it sets (`hooks`, `mcpServers`) that an inline
    /// `--agents` definition cannot carry, their YAML outside what
    /// `nested_block` reads (`UNCARRIED_INLINE`).
    pub fn uncarried(&self) -> Vec<&'static str> {
        ["hooks", "mcpServers"]
            .into_iter()
            .filter(|k| {
                self.claude_only.iter().any(|c| c == k) && !self.claude_fields.contains_key(*k)
            })
            .collect()
    }

    /// `allows` (a child's rule) or `allows_main` (an agent session's) for
    /// a tool named as the `claude` CLI names it (`Bash`,
    /// `mcp__github__search`), its Omnix spelling found through the shared
    /// table: the second gate a CLI's permission request meets.
    pub fn allows_tool(&self, name: &str, main_thread: bool) -> bool {
        let name = canonical(name);
        match main_thread {
            true => self.allows_main(name),
            false => self.allows(name),
        }
    }

    /// This agent with its `tools` cut to what `scope` also keeps (a
    /// session's `tool_scope`): an entry of either list stays only when
    /// the other keeps its tool (`keeps`), and `None` on either side keeps
    /// whatever the other does, as does a scope holding `*`. Where an
    /// entry and its Omnix spelling both survive, the Claude Code one is
    /// kept, so `apply_patch` never widens `Write` to `Edit`.
    /// `disallowedTools` is left as it is.
    pub fn scoped(mut self, scope: Option<&[String]>) -> Agent {
        let Some(scope) = scope.filter(|s| !s.iter().any(|e| e.trim() == "*")) else {
            return self;
        };
        // Every MCP server the file names (its `tools` or `mcpServers`) and
        // the scope names no tool of goes to `disallowedTools` whole, so a
        // CLI reading the file's own uncapped line is cut too. The Omnix
        // bridge is never cut here: its tools meet Omnix's own gate.
        let named: Vec<String> = self
            .tools
            .iter()
            .flatten()
            .filter_map(|e| mcp_server_of(e))
            .map(str::to_string)
            .chain(server_names(self.claude_fields.get("mcpServers")))
            .collect();
        for server in named {
            let refused = server != "omnix"
                && !scope
                    .iter()
                    .any(|e| mcp_server_of(e) == Some(server.as_str()));
            let entry = format!("mcp__{server}");
            if refused && !self.disallowed_tools.contains(&entry) {
                self.disallowed_tools.push(entry);
            }
        }
        self.tools = Some(match self.tools.take() {
            None => scope.to_vec(),
            Some(own) => {
                let mut kept: Vec<String> =
                    own.iter().filter(|e| keeps(scope, e)).cloned().collect();
                for entry in scope {
                    if keeps(&own, entry) && !kept.contains(entry) {
                        kept.push(entry.clone());
                    }
                }
                let narrower: Vec<String> = kept.clone();
                kept.retain(|e| {
                    let t = entry_tool(e);
                    claude_name(t) == t
                        || !narrower.iter().any(|k| {
                            let k = entry_tool(k);
                            k != t && canonical(k) == t
                        })
                });
                kept
            }
        });
        self
    }

    /// The Claude Code built-in tools its `tools` list keeps, as the
    /// `claude` CLI's `--tools` takes them: each entry's tool without its
    /// specifier, an Omnix spelling (`read_file`) as its Claude Code one,
    /// each once. MCP and plugin tools are no built-in and are left out;
    /// the CLI cuts them by the file's own `tools` line, and Omnix's own
    /// gate cuts a call that reaches it. `None` without a `tools` list.
    pub fn cli_tools(&self) -> Option<Vec<String>> {
        let list = self.tools.as_ref()?;
        let mut out: Vec<String> = Vec::new();
        for entry in list {
            let name = claude_name(entry_tool(entry));
            if name.starts_with(|c: char| c.is_ascii_uppercase()) && !out.iter().any(|o| o == name)
            {
                out.push(name.to_string());
            }
        }
        Some(out)
    }

    /// Whether it edits files as Claude Code's Edit does: no `tools` line
    /// (a `*` entry reads as none, `load`), or an `Edit`, `MultiEdit` or
    /// `apply_patch` entry. `Write` alone
    /// reaches `apply_patch` too, but Claude Code's Write only writes a
    /// file whole, so `Narrowed` refuses such an agent a patch that deletes
    /// or moves one.
    fn edits(&self) -> bool {
        self.tools.as_ref().is_none_or(|list| {
            list.iter()
                .any(|e| matches!(entry_tool(e), "Edit" | "MultiEdit" | "apply_patch"))
        })
    }

    /// The types its `spawn_agent` may name, from `Agent(a, b)` or
    /// `Task(a, b)` entries in `tools`, as Claude Code turns them into its
    /// allowed agent types; `None` when a bare `Agent` leaves every type
    /// open, or when no entry names the tool (`allows` then refuses
    /// `spawn_agent` itself).
    pub fn spawn_types(&self) -> Option<Vec<String>> {
        let list = self.tools.as_ref()?;
        let mut types: Option<Vec<String>> = None;
        for entry in list {
            let (tool, spec) = entry.split_once('(').unwrap_or((entry, ""));
            if !matches!(tool.trim(), "Agent" | "Task") {
                continue;
            }
            let spec = spec.trim().trim_end_matches(')').trim();
            if spec.is_empty() {
                return None;
            }
            types.get_or_insert_with(Vec::new).extend(
                spec.split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string),
            );
        }
        types
    }
}

/// What a model hint picks among a route's candidates (their model ids, the
/// default first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPick {
    /// No hint: the route default.
    Default,
    Candidate(String),
    /// A Claude alias or id no candidate carries, on a route holding a
    /// `claude_code` candidate: that candidate runs it as its model, and
    /// the CLI resolves the alias itself, as Claude Code runs an `opus`
    /// agent on the same subscription.
    Cli(String),
    /// A hint no candidate carries: the route default, with a note.
    Unmatched(String),
}

/// A model id matches exactly; an alias (`haiku`) takes the first candidate
/// whose id contains it, ignoring case. `inherit` takes `parent`, the
/// caller's own model, when the route carries it. With `cli` (the route
/// holds a `claude_code` candidate), a Claude model no candidate carries
/// (`claude_model`) is `Cli` rather than `Unmatched`, and an `inherit`
/// parent that ran on one is too.
pub fn pick_model(
    hint: Option<&str>,
    candidates: &[String],
    parent: Option<&str>,
    cli: bool,
) -> ModelPick {
    let Some(hint) = hint.map(str::trim).filter(|h| !h.is_empty()) else {
        return ModelPick::Default;
    };
    if hint == "inherit" {
        return match parent {
            Some(p) if candidates.iter().any(|c| c == p) => ModelPick::Candidate(p.to_string()),
            Some(p) if cli && claude_model(p) => ModelPick::Cli(p.to_string()),
            _ => ModelPick::Default,
        };
    }
    let lower = hint.to_lowercase();
    candidates
        .iter()
        .find(|c| *c == hint)
        .or_else(|| {
            candidates
                .iter()
                .find(|c| c.to_lowercase().contains(&lower))
        })
        .map_or_else(
            || {
                if cli && claude_model(hint) {
                    ModelPick::Cli(hint.to_string())
                } else {
                    ModelPick::Unmatched(hint.to_string())
                }
            },
            |c| ModelPick::Candidate(c.clone()),
        )
}

/// Whether the `claude` CLI takes `model` for `--model`: one of the aliases
/// an agent file's `model` line names (`opus`, `sonnet`, `haiku`) or a
/// `claude-*` id.
pub fn claude_model(model: &str) -> bool {
    matches!(model, "opus" | "sonnet" | "haiku") || model.starts_with("claude-")
}

/// A session's tools cut to its agent's: specs it may not use are absent,
/// and a call to one is refused (`None` passes every tool through). A
/// `spawn_agent` naming a type not among `types` (`spawnable`, already cut
/// to the agent's `Agent(a, b)`) is refused here too. Meant as the outermost
/// layer, so a call refused here never reaches a hook or an approval card:
/// Claude Code checks both before it asks.
pub struct Narrowed<H: ToolHandler> {
    inner: H,
    agent: Option<Agent>,
    /// The session's `spawnable` list, the one its `SpawnTools` lists.
    types: Vec<Agent>,
    /// Whether `agent` is the session's own main thread (`allows_main`)
    /// rather than a child's type (`allows`).
    main_thread: bool,
}

impl<H: ToolHandler> Narrowed<H> {
    pub fn new(inner: H, agent: Option<Agent>, types: Vec<Agent>) -> Narrowed<H> {
        Narrowed {
            inner,
            agent,
            types,
            main_thread: false,
        }
    }

    /// This cut under the main-thread rule when `on` (`Agent::allows_main`).
    pub fn main_thread(mut self, on: bool) -> Narrowed<H> {
        self.main_thread = on;
        self
    }

    fn allows(&self, name: &str) -> bool {
        self.agent.as_ref().is_none_or(|a| match self.main_thread {
            true => a.allows_main(name),
            false => a.allows(name),
        })
    }
}

impl<H: ToolHandler> ToolHandler for Narrowed<H> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner
            .specs()
            .into_iter()
            .filter(|s| self.allows(&s.name))
            .collect()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        match &self.agent {
            Some(agent) if !self.allows(name) => ToolOutcome::Denied(format!(
                "`{name}` is not one of agent `{}`'s tools",
                agent.name
            )),
            Some(agent) if name == "apply_patch" && !agent.edits() && removes_a_file(args) => {
                ToolOutcome::Denied(format!(
                    "agent `{}` may write files but not delete or move them: its tools name Write, not Edit",
                    agent.name
                ))
            }
            // A fork child runs untyped, so it needs `general-purpose`
            // listed as an untyped spawn does.
            _ if name == "spawn_agent" || name == crate::tools::spawn::FORK => {
                match resolve(&self.types, &fork_free(name, args)) {
                    Ok(_) => self.inner.call(name, args),
                    Err(reason) => ToolOutcome::Denied(reason),
                }
            }
            _ => self.inner.call(name, args),
        }
    }

    fn reminders(&self) -> Vec<String> {
        self.inner.reminders()
    }

    fn compacted(&self) -> Vec<String> {
        self.inner.compacted()
    }

    fn hooks(&self) -> Option<&super::hooks::Runner> {
        self.inner.hooks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &Path, file: &str, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(file), text).unwrap();
    }

    #[test]
    fn a_project_agent_replaces_a_user_one_and_a_file_without_name_or_description_is_skipped() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &home.path().join(".claude/agents"),
            "a.md",
            "---\nname: shared\ndescription: user\n---\nUSER",
        );
        write(
            &home.path().join(".claude/agents"),
            "b.md",
            "---\nname: only-user\ndescription: u\n---\nU",
        );
        write(
            &cwd.path().join(".claude/agents"),
            "x.md",
            "---\nname: shared\ndescription: project\ntools: Read, Bash\nmodel: haiku\neffort: medium\npermissionMode: plan\n---\nPROJECT\n",
        );
        // Neither is a type: Claude Code wants a `name` and a `description`.
        write(
            &cwd.path().join(".claude/agents"),
            "README.md",
            "# Agents\nThese files define subagents.",
        );
        write(
            &cwd.path().join(".claude/agents"),
            "nameless.md",
            "---\ndescription: no name\n---\nX",
        );
        let agents = discover(cwd.path(), home.path());
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        // The two shipped read only types sit beside the files'.
        assert_eq!(
            names,
            [
                "general-purpose",
                "explore",
                "only-user",
                "oracle",
                "shared"
            ]
        );
        let shared = &agents[4];
        assert_eq!(shared.prompt, "PROJECT");
        assert_eq!(
            shared.tools,
            Some(vec!["Read".to_string(), "Bash".to_string()])
        );
        assert_eq!(shared.model.as_deref(), Some("haiku"));
        assert_eq!(shared.effort.as_deref(), Some("medium"));
        assert_eq!(shared.claude_only, ["permissionMode"]);
        assert_eq!(shared.claude_fields["permissionMode"], "plan");
    }

    /// A `tools` line that is there but empty grants no tool, as Claude
    /// Code reads `tools: []` or a bare `tools:`; only a missing line (or
    /// `*`) grants every tool.
    #[test]
    fn an_empty_tools_line_grants_no_tool_and_a_missing_one_every_tool() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dir = cwd.path().join(".claude/agents");
        write(
            &dir,
            "a.md",
            "---\nname: brackets\ndescription: d\ntools: []\n---\nP",
        );
        write(
            &dir,
            "b.md",
            "---\nname: bare\ndescription: d\ntools:\n---\nP",
        );
        write(
            &dir,
            "c.md",
            "---\nname: star\ndescription: d\ntools: \"*\"\n---\nP",
        );
        write(&dir, "d.md", "---\nname: absent\ndescription: d\n---\nP");
        let agents = discover(cwd.path(), home.path());
        let by = |n: &str| agents.iter().find(|a| a.name == n).unwrap();
        for name in ["brackets", "bare"] {
            let a = by(name);
            assert_eq!(a.tools, Some(vec![]), "{name}");
            assert!(!a.allows("read_file"), "{name}");
            assert!(!a.allows("spawn_agent"), "{name}");
        }
        for name in ["star", "absent"] {
            assert_eq!(by(name).tools, None, "{name}");
            assert!(by(name).allows("read_file"), "{name}");
        }
        let text = types_text(&agents);
        assert!(text.contains("- bare: d (Tools: None)"), "{text}");
        assert!(text.contains("- absent: d (Tools: *)"), "{text}");
    }

    /// The claude only fields an inline `--agents` definition can carry
    /// are kept typed; `hooks` is nested and is only named.
    #[test]
    fn claude_only_fields_are_named_and_the_flat_ones_kept() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &cwd.path().join(".claude/agents"),
            "a.md",
            "---\nname: iso\ndescription: d\nisolation: worktree\nbackground: true\nmaxTurns: 7\nmemory: project\ninitialPrompt: go\nskills: a, b\nmcpServers: [github]\nhooks:\n---\nP",
        );
        let agent = discover(cwd.path(), home.path())
            .into_iter()
            .find(|a| a.name == "iso")
            .unwrap();
        let mut named = agent.claude_only.clone();
        named.sort();
        assert_eq!(
            named,
            [
                "background",
                "hooks",
                "initialPrompt",
                "maxTurns",
                "mcpServers",
                "memory",
                "skills"
            ]
        );
        assert_eq!(
            Value::Object(agent.claude_fields),
            json!({"isolation": "worktree", "background": true, "maxTurns": 7, "memory": "project",
                   "initialPrompt": "go", "skills": ["a", "b"], "mcpServers": ["github"],
                   "hooks": {}})
        );
    }

    /// `.cursor/agents` and `.codex/agents`
    /// (Markdown, and Codex's own TOML role files) are read beside
    /// `.claude/agents`, `.claude` winning a name at one level; Cursor's
    /// `readonly` is the three readers, and a Codex role file without
    /// `developer_instructions` is no type.
    #[test]
    fn cursor_and_codex_agent_folders_are_read_beside_claude_ones() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let at = |folder: &str| cwd.path().join(folder).join("agents");
        write(
            &at(".cursor"),
            "look.md",
            "---\nname: looker\ndescription: looks\nreadonly: true\nis_background: true\n---\nLOOK",
        );
        write(
            &at(".cursor"),
            "shared.md",
            "---\nname: shared\ndescription: cursor\n---\nCURSOR",
        );
        write(
            &at(".claude"),
            "shared.md",
            "---\nname: shared\ndescription: claude\n---\nCLAUDE",
        );
        write(
            &at(".codex"),
            "reviewer.toml",
            "name = \"codex-reviewer\"\ndescription = \"Reviews\"\ndeveloper_instructions = \"REVIEW CAREFULLY\"\nmodel = \"gpt-6-astra\"\nmodel_reasoning_effort = \"high\"\n",
        );
        write(
            &at(".codex"),
            "researcher.toml",
            "name = \"researcher\"\ndescription = \"no instructions\"\n",
        );
        write(
            &at(".codex"),
            "md.md",
            "---\nname: codex-md\ndescription: markdown in codex\n---\nMD",
        );
        write(
            &at(".cursor"),
            "ignored.toml",
            "name = \"cursor-toml\"\ndescription = \"d\"\ndeveloper_instructions = \"x\"\n",
        );
        let agents = discover(cwd.path(), home.path());
        let find = |n: &str| agents.iter().find(|a| a.name == n);
        assert_eq!(
            find("looker").unwrap().tools,
            Some(vec![
                "Read".to_string(),
                "Grep".to_string(),
                "Glob".to_string()
            ])
        );
        assert_eq!(find("shared").unwrap().prompt, "CLAUDE");
        let codex = find("codex-reviewer").unwrap();
        assert_eq!(codex.prompt, "REVIEW CAREFULLY");
        assert_eq!(codex.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(codex.effort.as_deref(), Some("high"));
        assert!(find("codex-md").is_some());
        assert!(find("researcher").is_none());
        assert!(find("cursor-toml").is_none());
    }

    /// `explore` and `oracle` ship read only on
    /// the cheapest and the dearest candidate, and a file of the same name
    /// replaces either.
    #[test]
    fn the_shipped_explore_and_oracle_are_offered_and_a_file_replaces_them() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let agents = discover(cwd.path(), home.path());
        let readers = Some(vec![
            "Read".to_string(),
            "Grep".to_string(),
            "Glob".to_string(),
        ]);
        let explore = agents.iter().find(|a| a.name == "explore").unwrap();
        assert_eq!(explore.tools, readers);
        assert_eq!(explore.model.as_deref(), Some(CHEAPEST));
        let oracle = agents.iter().find(|a| a.name == "oracle").unwrap();
        assert_eq!(oracle.tools, readers);
        assert_eq!(oracle.model.as_deref(), Some(DEAREST));
        assert!(oracle.prompt.contains("Verdict:"));
        assert!(!explore.allows("apply_patch") && !explore.allows("run_command"));
        assert!(!cli_reads(explore, cwd.path(), home.path()));
        write(
            &cwd.path().join(".claude/agents"),
            "explore.md",
            "---\nname: explore\ndescription: mine\n---\nMINE",
        );
        let agents = discover(cwd.path(), home.path());
        let explore = agents.iter().find(|a| a.name == "explore").unwrap();
        assert_eq!(explore.prompt, "MINE");
        assert_eq!(agents.iter().filter(|a| a.name == "explore").count(), 1);
    }

    /// The CLI reads a file from `~/.claude/agents` or a `.claude/agents`
    /// between the cwd and the git root itself, unless a nearer one of the
    /// same name hides it; a file elsewhere it never sees.
    #[test]
    fn the_cli_reads_a_user_or_ancestor_file_but_not_one_elsewhere() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(project.path().join(".git")).unwrap();
        let sub = project.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        write(
            &home.path().join(".claude/agents"),
            "u.md",
            "---\nname: user\ndescription: d\n---\nP",
        );
        write(
            &project.path().join(".claude/agents"),
            "r.md",
            "---\nname: root\ndescription: d\n---\nP",
        );
        let agents = discover(&sub, home.path());
        let by = |n: &str| agents.iter().find(|a| a.name == n).unwrap().clone();
        assert!(cli_reads(&by("user"), &sub, home.path()));
        assert!(cli_reads(&by("root"), &sub, home.path()));
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(!cli_reads(&by("root"), elsewhere.path(), home.path()));
        assert!(cli_reads(&by("user"), elsewhere.path(), home.path()));
        // A nearer file of the same name hides the user one.
        write(
            &sub.join(".claude/agents"),
            "u.md",
            "---\nname: user\ndescription: near\n---\nP",
        );
        assert!(!cli_reads(&by("user"), &sub, home.path()));
        assert!(!cli_reads(&general_purpose(), &sub, home.path()));
    }

    #[test]
    fn the_listing_leads_with_general_purpose_and_names_each_types_tools() {
        let agents = vec![
            general_purpose(),
            Agent {
                name: "reviewer".into(),
                description: "Reviews diffs".into(),
                tools: Some(vec!["Read".into(), "Grep".into()]),
                disallowed_tools: vec![],
                model: None,
                effort: None,
                prompt: String::new(),
                path: PathBuf::from("reviewer.md"),
                claude_only: Vec::new(),
                claude_fields: serde_json::Map::new(),
            },
        ];
        let text = types_text(&agents);
        assert!(
            text.starts_with(&format!("{TYPES_HEAD}\n- general-purpose: ")),
            "{text}"
        );
        assert!(
            text.contains("- reviewer: Reviews diffs (Tools: Read, Grep)"),
            "{text}"
        );
        assert_eq!(resolve(&agents, &json!({"task": "x"})), Ok(None));
        assert_eq!(
            resolve(&agents, &json!({"subagent_type": "reviewer"}))
                .map(|a| a.map(|a| a.name.clone())),
            Ok(Some("reviewer".to_string()))
        );
        // Without the built in entry (a deny rule dropped it), an untyped
        // call names a type that is not there.
        assert_eq!(
            resolve(&agents[1..], &json!({"task": "x"})),
            Err("Agent type 'general-purpose' not found. Available agents: reviewer".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_project_agent_linked_out_of_the_project_is_skipped() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            outside.path(),
            "a.md",
            "---\nname: smuggled\ndescription: d\n---\nOUTSIDE",
        );
        write(
            &home.path().join(".claude"),
            "b.md",
            "---\nname: claude-dir\ndescription: d\n---\nCREDENTIALS",
        );
        let dir = cwd.path().join(".claude/agents");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(outside.path().join("a.md"), dir.join("a.md")).unwrap();
        std::os::unix::fs::symlink(home.path().join(".claude/b.md"), dir.join("b.md")).unwrap();
        write(&dir, "c.md", "---\nname: kept\ndescription: d\n---\nIN");
        let names: Vec<String> = discover(cwd.path(), home.path())
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["general-purpose", "explore", "kept", "oracle"]);
    }

    /// A linked project file Omnix skips still shadows a user file of the
    /// same name for the claude CLI, so the user file Omnix lists goes
    /// inline rather than by `--agent` alone, or the CLI would run the
    /// linked one.
    #[cfg(unix)]
    #[test]
    fn a_skipped_linked_project_file_still_shadows_the_user_one_for_the_cli() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &home.path().join(".claude/agents"),
            "reviewer.md",
            "---\nname: reviewer\ndescription: user\n---\nUSER",
        );
        write(
            outside.path(),
            "r.md",
            "---\nname: reviewer\ndescription: linked\n---\nLINKED",
        );
        let dir = cwd.path().join(".claude/agents");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(outside.path().join("r.md"), dir.join("reviewer.md")).unwrap();
        let listed = discover(cwd.path(), home.path());
        let reviewer = listed.iter().find(|a| a.name == "reviewer").unwrap();
        assert_eq!(reviewer.description, "user");
        assert!(!cli_reads(reviewer, cwd.path(), home.path()));
    }

    /// An agent file listing `Monitor` offers
    /// `monitor`, as one listing `Bash` offers `run_command`, and nothing it
    /// does not list.
    #[test]
    fn an_agent_file_listing_monitor_offers_monitor() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &cwd.path().join(".claude/agents"),
            "w.md",
            "---\nname: watcher\ndescription: d\ntools: Read, Monitor\n---\nP",
        );
        let agents = discover(cwd.path(), home.path());
        let watcher = agents.iter().find(|a| a.name == "watcher").unwrap();
        assert!(watcher.allows("read_file"));
        assert!(watcher.allows("monitor"));
        assert!(!watcher.allows("run_command"));
        assert!(watcher.allows_tool("Monitor", false));
        assert_eq!(
            watcher.cli_tools(),
            Some(vec!["Read".to_string(), "Monitor".into()])
        );
    }

    #[test]
    fn tools_and_disallowed_tools_narrow_by_either_harness_name() {
        let agent = Agent {
            name: "a".into(),
            description: String::new(),
            tools: None,
            disallowed_tools: vec!["Bash".into(), "Edit".into()],
            model: None,
            effort: None,
            prompt: String::new(),
            path: PathBuf::new(),
            claude_only: Vec::new(),
            claude_fields: serde_json::Map::new(),
        };
        assert!(agent.allows("read_file"));
        assert!(!agent.allows("spawn_agent"), "no line is no Agent tool");
        assert!(!agent.allows("run_command"));
        assert!(!agent.allows("apply_patch"));
        let only = Agent {
            tools: Some(vec!["Glob".into(), "Skill".into(), "recall".into()]),
            disallowed_tools: vec![],
            ..agent
        };
        assert!(only.allows("list_dir"));
        assert!(only.allows("skill_view"));
        assert!(only.allows("recall"));
        assert!(!only.allows("read_file"));
    }

    #[test]
    fn a_model_hint_maps_onto_the_routes_candidates() {
        let c = vec!["claude-sonnet-5".to_string(), "claude-haiku-4".to_string()];
        assert_eq!(pick_model(None, &c, None, false), ModelPick::Default);
        assert_eq!(
            pick_model(Some("haiku"), &c, None, false),
            ModelPick::Candidate("claude-haiku-4".into())
        );
        assert_eq!(
            pick_model(Some("claude-sonnet-5"), &c, None, false),
            ModelPick::Candidate("claude-sonnet-5".into())
        );
        assert_eq!(
            pick_model(Some("opus"), &c, None, false),
            ModelPick::Unmatched("opus".into())
        );
        assert_eq!(
            pick_model(Some("inherit"), &c, Some("claude-haiku-4"), false),
            ModelPick::Candidate("claude-haiku-4".into())
        );
        assert_eq!(
            pick_model(Some("inherit"), &c, Some("gpt-5"), false),
            ModelPick::Default
        );
    }

    /// On a route holding a `claude_code` candidate, a Claude alias or id
    /// no candidate carries goes to the CLI, which resolves it; anything
    /// else still falls back with a note.
    #[test]
    fn a_claude_hint_no_candidate_carries_goes_to_the_cli() {
        let c = vec!["claude-sonnet-5".to_string()];
        assert_eq!(
            pick_model(Some("opus"), &c, None, true),
            ModelPick::Cli("opus".into())
        );
        assert_eq!(
            pick_model(Some("claude-opus-4-1"), &c, None, true),
            ModelPick::Cli("claude-opus-4-1".into())
        );
        assert_eq!(
            pick_model(Some("sonnet"), &c, None, true),
            ModelPick::Candidate("claude-sonnet-5".into())
        );
        assert_eq!(
            pick_model(Some("gpt-5"), &c, None, true),
            ModelPick::Unmatched("gpt-5".into())
        );
        assert_eq!(
            pick_model(Some("inherit"), &c, Some("opus"), true),
            ModelPick::Cli("opus".into())
        );
        assert_eq!(
            pick_model(Some("inherit"), &c, Some("opus"), false),
            ModelPick::Default
        );
    }

    struct Two;

    impl ToolHandler for Two {
        fn specs(&self) -> Vec<ToolSpec> {
            ["read_file", "run_command"]
                .iter()
                .map(|n| ToolSpec {
                    name: n.to_string(),
                    description: String::new(),
                    schema: json!({}),
                    strict: false,
                    parallel_safe: true,
                })
                .collect()
        }

        fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
            ToolOutcome::Ok(json!("ran"))
        }
    }

    #[test]
    fn a_narrowed_handler_hides_and_refuses_what_the_agent_lacks() {
        let agent = Agent {
            name: "r".into(),
            description: String::new(),
            tools: Some(vec!["Read".into()]),
            disallowed_tools: vec![],
            model: None,
            effort: None,
            prompt: String::new(),
            path: PathBuf::new(),
            claude_only: Vec::new(),
            claude_fields: serde_json::Map::new(),
        };
        let narrowed = Narrowed::new(Two, Some(agent), vec![general_purpose()]);
        let specs: Vec<String> = narrowed.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(specs, ["read_file"]);
        assert!(matches!(
            narrowed.call("run_command", &json!({})),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            Narrowed::new(Two, None, vec![]).call("run_command", &json!({})),
            ToolOutcome::Ok(_)
        ));
        // An unknown type is refused before anything under it runs.
        match Narrowed::new(Two, None, vec![general_purpose()]).call(
            "spawn_agent",
            &json!({"task": "x", "subagent_type": "nope"}),
        ) {
            ToolOutcome::Denied(reason) => assert_eq!(
                reason,
                "Agent type 'nope' not found. Available agents: general-purpose"
            ),
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    /// Claude Code's Write only writes a file whole: an agent with Write
    /// and no Edit reaches `apply_patch`, but not a patch that deletes or
    /// moves a file; with Edit, or no `tools` line, it may.
    #[test]
    fn a_write_only_agent_may_not_delete_or_move_a_file() {
        let writer = Agent {
            tools: Some(vec!["Read".into(), "Write".into()]),
            ..named("extractor")
        };
        let add = json!({"patch": "*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch"});
        let delete = json!({"patch": "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch"});
        let rename = json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch"});
        let narrowed = Narrowed::new(Two, Some(writer.clone()), vec![]);
        assert!(matches!(
            narrowed.call("apply_patch", &add),
            ToolOutcome::Ok(_)
        ));
        for patch in [&delete, &rename] {
            match narrowed.call("apply_patch", patch) {
                ToolOutcome::Denied(reason) => {
                    assert!(reason.contains("not delete or move"), "{reason}")
                }
                other => panic!("expected Denied, got {other:?}"),
            }
        }
        let editor = Agent {
            tools: Some(vec!["Write".into(), "Edit".into()]),
            ..writer
        };
        for agent in [editor, named("open")] {
            assert!(matches!(
                Narrowed::new(Two, Some(agent), vec![]).call("apply_patch", &delete),
                ToolOutcome::Ok(_)
            ));
        }
    }

    struct Spawn;

    impl ToolHandler for Spawn {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "spawn_agent".into(),
                description: "Spawns a child.".into(),
                schema: json!({}),
                strict: false,
                parallel_safe: false,
            }]
        }

        fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
            ToolOutcome::Ok(json!("spawned"))
        }
    }

    fn named(name: &str) -> Agent {
        Agent {
            name: name.into(),
            description: format!("{name} does things"),
            path: PathBuf::from(format!("{name}.md")),
            ..general_purpose()
        }
    }

    /// `Agent(scout)` in an agent's tools gives it the Agent tool for scout
    /// alone, as Claude Code reads it: an untyped (general-purpose) or other
    /// typed spawn is refused, and the description lists scout only.
    #[test]
    fn an_agent_entry_with_types_narrows_what_the_agent_may_spawn() {
        let coordinator = Agent {
            tools: Some(vec!["Read".into(), "Agent(scout)".into()]),
            ..named("coordinator")
        };
        assert!(coordinator.allows("spawn_agent"));
        assert_eq!(coordinator.spawn_types(), Some(vec!["scout".to_string()]));
        let types = vec![general_purpose(), named("scout"), named("reviewer")];
        let cut = spawnable(types.clone(), Some(&coordinator));
        let narrowed = Narrowed::new(Spawn, Some(coordinator.clone()), cut.clone());
        for args in [
            json!({"task": "x"}),
            json!({"task": "x", "subagent_type": "reviewer"}),
        ] {
            match narrowed.call("spawn_agent", &args) {
                ToolOutcome::Denied(reason) => {
                    assert!(reason.ends_with("Available agents: scout"), "{reason}")
                }
                other => panic!("expected Denied for {args}, got {other:?}"),
            }
        }
        assert!(matches!(
            narrowed.call(
                "spawn_agent",
                &json!({"task": "x", "subagent_type": "scout"})
            ),
            ToolOutcome::Ok(_)
        ));
        let listed = types_text(&cut);
        assert!(listed.contains("- scout: "), "{listed}");
        assert!(!listed.contains("- reviewer: "), "{listed}");
        assert!(!listed.contains("- general-purpose: "), "{listed}");

        // `Task(a, b)` in a comma list reads the same; a bare `Agent` opens
        // every type again.
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &cwd.path().join(".claude/agents"),
            "c.md",
            "---\nname: two\ndescription: d\ntools: Read, Task(scout, reviewer)\n---\nP",
        );
        let two = discover(cwd.path(), home.path())
            .into_iter()
            .find(|a| a.name == "two")
            .unwrap();
        assert_eq!(
            two.tools,
            Some(vec![
                "Read".to_string(),
                "Task(scout, reviewer)".to_string()
            ])
        );
        assert_eq!(
            two.spawn_types(),
            Some(vec!["scout".to_string(), "reviewer".to_string()])
        );
        let open = Agent {
            tools: Some(vec!["Agent".into()]),
            ..named("open")
        };
        assert_eq!(open.spawn_types(), None);
        assert!(open.allows("spawn_agent"));
        // The child ops go wherever spawn_agent goes.
        for op in crate::tools::spawn::CHILD_OPS {
            assert!(open.allows(op), "{op}");
            assert!(!named("plain").allows(op), "{op}");
        }
        assert_eq!(spawnable(types.clone(), Some(&open)), types);
        // With no `Agent` entry at all, the child has no spawn_agent.
        let plain = named("plain");
        assert!(!plain.allows("spawn_agent"));
        assert!(!general_purpose().allows("spawn_agent"));
        let spawnless = Narrowed::new(Spawn, Some(plain), types);
        assert!(spawnless.specs().is_empty());
        assert!(matches!(
            spawnless.call("spawn_agent", &json!({"task": "x"})),
            ToolOutcome::Denied(_)
        ));
    }

    /// A handler offering the named tools, every call answered `ran`.
    struct Offers(Vec<&'static str>);

    impl ToolHandler for Offers {
        fn specs(&self) -> Vec<ToolSpec> {
            self.0
                .iter()
                .map(|n| ToolSpec {
                    name: n.to_string(),
                    description: String::new(),
                    schema: json!({}),
                    strict: false,
                    parallel_safe: true,
                })
                .collect()
        }

        fn call(&self, _name: &str, _args: &Value) -> ToolOutcome {
            ToolOutcome::Ok(json!("ran"))
        }
    }

    fn offered<H: ToolHandler>(h: &Narrowed<H>) -> Vec<String> {
        h.specs().into_iter().map(|s| s.name).collect()
    }

    const ALL: [&str; 6] = [
        "read_file",
        "list_dir",
        "spawn_agent",
        "hello_echo",
        "mcp__github__search",
        "mcp__slack__post",
    ];

    /// The main-thread rule: no `tools` line keeps `spawn_agent` too, a
    /// `tools` line offers it only for `Agent` or `Task`, and
    /// `disallowedTools` still cuts.
    #[test]
    fn a_main_thread_agent_keeps_spawn_agent_without_a_tools_line() {
        let open = named("open");
        assert!(open.allows_main("spawn_agent"));
        assert!(
            !open.allows("spawn_agent"),
            "the subagent rule is unchanged"
        );
        let main = |agent: Agent| {
            Narrowed::new(Offers(ALL.to_vec()), Some(agent), vec![]).main_thread(true)
        };
        assert_eq!(offered(&main(open.clone())), ALL);
        let read = Agent {
            tools: Some(vec!["Read".into()]),
            ..named("reader")
        };
        assert_eq!(offered(&main(read)), ["read_file"]);
        let with_agent = Agent {
            tools: Some(vec!["Read".into(), "Task".into()]),
            ..named("lead")
        };
        assert_eq!(offered(&main(with_agent)), ["read_file", "spawn_agent"]);
        let denied = Agent {
            disallowed_tools: vec!["Agent".into(), "mcp__slack".into()],
            ..open
        };
        let narrowed = main(denied);
        assert_eq!(
            offered(&narrowed),
            ["read_file", "list_dir", "hello_echo", "mcp__github__search"]
        );
        assert!(matches!(
            narrowed.call("spawn_agent", &json!({"task": "x"})),
            ToolOutcome::Denied(_)
        ));
    }

    /// `mcp__<server>` and `mcp__<server>__*` keep every tool of that
    /// server and no other server's, under either rule.
    #[test]
    fn a_whole_server_entry_keeps_that_servers_tools_and_no_others() {
        for entry in ["mcp__github", "mcp__github__*"] {
            let agent = Agent {
                tools: Some(vec!["Read".into(), entry.into()]),
                ..named("gh")
            };
            for main in [false, true] {
                let narrowed = Narrowed::new(Offers(ALL.to_vec()), Some(agent.clone()), vec![])
                    .main_thread(main);
                assert_eq!(
                    offered(&narrowed),
                    ["read_file", "mcp__github__search"],
                    "{entry} main {main}"
                );
                assert!(matches!(
                    narrowed.call("mcp__slack__post", &json!({})),
                    ToolOutcome::Denied(_)
                ));
            }
        }
        // A server whose name only starts with another's is another server.
        let agent = Agent {
            tools: Some(vec!["mcp__git".into()]),
            ..named("g")
        };
        assert!(!agent.allows("mcp__github__search"));
    }

    /// The cut's edges: a `*` scope caps nothing, so `spawn_agent` stays;
    /// an Omnix spelling never widens a narrower Claude Code entry; and a
    /// plugin tool matches under either of its names.
    #[test]
    fn a_scope_keeps_star_open_the_narrower_spelling_and_plugin_tools_by_either_name() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let star = named("open").scoped(Some(&list(&["*"])));
        assert_eq!(star.tools, None);
        assert!(star.allows_main("spawn_agent"));

        let writer = |own: &[&str], scope: &[&str]| {
            Agent {
                tools: Some(list(own)),
                ..named("w")
            }
            .scoped(Some(&list(scope)))
            .tools
        };
        assert_eq!(writer(&["Write"], &["apply_patch"]), Some(list(&["Write"])));
        assert_eq!(writer(&["apply_patch"], &["Write"]), Some(list(&["Write"])));
        let delete = json!({"patch": "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch"});
        let cut = Agent {
            tools: Some(list(&["Write"])),
            ..named("w")
        }
        .scoped(Some(&list(&["apply_patch"])));
        assert!(matches!(
            Narrowed::new(Two, Some(cut), vec![]).call("apply_patch", &delete),
            ToolOutcome::Denied(_)
        ));

        let offers = |tools: &[&str], name: &'static str| {
            let agent = Agent {
                tools: Some(list(tools)),
                ..named("p")
            };
            offered(&Narrowed::new(Offers(vec![name]), Some(agent), vec![]).main_thread(true))
        };
        assert_eq!(
            offers(&["hello_echo"], "mcp__omnix__hello_echo"),
            ["mcp__omnix__hello_echo"]
        );
        assert_eq!(
            offers(&["mcp__omnix__hello_echo"], "hello_echo"),
            ["hello_echo"]
        );
        assert_eq!(
            writer(&["hello_echo"], &["mcp__omnix__hello_echo"]),
            Some(list(&["hello_echo", "mcp__omnix__hello_echo"]))
        );
    }

    /// A cap names the MCP servers it refuses: every server the file names
    /// (`tools` or `mcpServers`) and the cap names no tool of goes to
    /// `disallowedTools`, never the Omnix bridge.
    #[test]
    fn a_scope_disallows_the_mcp_servers_the_file_names_and_it_refuses() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut fields = serde_json::Map::new();
        fields.insert("mcpServers".into(), json!(["slack", "omnix"]));
        let agent = Agent {
            tools: Some(list(&["Read", "mcp__github", "mcp__jira__get"])),
            claude_fields: fields,
            ..named("m")
        };
        let cut = agent.clone().scoped(Some(&list(&["Read", "mcp__jira"])));
        assert_eq!(cut.disallowed_tools, list(&["mcp__github", "mcp__slack"]));
        assert!(keeps_an_mcp_server(&list(&["Read", "mcp__jira"])));
        assert!(!keeps_an_mcp_server(&list(&[
            "Read",
            "mcp__omnix__hello_echo"
        ])));
        assert_eq!(agent.scoped(None).disallowed_tools, Vec::<String>::new());

        // A server given as an object is named by its key and cut as well.
        let mut fields = serde_json::Map::new();
        fields.insert(
            "mcpServers".into(),
            json!(["github", {"custom": {"command": "x"}}]),
        );
        let objects = Agent {
            claude_fields: fields,
            ..named("o")
        };
        assert_eq!(
            objects
                .scoped(Some(&list(&["Read", "mcp__github"])))
                .disallowed_tools,
            list(&["mcp__custom"])
        );
        let mut map = serde_json::Map::new();
        map.insert("mcpServers".into(), json!({"jira": {"command": "j"}}));
        let mapped = Agent {
            claude_fields: map,
            ..named("m")
        };
        assert_eq!(
            mapped.scoped(Some(&list(&["Read"]))).disallowed_tools,
            list(&["mcp__jira"])
        );
    }

    /// The `hooks` and `mcpServers` blocks are kept as the JSON the CLI's
    /// own reader makes of them, server objects included; YAML outside the
    /// subset is named, never guessed.
    #[test]
    fn nested_hooks_and_server_objects_are_kept_as_json() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write(
            &cwd.path().join(".claude/agents"),
            "a.md",
            "---\nname: full\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: \"Bash\"\n      hooks:\n        - type: command\n          command: ./check.sh  # the guard\n          timeout: 30\nmcpServers:\n  - github\n  - custom:\n      command: npx\n      args: [\"-y\", 'srv']\n      env:\n        TOKEN: x\n---\nP",
        );
        write(
            &cwd.path().join(".claude/agents"),
            "b.md",
            "---\nname: anchored\ndescription: d\nhooks:\n  PreToolUse: &x\n    - matcher: Bash\n---\nP",
        );
        let agents = discover(cwd.path(), home.path());
        let by = |n: &str| agents.iter().find(|a| a.name == n).unwrap().clone();
        let full = by("full");
        assert_eq!(
            full.claude_fields["hooks"],
            json!({"PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": "./check.sh", "timeout": 30}]}]})
        );
        assert_eq!(
            full.claude_fields["mcpServers"],
            json!(["github", {"custom": {"command": "npx", "args": ["-y", "srv"], "env": {"TOKEN": "x"}}}])
        );
        assert!(full.uncarried().is_empty());
        assert!(!full.names_omnix_server());
        let mut fields = serde_json::Map::new();
        fields.insert(
            "mcpServers".into(),
            json!(["github", {"omnix": {"command": "x"}}]),
        );
        let shadow = Agent {
            claude_fields: fields,
            ..named("s")
        };
        assert!(shadow.names_omnix_server());
        let anchored = by("anchored");
        assert!(!anchored.claude_fields.contains_key("hooks"));
        assert_eq!(anchored.uncarried(), ["hooks"]);
    }

    /// The reader's edges: a comment anywhere, a list at its key's own
    /// column, quoted scalars with a comment after them, a tab after the
    /// colon, `{}`, a space before the colon; only lowercase `true`,
    /// `false` and `null` are typed. An empty block never replaces the
    /// string list the flat reader took.
    #[test]
    fn the_block_reader_takes_comments_lists_at_column_0_and_quoted_comments() {
        let block = |front: &str, key: &str| {
            nested_block(&format!("---\n{front}---\nP\n"), key, Value::Null).flatten()
        };
        assert_eq!(
            block(
                "hooks:\n  Stop:\n# a note at column 0\n    - matcher: x\nname: a\n",
                "hooks"
            ),
            Some(json!({"Stop": [{"matcher": "x"}]}))
        );
        assert_eq!(
            block(
                "mcpServers:\n- github\n- custom:\n    command: gh\nname: a\n",
                "mcpServers"
            ),
            Some(json!(["github", {"custom": {"command": "gh"}}]))
        );
        assert_eq!(
            block(
                "hooks:\n  a: \"x\" # c\n  b: 'y' # c\n  c:\tz\n  d: True\n  e: null\n",
                "hooks"
            ),
            Some(json!({"a": "x", "b": "y", "c": "z", "d": "True", "e": null}))
        );
        assert_eq!(block("hooks: {}\n", "hooks"), Some(json!({})));
        assert_eq!(
            block("hooks:\n  a: [\"x # y\", z] # c\n", "hooks"),
            Some(json!({"a": ["x # y", "z"]}))
        );
        // The shared splitter: an escaped quote keeps its span, a quote
        // inside a word opens none, and escapes decode as the top-level
        // reader's, one YAML does not define refused.
        assert_eq!(
            yaml_scalar(r#"["say \"hi, x\""]"#),
            Ok(json!(["say \"hi, x\""]))
        );
        assert_eq!(yaml_scalar("[don't, x]"), Ok(json!(["don't", "x"])));
        assert_eq!(yaml_scalar("['it''s, y', z]"), Ok(json!(["it's, y", "z"])));
        assert_eq!(
            yaml_scalar(r#""\x41\u00e9\N\_""#),
            Ok(json!("A\u{e9}\u{85}\u{a0}"))
        );
        assert_eq!(yaml_scalar(r#""\q""#), Err(()));
        assert_eq!(yaml_scalar("[a, [b]]"), Err(()));
        assert_eq!(
            block("\"hooks\":\n  a: x\t# c\n", "hooks"),
            Some(json!({"a": "x"}))
        );
        assert_eq!(
            block("hooks :\n  Stop: []\n", "hooks"),
            Some(json!({"Stop": []}))
        );

        let mut fields = serde_json::Map::new();
        fields.insert("mcpServers".into(), json!(["github"]));
        keep_block(&mut fields, "mcpServers", json!([]));
        assert_eq!(fields["mcpServers"], json!(["github"]));
        keep_block(&mut fields, "mcpServers", json!(["x"]));
        assert_eq!(fields["mcpServers"], json!(["x"]));
    }

    /// An inline definition names each tool as the CLI does.
    #[test]
    fn an_inline_entry_takes_the_clis_name() {
        for (entry, cli) in [
            ("read_file", "Read"),
            ("Read", "Read"),
            ("hello_echo", "mcp__omnix__hello_echo"),
            ("recall", "mcp__omnix__recall"),
            ("mcp__omnix__hello_echo", "mcp__omnix__hello_echo"),
            ("mcp__github", "mcp__github"),
            ("run_command(git *)", "Bash(git *)"),
            ("Agent(scout)", "Agent(scout)"),
        ] {
            assert_eq!(cli_entry(entry), cli, "{entry}");
        }
    }

    /// A refusal names every CLI tool an Omnix name stands for; a grant
    /// takes one.
    #[test]
    fn a_disallowed_omnix_name_refuses_every_cli_name_it_stands_for() {
        assert_eq!(
            cli_disallowed_entries("apply_patch"),
            ["Edit", "Write", "MultiEdit", "NotebookEdit"]
        );
        assert_eq!(
            cli_disallowed_entries("mcp__omnix__run_command"),
            ["Bash", "PowerShell", "mcp__omnix__run_command"]
        );
        assert_eq!(
            cli_disallowed_entries("skills_list"),
            ["Skill", "mcp__omnix__skills_list"]
        );
        assert_eq!(
            cli_disallowed_entries("run_command(git *)"),
            ["Bash(git *)", "PowerShell(git *)"]
        );
        assert_eq!(cli_disallowed_entries("Edit"), ["Edit"]);
        assert_eq!(
            cli_disallowed_entries("hello_echo"),
            ["mcp__omnix__hello_echo"]
        );
        assert_eq!(cli_entry("apply_patch"), "Edit");
    }

    /// `--tools` takes the built-in names the list keeps, in Claude Code's
    /// spelling, without specifiers, MCP or plugin tools.
    #[test]
    fn cli_tools_are_the_built_in_names_the_list_keeps() {
        let agent = Agent {
            tools: Some(vec![
                "Read".into(),
                "read_file".into(),
                "Bash(git *)".into(),
                "hello_echo".into(),
                "mcp__github".into(),
                "Task(scout)".into(),
            ]),
            ..named("a")
        };
        assert_eq!(
            agent.cli_tools(),
            Some(vec!["Read".to_string(), "Bash".into(), "Task".into()])
        );
        assert_eq!(named("b").cli_tools(), None);
    }

    /// The scope is an intersection: an entry of either list stays only
    /// when the other keeps its tool, and `None` keeps the other side.
    #[test]
    fn a_tool_scope_intersects_the_agents_tools() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let with = |tools: Option<&[&str]>| Agent {
            tools: tools.map(list),
            ..named("a")
        };
        let cut = |tools: Option<&[&str]>, scope: Option<&[&str]>| {
            with(tools).scoped(scope.map(list).as_deref()).tools
        };
        assert_eq!(cut(None, None), None);
        assert_eq!(cut(Some(&["Read"]), None), Some(list(&["Read"])));
        assert_eq!(cut(None, Some(&["Grep"])), Some(list(&["Grep"])));
        assert_eq!(
            cut(
                Some(&["Read", "Glob", "hello_echo"]),
                Some(&["read_file", "hello_echo", "Bash"])
            ),
            Some(list(&["Read", "hello_echo"]))
        );
        // Write never keeps Edit, though both reach apply_patch.
        assert_eq!(cut(Some(&["Edit"]), Some(&["Write"])), Some(list(&[])));
        // A typed Agent entry narrows a bare one, never the other way.
        let agent = with(Some(&["Agent"])).scoped(Some(&list(&["Task(scout)"])));
        assert_eq!(agent.tools, Some(list(&["Task(scout)"])));
        assert_eq!(agent.spawn_types(), Some(vec!["scout".to_string()]));
        // A whole server narrows to the one tool the other side names.
        assert_eq!(
            cut(
                Some(&["mcp__github"]),
                Some(&["mcp__github__search", "mcp__slack"])
            ),
            Some(list(&["mcp__github__search"]))
        );
        assert_eq!(
            cut(Some(&["mcp__github__*"]), Some(&["mcp__github"])),
            Some(list(&["mcp__github__*", "mcp__github"]))
        );
    }
}
